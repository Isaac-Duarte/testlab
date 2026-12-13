//! Moving, flattening, and archiving machine disk files and libvirt definitions.
//!
//! * Pure helpers: [`rewrite_paths`] (move every path under one folder to another in a
//!   domain or snapshot XML, leaving everything else, `<metadata>` included, byte for
//!   byte), [`strip_missing_media`].
//! * `qemu-img` wrappers: flatten/compress with progress ([`convert`]), [`measure_required`],
//!   [`backing_of`], [`rebase_unsafe`], [`check`].
//! * [`Host`]: a plain libvirt connection for `labd migrate-storage`, which runs while labd
//!   is stopped: list domains, read a definition (with its snapshots), and define it again
//!   with new paths.
//! * Archive export/import for [`crate::LibvirtProvider`] (see [`lab_core::ArchiveProvider::export`]).

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use lab_core::{LabError, LabResult, MachineExport};
use roxmltree::Document;
use virt::connect::Connect;
use virt::domain::Domain;
use virt::sys;

use crate::connection::{
    Inner, facts, has_managed_save, hibernated_conflict, is_active, lookup, lookup_for, open,
};
use crate::error::from_virt;
use crate::firmware::FirmwareSet;
use crate::xml::esc;

const QEMU_IMG_HINT: &str = "Install qemu-img on the host (Arch: `pacman -S qemu-img`).";

/// Placeholder for the machine's own folder in an exported definition.
pub const DIR_PLACEHOLDER: &str = "{{dir}}";

/// Standard libvirt host directory holding per-domain `swtpm` TPM 2.0 state.
pub const DEFAULT_SWTPM_DIR: &str = "/var/lib/libvirt/swtpm";

/// Subdirectory inside an archive bundle holding best-effort `swtpm` state.
pub const SWTPM_BUNDLE_DIR: &str = "swtpm";

// ---------------------------------------------------------------- pure ---

/// Replace path prefixes in libvirt XML. `map` is `(old folder, new folder)`; an
/// occurrence is replaced only where a whole path value starts (right after `'`, `"` or
/// `>`) and the folder name ends there (followed by `/`, a quote or `<`), so
/// `/data/machines` never matches `/data/machines-old`. Longer folders win. Everything
/// else (including `<metadata>` from other tools) is left exactly as it was.
pub fn rewrite_paths(xml: &str, map: &[(PathBuf, PathBuf)]) -> String {
    let mut pairs: Vec<(String, String)> = map
        .iter()
        .map(|(o, n)| {
            (
                esc(o.to_string_lossy().trim_end_matches('/')),
                esc(n.to_string_lossy().trim_end_matches('/')),
            )
        })
        .filter(|(o, _)| !o.is_empty())
        .collect();
    pairs.sort_by_key(|(o, _)| std::cmp::Reverse(o.len()));
    let bytes = xml.as_bytes();
    let mut out = String::with_capacity(xml.len());
    let mut i = 0;
    let mut last = 0;
    while i < bytes.len() {
        let starts_value = i > 0 && matches!(bytes[i - 1], b'"' | b'\'' | b'>');
        if starts_value && bytes[i] == b'/' {
            let hit = pairs.iter().find(|(o, _)| {
                xml[i..].starts_with(o.as_str())
                    && matches!(bytes.get(i + o.len()), Some(b'/' | b'"' | b'\'' | b'<'))
            });
            if let Some((o, n)) = hit {
                out.push_str(&xml[last..i]);
                out.push_str(n);
                i += o.len();
                last = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&xml[last..]);
    out
}

/// Remove the `<source>` of cdrom drives whose file doesn't exist (`exists` decides), so a
/// restored machine still starts when an installer ISO it once had attached is gone.
pub fn strip_missing_media(xml: &str, exists: impl Fn(&Path) -> bool) -> LabResult<String> {
    let doc = Document::parse(xml)
        .map_err(|e| LabError::backend(format!("could not parse libvirt XML: {e}"), None))?;
    let mut cut: Vec<std::ops::Range<usize>> = doc
        .descendants()
        .filter(|n| n.has_tag_name("disk") && n.attribute("device") == Some("cdrom"))
        .filter_map(|d| d.children().find(|c| c.has_tag_name("source")))
        .filter(|s| s.attribute("file").is_some_and(|f| !exists(Path::new(f))))
        .map(|s| s.range())
        .collect();
    cut.sort_by_key(|r| std::cmp::Reverse(r.start));
    let mut out = xml.to_owned();
    for r in cut {
        out.replace_range(r, "");
    }
    Ok(out)
}

/// Rewrite OVMF UEFI `<loader>`, `<nvram template='...'>`, and `<firmware><feature name='enrolled-keys'/>`
/// paths in a restored domain XML to match the target node's discovered [`FirmwareSet`] (§6.5).
///
/// Handles cross-distro OVMF path differences (e.g. Debian/Ubuntu `/usr/share/OVMF`, Fedora/RHEL
/// `/usr/share/edk2/ovmf`, Arch `/usr/share/edk2/x64`) while leaving non-UEFI (BIOS) domains and
/// every unrelated XML element untouched.
pub fn rewrite_firmware_paths(xml: &str, firmware: &FirmwareSet) -> LabResult<String> {
    let doc = Document::parse(xml)
        .map_err(|e| LabError::backend(format!("could not parse libvirt XML: {e}"), None))?;
    let root = doc.root_element();
    let Some(os) = root
        .children()
        .find(|n| n.is_element() && n.has_tag_name("os"))
    else {
        return Ok(xml.to_owned());
    };

    let loader_node = os
        .children()
        .find(|n| n.is_element() && n.has_tag_name("loader"));
    let is_uefi = os.attribute("firmware") == Some("efi")
        || loader_node.is_some_and(|l| l.attribute("type") == Some("pflash"));
    if !is_uefi {
        return Ok(xml.to_owned());
    }

    let secure_feature = os
        .children()
        .find(|n| n.is_element() && n.has_tag_name("firmware"))
        .and_then(|fw| {
            fw.children().find(|f| {
                f.is_element()
                    && f.has_tag_name("feature")
                    && f.attribute("name") == Some("secure-boot")
            })
        })
        .is_some_and(|f| f.attribute("enabled") == Some("yes"));
    let wants_secure =
        secure_feature || loader_node.is_some_and(|l| l.attribute("secure") == Some("yes"));

    let target_fw = if wants_secure {
        firmware.secure.as_ref().ok_or_else(|| {
            LabError::unsupported_with_hint(
                "Restoring a Secure Boot UEFI machine on a node without Secure Boot OVMF firmware",
                "Install the host OVMF / edk2-ovmf package with Secure Boot support.",
            )
        })?
    } else {
        firmware.uefi.as_ref().ok_or_else(|| {
            LabError::unsupported_with_hint(
                "Restoring a UEFI machine on a node without OVMF firmware",
                "Install the host OVMF / edk2-ovmf package.",
            )
        })?
    };

    let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();

    if let Some(loader) = loader_node {
        let readonly = loader.attribute("readonly").unwrap_or("yes");
        let secure_attr = if target_fw.secure_boot {
            " secure='yes'"
        } else {
            ""
        };
        let replacement = format!(
            "<loader readonly='{}'{secure_attr} type='pflash' format='{}'>{}</loader>",
            esc(readonly),
            esc(&target_fw.code_format),
            esc(&target_fw.code.to_string_lossy()),
        );
        edits.push((loader.range(), replacement));
    }

    if let Some(nvram) = os
        .children()
        .find(|n| n.is_element() && n.has_tag_name("nvram"))
        && nvram.attribute("template").is_some()
    {
        let mut attrs = String::new();
        let mut saw_template_fmt = false;
        for a in nvram.attributes() {
            let name = a.name();
            match name {
                "template" => {
                    let _ = write!(
                        attrs,
                        " template='{}'",
                        esc(&target_fw.vars_template.to_string_lossy())
                    );
                }
                "templateFormat" => {
                    saw_template_fmt = true;
                    let _ = write!(attrs, " templateFormat='{}'", esc(&target_fw.vars_format));
                }
                other => {
                    let _ = write!(attrs, " {other}='{}'", esc(a.value()));
                }
            }
        }
        if !saw_template_fmt && !target_fw.vars_format.is_empty() {
            let _ = write!(attrs, " templateFormat='{}'", esc(&target_fw.vars_format));
        }
        let replacement = match nvram.text() {
            Some(body) if !body.is_empty() => format!("<nvram{attrs}>{}</nvram>", esc(body)),
            _ => format!("<nvram{attrs}/>"),
        };
        edits.push((nvram.range(), replacement));
    }

    if let Some(fw_el) = os
        .children()
        .find(|n| n.is_element() && n.has_tag_name("firmware"))
        && let Some(enrolled) = fw_el.children().find(|f| {
            f.is_element()
                && f.has_tag_name("feature")
                && f.attribute("name") == Some("enrolled-keys")
        })
    {
        let enabled =
            if target_fw.secure_boot && target_fw.enrolled_keys && !target_fw.generated_keys {
                "yes"
            } else {
                "no"
            };
        edits.push((
            enrolled.range(),
            format!("<feature enabled='{enabled}' name='enrolled-keys'/>"),
        ));
    }

    edits.sort_by_key(|(r, _)| std::cmp::Reverse(r.start));
    let mut out = xml.to_owned();
    for (range, replacement) in edits {
        out.replace_range(range, &replacement);
    }
    Ok(out)
}

/// Extract the `<uuid>` element text from a domain XML if it is a safe filename-safe UUID string.
pub fn domain_uuid(xml: &str) -> Option<String> {
    let doc = Document::parse(xml).ok()?;
    let uuid = doc
        .root_element()
        .children()
        .find(|n| n.is_element() && n.has_tag_name("uuid"))
        .and_then(|n| n.text())
        .map(str::trim)?;
    if uuid.is_empty()
        || uuid.len() > 64
        || !uuid.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
    {
        return None;
    }
    Some(uuid.to_owned())
}

/// Best-effort copy of a domain's `swtpm` state (`<swtpm_root>/<domain_uuid>/`) into
/// `<dest_dir>/swtpm/` during archive export (§6.5).
///
/// Rejects symlinks and special files; returns `None` if no state exists or permissions prevent
/// reading (logging a warning rather than failing the archive export).
pub fn stage_swtpm_state(
    swtpm_root: &Path,
    domain_uuid: &str,
    dest_dir: &Path,
) -> Option<Vec<String>> {
    if !is_safe_uuid_dir(domain_uuid) {
        return None;
    }
    let src_dir = swtpm_root.join(domain_uuid);
    let Ok(meta) = std::fs::symlink_metadata(&src_dir) else {
        return None;
    };
    if !meta.file_type().is_dir() {
        return None;
    }
    let out_root = dest_dir.join(SWTPM_BUNDLE_DIR);
    let mut copied = Vec::new();
    if let Err(e) = copy_regular_tree(&src_dir, &out_root, Path::new(""), 0, &mut copied) {
        tracing::warn!(
            uuid = domain_uuid,
            error = %e,
            "best-effort swtpm export staging skipped"
        );
        let _ = std::fs::remove_dir_all(&out_root);
        return None;
    }
    if copied.is_empty() {
        let _ = std::fs::remove_dir_all(&out_root);
        return None;
    }
    Some(copied)
}

/// Best-effort restore of bundled `<src_dir>/swtpm/` state into `<swtpm_root>/<domain_uuid>/`
/// during cross-node archive import (§6.5).
///
/// Returns `Ok(true)` if state was restored, `Ok(false)` if no bundled `swtpm/` exists, or
/// `Err(warning)` if destination is unwritable/incompatible (callers log the warning and
/// continue restoring the VM, since BitLocker is disabled).
pub fn restore_swtpm_state(
    src_dir: &Path,
    swtpm_root: &Path,
    domain_uuid: &str,
) -> Result<bool, String> {
    if !is_safe_uuid_dir(domain_uuid) {
        return Err(format!(
            "invalid domain UUID {domain_uuid:?} for swtpm restore"
        ));
    }
    let bundle_dir = src_dir.join(SWTPM_BUNDLE_DIR);
    let Ok(meta) = std::fs::symlink_metadata(&bundle_dir) else {
        return Ok(false);
    };
    if !meta.file_type().is_dir() {
        return Ok(false);
    }
    let target_dir = swtpm_root.join(domain_uuid);
    if target_dir.exists() {
        return Err(format!(
            "target swtpm directory {} already exists; keeping existing state",
            target_dir.display()
        ));
    }
    let mut copied = Vec::new();
    if let Err(e) = copy_regular_tree(&bundle_dir, &target_dir, Path::new(""), 0, &mut copied) {
        let _ = std::fs::remove_dir_all(&target_dir);
        return Err(e);
    }
    Ok(!copied.is_empty())
}

fn is_safe_uuid_dir(uuid: &str) -> bool {
    !uuid.is_empty() && uuid.len() <= 64 && uuid.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

fn copy_regular_tree(
    src_root: &Path,
    dest_root: &Path,
    rel: &Path,
    depth: usize,
    copied: &mut Vec<String>,
) -> Result<(), String> {
    if depth > 8 {
        return Err("swtpm directory nesting exceeded depth limit".into());
    }
    let cur_src = if rel.as_os_str().is_empty() {
        src_root.to_path_buf()
    } else {
        src_root.join(rel)
    };
    let rd = std::fs::read_dir(&cur_src)
        .map_err(|e| format!("couldn't read {}: {e}", cur_src.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| format!("couldn't read dir entry: {e}"))?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("couldn't stat {}: {e}", path.display()))?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            return Err(format!(
                "refusing symlink in swtpm state: {}",
                path.display()
            ));
        }
        let child_rel = if rel.as_os_str().is_empty() {
            PathBuf::from(entry.file_name())
        } else {
            rel.join(entry.file_name())
        };
        if ft.is_dir() {
            copy_regular_tree(src_root, dest_root, &child_rel, depth + 1, copied)?;
        } else if ft.is_file() {
            let dest_path = dest_root.join(&child_rel);
            if let Some(parent) = dest_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("couldn't create {}: {e}", parent.display()))?;
            }
            std::fs::copy(&path, &dest_path)
                .map_err(|e| format!("couldn't copy {}: {e}", path.display()))?;
            copied.push(format!("{SWTPM_BUNDLE_DIR}/{}", child_rel.display()));
        }
    }
    Ok(())
}

/// Scan `<machines_dir>` using `qemu-img info` and collect every backing file path referenced
/// by any VM disk or external snapshot overlay (for race-free cache LRU eviction, §6.2).
///
/// Follows nested backing chains up to depth 16 and records both raw and canonicalized paths.
pub fn scan_active_backing_files(machines_dir: &Path) -> HashSet<PathBuf> {
    let mut referenced = HashSet::new();
    let Ok(rd) = std::fs::read_dir(machines_dir) else {
        return referenced;
    };
    for vm_entry in rd.flatten() {
        let vm_path = vm_entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&vm_path) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        scan_qcow2_dir(&vm_path, &mut referenced);
        let snaps = vm_path.join("snapshots");
        if std::fs::symlink_metadata(&snaps).is_ok_and(|m| m.file_type().is_dir()) {
            scan_qcow2_dir(&snaps, &mut referenced);
        }
    }
    referenced
}

/// Scan `<machines_dir>` using `qemu-img info` and return `(backing_paths, backing_sha256s)`
/// so `NodeArtifactCache::evict_lru` skips every image referenced by any local VM.
pub fn scan_active_backing_refs(machines_dir: &Path) -> (HashSet<PathBuf>, HashSet<String>) {
    let paths = scan_active_backing_files(machines_dir);
    let mut shas = HashSet::new();
    for p in &paths {
        if let Some(stem) = p.file_stem().and_then(|s| s.to_str())
            && let Ok(hex) = lab_node_proto::normalize_sha256(stem)
        {
            shas.insert(hex);
        }
    }
    (paths, shas)
}

/// Merge mounted CD-ROM ISO paths (and their canonical paths + SHA-256 stems) into an active
/// backing-reference set so `NodeArtifactCache::evict_lru` never evicts an ISO currently mounted
/// on any VM.
pub fn merge_media_refs<S1: std::hash::BuildHasher, S2: std::hash::BuildHasher>(
    paths: &mut HashSet<PathBuf, S1>,
    shas: &mut HashSet<String, S2>,
    media: impl IntoIterator<Item = PathBuf>,
) {
    for p in media {
        if let Some(stem) = p.file_stem().and_then(|s| s.to_str())
            && let Ok(hex) = lab_node_proto::normalize_sha256(stem)
        {
            shas.insert(hex);
        }
        if let Ok(canon) = p.canonicalize() {
            if let Some(stem) = canon.file_stem().and_then(|s| s.to_str())
                && let Ok(hex) = lab_node_proto::normalize_sha256(stem)
            {
                shas.insert(hex);
            }
            paths.insert(canon);
        }
        paths.insert(p);
    }
}

fn scan_qcow2_dir(dir: &Path, out: &mut HashSet<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("qcow2") {
            continue;
        }
        collect_backing_chain(&path, out);
    }
}

fn collect_backing_chain(disk_path: &Path, out: &mut HashSet<PathBuf>) {
    let mut current = disk_path.to_path_buf();
    for _ in 0..16 {
        let backing = match backing_of(&current) {
            Ok(Some((b, _))) => PathBuf::from(b),
            Ok(None) => break,
            Err(e) => {
                tracing::debug!(
                    path = %current.display(),
                    error = %e,
                    "qemu-img info skipped while scanning backing files"
                );
                break;
            }
        };
        let resolved = if backing.is_relative() {
            current
                .parent()
                .map_or_else(|| backing.clone(), |p| p.join(&backing))
        } else {
            backing
        };
        let inserted = out.insert(resolved.clone());
        if let Ok(canon) = resolved.canonicalize() {
            out.insert(canon.clone());
            current = canon;
        } else {
            current = resolved;
        }
        if !inserted || !current.is_file() {
            break;
        }
    }
}

/// Parse `qemu-img convert -p` output: the last `(NN.NN/100%)` in `text`, as 0..=1.
pub fn parse_progress(text: &str) -> Option<f32> {
    let end = text.rfind("/100%")?;
    let start = text[..end].rfind('(')?;
    text[start + 1..end]
        .trim()
        .parse::<f32>()
        .ok()
        .map(|p| (p / 100.0).clamp(0.0, 1.0))
}

// ------------------------------------------------------------ qemu-img ---

/// Bytes a flattened (no backing file), uncompressed qcow2 copy of `path` needs:
/// `qemu-img measure` "required".
pub fn measure_required(path: &Path) -> LabResult<u64> {
    let out = crate::disk::run(&[
        "measure".as_ref(),
        "-U".as_ref(),
        "--output=json".as_ref(),
        "-O".as_ref(),
        "qcow2".as_ref(),
        path.as_os_str(),
    ])?;
    let v: serde_json::Value = serde_json::from_str(&out)
        .map_err(|e| LabError::backend(format!("unexpected qemu-img output: {e}"), None))?;
    v.get("required")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            LabError::backend("qemu-img measure didn't say how much space is needed", None)
        })
}

/// `(backing file, its format)` of a qcow2 image, if it has one.
pub fn backing_of(path: &Path) -> LabResult<Option<(String, String)>> {
    let info = crate::disk::detailed_info(path)?;
    Ok(info
        .backing_filename
        .map(|b| (b, info.backing_format.unwrap_or_else(|| "qcow2".to_owned()))))
}

/// Point `path`'s backing-file reference at `backing` without touching data
/// (`qemu-img rebase -u`): for after the base image moved, same content.
pub fn rebase_unsafe(path: &Path, backing: &Path, format: &str) -> LabResult<()> {
    crate::disk::run(&[
        "rebase".as_ref(),
        "-u".as_ref(),
        "-F".as_ref(),
        format.as_ref(),
        "-b".as_ref(),
        backing.as_os_str(),
        path.as_os_str(),
    ])
    .map(|_| ())
}

/// `qemu-img check`: the image's metadata is consistent.
pub fn check(path: &Path) -> LabResult<()> {
    crate::disk::run(&["check".as_ref(), "-q".as_ref(), path.as_os_str()]).map(|_| ())
}

/// Options for [`convert`].
#[derive(Debug, Clone, Default)]
pub struct ConvertOpts<'a> {
    /// Compress the output (`-c`): for archives.
    pub compress: bool,
    /// Write only what differs from this base (`-B`, `-F`): the output is a linked clone.
    pub backing: Option<(&'a Path, &'a str)>,
    /// Open source image in shared mode (`-U`): required when extracting from a running VM.
    pub force_share: bool,
    /// Explicit source format (`-f <fmt>`), avoiding format probing.
    pub src_format: Option<&'a str>,
    /// Extract a specific internal snapshot (`-l snapshot.name=<snap>`).
    pub snapshot: Option<&'a str>,
}

/// `qemu-img convert -p -O qcow2` `src` → `dest` (flattens any backing chain unless
/// `opts.backing`), reporting progress. `dest` must not exist; on failure it's removed.
pub fn convert(
    src: &Path,
    dest: &Path,
    opts: &ConvertOpts<'_>,
    progress: &dyn Fn(f32),
) -> LabResult<()> {
    if dest.exists() {
        return Err(LabError::backend(
            format!("{} already exists", dest.display()),
            None,
        ));
    }
    let mut cmd = Command::new("qemu-img");
    cmd.args(["convert", "-p"]);
    if opts.force_share {
        cmd.arg("-U");
    }
    if let Some(fmt) = opts.src_format {
        cmd.arg("-f").arg(fmt);
    }
    if let Some(snap) = opts.snapshot {
        cmd.arg("-l").arg(format!("snapshot.name={snap}"));
    }
    cmd.args(["-O", "qcow2"]);
    if opts.compress {
        cmd.arg("-c");
    }
    if let Some((b, fmt)) = opts.backing {
        cmd.arg("-B").arg(b).arg("-F").arg(fmt);
    }
    cmd.arg(src).arg(dest);
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            LabError::backend(format!("could not run qemu-img: {e}"), Some(QEMU_IMG_HINT))
        })?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| LabError::backend("qemu-img stdout was not piped", None))?;
    let stderr_handle = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            const MAX_STDERR_BYTES: usize = 64 * 1024;
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                match stderr.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if buf.len() < MAX_STDERR_BYTES {
                            let take = (MAX_STDERR_BYTES - buf.len()).min(n);
                            buf.extend_from_slice(&chunk[..take]);
                        }
                    }
                }
            }
            String::from_utf8_lossy(&buf).into_owned()
        })
    });
    let mut buf = [0u8; 256];
    let mut tail = String::new();
    loop {
        match stdout.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                tail.push_str(&String::from_utf8_lossy(&buf[..n]));
                if let Some(p) = parse_progress(&tail) {
                    progress(p);
                }
                trim_progress_tail(&mut tail);
            }
        }
    }
    let err = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let status = child
        .wait()
        .map_err(|e| LabError::backend(format!("qemu-img didn't finish: {e}"), None))?;
    if !status.success() {
        let _ = std::fs::remove_file(dest);
        return Err(LabError::backend(
            format!(
                "copying {} failed: {}",
                src.display(),
                err.trim().lines().last().unwrap_or("qemu-img failed")
            ),
            Some("Check free disk space where it was being written, then try again."),
        ));
    }
    progress(1.0);
    Ok(())
}

/// Copy `src` to `dest` using filesystem copy-on-write reflinks when supported (`cp --reflink=auto`),
/// falling back to a sparse-preserving independent copy on filesystems without reflink support.
/// `dest` must not already exist; partial files are removed on failure.
pub fn reflink_or_copy(src: &Path, dest: &Path) -> LabResult<()> {
    if dest.exists() {
        return Err(LabError::backend(
            format!("{} already exists", dest.display()),
            None,
        ));
    }
    let out = Command::new("cp")
        .args(["--reflink=auto", "--sparse=always", "--"])
        .arg(src)
        .arg(dest)
        .output()
        .map_err(|e| LabError::backend(format!("could not run cp: {e}"), None))?;
    if !out.status.success() {
        let _ = std::fs::remove_file(dest);
        return Err(LabError::backend(
            format!(
                "copying {} failed: {}",
                src.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            Some("Check free disk space and that the source image is readable."),
        ));
    }
    Ok(())
}

/// Host bytes a file takes (allocated blocks, so sparse files count what they use).
pub fn allocated_bytes(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).map_or(0, |m| m.blocks() * 512)
}

// -------------------------------------------------------- definitions ---

/// A domain's persistent definition and its snapshots' metadata, read with secrets (VNC
/// passwords) so it can be defined again unchanged except for paths.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedDefinition {
    pub name: String,
    pub xml: String,
    /// `(snapshot XML, is current)`, oldest first.
    pub snapshots: Vec<(String, bool)>,
}

impl SavedDefinition {
    /// The same definition with paths moved (see [`rewrite_paths`]).
    #[must_use]
    pub fn rewritten(&self, map: &[(PathBuf, PathBuf)]) -> Self {
        Self {
            name: self.name.clone(),
            xml: rewrite_paths(&self.xml, map),
            snapshots: self
                .snapshots
                .iter()
                .map(|(x, c)| (rewrite_paths(x, map), *c))
                .collect(),
        }
    }
}

fn snapshot_created(xml: &str) -> i64 {
    Document::parse(xml)
        .ok()
        .and_then(|d| {
            d.root_element()
                .children()
                .find(|c| c.has_tag_name("creationTime"))
                .and_then(|c| c.text())
                .and_then(|t| t.trim().parse().ok())
        })
        .unwrap_or(0)
}

pub(crate) fn read_definition(conn: &Connect, name: &str) -> LabResult<SavedDefinition> {
    let dom = lookup(conn, name)?;
    let xml = dom
        .xml_desc(sys::VIR_DOMAIN_XML_INACTIVE | sys::VIR_DOMAIN_XML_SECURE)
        .map_err(|e| from_virt(&e, &format!("read the definition of '{name}'")))?;
    let mut snapshots = Vec::new();
    for s in dom
        .list_all_snapshots(0)
        .map_err(|e| from_virt(&e, &format!("list the snapshots of '{name}'")))?
    {
        let x = s
            .xml_desc(sys::VIR_DOMAIN_SNAPSHOT_XML_SECURE)
            .map_err(|e| from_virt(&e, &format!("read a snapshot of '{name}'")))?;
        let current = s.is_current(0).unwrap_or(false);
        snapshots.push((x, current));
    }
    snapshots.sort_by_key(|(x, _)| snapshot_created(x));
    Ok(SavedDefinition {
        name: name.to_owned(),
        xml,
        snapshots,
    })
}

/// Define `def` (replacing the domain's persistent definition; the domain must be shut
/// off) and redefine its snapshots' metadata, the current one last.
pub(crate) fn apply_definition(conn: &Connect, def: &SavedDefinition) -> LabResult<()> {
    let name = &def.name;
    let dom = conn
        .define_domain_xml_flags(&def.xml, sys::VIR_DOMAIN_DEFINE_VALIDATE)
        .map_err(|e| from_virt(&e, &format!("define '{name}' with its new paths")))?;
    let mut snaps: Vec<&(String, bool)> = def.snapshots.iter().collect();
    snaps.sort_by_key(|(_, current)| *current);
    for (x, current) in snaps {
        let mut flags = sys::VIR_DOMAIN_SNAPSHOT_CREATE_REDEFINE;
        if *current {
            flags |= sys::VIR_DOMAIN_SNAPSHOT_CREATE_CURRENT;
        }
        dom.create_snapshot_xml(x, flags)
            .map_err(|e| from_virt(&e, &format!("update a snapshot of '{name}'")))?;
    }
    Ok(())
}

/// Every file a definition refers to: disk and cdrom sources, backing files, NVRAM.
pub fn referenced_files(xml: &str) -> LabResult<Vec<PathBuf>> {
    let f = crate::inspect::parse_domain(xml)?;
    let mut out: Vec<PathBuf> = Vec::new();
    for d in &f.disks {
        out.extend(d.source.iter().cloned());
        out.extend(d.backing.iter().cloned());
    }
    out.extend(f.nvram);
    Ok(out)
}

/// A plain libvirt connection, for `labd migrate-storage` (labd itself is stopped then).
pub struct Host {
    conn: Connect,
}

impl Host {
    pub fn connect(uri: &str) -> LabResult<Self> {
        virt::error::clear_error_callback();
        Ok(Self { conn: open(uri)? })
    }

    /// Every domain: `(name, running or paused)`.
    pub fn domains(&self) -> LabResult<Vec<(String, bool)>> {
        let doms = self
            .conn
            .list_all_domains(0)
            .map_err(|e| from_virt(&e, "list the virtual machines"))?;
        let mut out = Vec::new();
        for d in doms {
            let name = d.name().unwrap_or_default();
            out.push((name, d.is_active().unwrap_or(true)));
        }
        out.sort();
        Ok(out)
    }

    pub fn read_definition(&self, name: &str) -> LabResult<SavedDefinition> {
        read_definition(&self.conn, name)
    }

    /// Who a domain belongs to (see [`crate::guard::classify`]), from its persistent
    /// definition.
    pub fn class(
        &self,
        name: &str,
        prefix: &str,
        instance: &str,
    ) -> LabResult<crate::guard::DomainClass> {
        let dom = lookup(&self.conn, name)?;
        let f = facts(&dom, sys::VIR_DOMAIN_XML_INACTIVE, name)?;
        Ok(crate::guard::classify(
            name,
            f.testlab.as_ref(),
            prefix,
            instance,
        ))
    }

    /// Define `def` again (see [`SavedDefinition::rewritten`]). Refuses running or hibernated domains.
    pub fn apply_definition(&self, def: &SavedDefinition) -> LabResult<()> {
        let dom = lookup(&self.conn, &def.name)?;
        if dom.is_active().unwrap_or(true) {
            return Err(LabError::conflict(
                format!("'{}' is running", def.name),
                Some("Stop it first."),
            ));
        }
        if has_managed_save(&dom) {
            return Err(hibernated_conflict(
                &def.name,
                "Resume and stop it, or discard its saved state first.",
            ));
        }
        apply_definition(&self.conn, def)
    }
}

// ------------------------------------------------------- export/import ---

/// Trim a rolling UTF-8 progress buffer without panicking on multi-byte character boundaries.
fn trim_progress_tail(tail: &mut String) {
    if tail.len() > 512 {
        let mut cut = tail.len() - 64;
        while cut < tail.len() && !tail.is_char_boundary(cut) {
            cut += 1;
        }
        tail.drain(..cut);
    }
}

/// Check that `path` stays strictly inside `dir` lexically (rejecting `..` traversal components).
fn is_confined_to_dir(path: &Path, dir: &Path) -> bool {
    use std::path::Component;
    if !path.is_absolute() {
        return false;
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return false;
    }
    path.starts_with(dir)
}

/// Validate a single relative filename in `MachineExport.files` (no path separators, `..`,
/// leading `.`, NUL bytes, or empty names).
pub(crate) fn validate_export_filenames(files: &[String]) -> LabResult<()> {
    let mut seen = std::collections::HashSet::with_capacity(files.len());
    for file in files {
        if file.is_empty()
            || file.starts_with('.')
            || file.contains('/')
            || file.contains('\\')
            || file.contains('\0')
        {
            return Err(LabError::invalid(
                format!("the archive names an odd file: {file:?}"),
                Some("Archive entries must be simple relative file names."),
            ));
        }
        if !seen.insert(file.as_str()) {
            return Err(LabError::invalid(
                format!("the archive lists duplicate file: {file:?}"),
                None,
            ));
        }
    }
    Ok(())
}

/// Verify that restored domain XML after `{{dir}}` substitution still belongs to this instance
/// and keeps every non-cdrom `<disk>` and `<nvram>` path confined inside `mdir` (with no raw
/// host block devices).
pub(crate) fn validate_import_restored_xml(
    xml: &str,
    expected_name: &str,
    mdir: &Path,
    name_prefix: &str,
    instance_id: &str,
) -> LabResult<()> {
    let facts = crate::inspect::parse_domain(xml)?;
    if facts.name != expected_name {
        return Err(LabError::invalid(
            format!(
                "restored domain <name> '{}' does not match backend_ref '{expected_name}'",
                facts.name
            ),
            None,
        ));
    }
    let class = crate::guard::classify(
        expected_name,
        facts.testlab.as_ref(),
        name_prefix,
        instance_id,
    );
    if class != crate::guard::DomainClass::Ours {
        return Err(LabError::forbidden(
            format!("restored archive '{expected_name}' does not belong to this Testlab instance"),
            None,
        ));
    }

    // Reject any non-cdrom raw block device (<disk type='block'> or <source dev=...>).
    let doc = roxmltree::Document::parse(xml)
        .map_err(|e| LabError::invalid(format!("invalid restored domain XML: {e}"), None))?;
    if let Some(devs) = doc
        .root_element()
        .children()
        .find(|n| n.is_element() && n.has_tag_name("devices"))
    {
        for disk in devs
            .children()
            .filter(|n| n.is_element() && n.has_tag_name("disk"))
        {
            let device = disk.attribute("device").unwrap_or("disk");
            if device == "cdrom" {
                continue;
            }
            if disk.attribute("type") != Some("file") {
                return Err(LabError::invalid(
                    format!(
                        "restored archive disk uses unsupported type {:?}",
                        disk.attribute("type")
                    ),
                    Some("Restored disks must use type='file' confined to the machine directory."),
                ));
            }
            if disk
                .children()
                .any(|c| c.is_element() && c.has_tag_name("source") && c.attribute("dev").is_some())
            {
                return Err(LabError::invalid(
                    "restored archive disk references a host block device",
                    None,
                ));
            }
        }
    }

    let canon_mdir = mdir.canonicalize().ok();
    let check_path = |p: &Path, kind: &str| -> LabResult<()> {
        if !is_confined_to_dir(p, mdir) {
            return Err(LabError::invalid(
                format!(
                    "restored archive {kind} path '{}' escapes machine directory '{}'",
                    p.display(),
                    mdir.display()
                ),
                None,
            ));
        }
        if let Some(ref cdir) = canon_mdir
            && p.exists()
        {
            let canon_p = p.canonicalize().map_err(|e| {
                LabError::invalid(
                    format!(
                        "couldn't resolve restored {kind} path '{}': {e}",
                        p.display()
                    ),
                    None,
                )
            })?;
            if !canon_p.starts_with(cdir) {
                return Err(LabError::invalid(
                    format!(
                        "restored archive {kind} path '{}' resolves outside machine directory",
                        p.display()
                    ),
                    None,
                ));
            }
        }
        Ok(())
    };

    for d in facts.disks.iter().filter(|d| d.device != "cdrom") {
        let Some(src) = &d.source else { continue };
        check_path(src, "disk")?;
    }
    if let Some(nv) = &facts.nvram {
        check_path(nv, "nvram")?;
    }
    Ok(())
}

/// Name of the files an export writes for the machine's disk `source`: its own file name.
fn export_name(source: &Path) -> String {
    source
        .file_name()
        .map_or_else(|| "disk.qcow2".into(), |f| f.to_string_lossy().into_owned())
}

/// `(source, file name in the export)` pairs, and the base image the disks were linked to.
type ExportPlan = (Vec<(PathBuf, String)>, Option<String>);

/// What an export of a stopped domain will copy: `(source, file name in the export)`.
/// Only files inside the machine's own folder; refuses anything else.
pub(crate) fn export_plan(xml: &str, machine_dir: &Path) -> LabResult<ExportPlan> {
    let f = crate::inspect::parse_domain(xml)?;
    let mut files = Vec::new();
    for d in f.disks.iter().filter(|d| d.device == "disk") {
        let Some(src) = &d.source else { continue };
        if !is_confined_to_dir(src, machine_dir) {
            return Err(LabError::unsupported_with_hint(
                "Archiving a machine with disks outside its own folder",
                "Only machines Testlab created can be archived.",
            ));
        }
        files.push((src.clone(), export_name(src)));
    }
    if let Some(nv) = &f.nvram
        && is_confined_to_dir(nv, machine_dir)
    {
        files.push((nv.clone(), export_name(nv)));
    }
    if files.is_empty() {
        return Err(LabError::unsupported_with_hint(
            "Archiving a machine without disks",
            "There's nothing to archive.",
        ));
    }
    let mut names: Vec<&String> = files.iter().map(|(_, n)| n).collect();
    names.sort();
    names.dedup();
    if names.len() != files.len() {
        return Err(LabError::unsupported(
            "Archiving a machine whose disks share a file name",
        ));
    }
    let base = f.testlab.and_then(|t| t.base);
    Ok((files, base))
}

pub(crate) fn export_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
    dest: &Path,
    progress: &(dyn Fn(f32) + Send + Sync),
) -> LabResult<MachineExport> {
    let dom = lookup_for(inner, conn, name, crate::guard::Access::Use)?;
    if is_active(&dom, name)? {
        return Err(LabError::conflict(
            format!("'{name}' is running"),
            Some("Stop it first."),
        ));
    }
    if has_managed_save(&dom) {
        return Err(hibernated_conflict(
            name,
            "Resume and stop it, or use Force stop to discard its saved state before archiving.",
        ));
    }
    let mdir = inner.machine_dir(name);
    let xml = dom
        .xml_desc(sys::VIR_DOMAIN_XML_INACTIVE | sys::VIR_DOMAIN_XML_SECURE)
        .map_err(|e| from_virt(&e, &format!("read XML of '{name}'")))?;
    let (files, base) = export_plan(&xml, &mdir)?;
    std::fs::create_dir_all(dest)
        .map_err(|e| LabError::backend(format!("can't create {}: {e}", dest.display()), None))?;
    // Weigh progress by size: the main disk is nearly all of it.
    let sizes: Vec<u64> = files
        .iter()
        .map(|(s, _)| allocated_bytes(s).max(1))
        .collect();
    let total: u64 = sizes.iter().sum();
    let mut done = 0u64;
    let mut written = Vec::new();
    for ((src, file), size) in files.iter().zip(&sizes) {
        let out = dest.join(file);
        let before = done;
        let r = convert(
            src,
            &out,
            &ConvertOpts {
                compress: true,
                backing: None,
                ..Default::default()
            },
            &|p| progress((before as f64 + f64::from(p) * *size as f64) as f32 / total as f32),
        );
        if let Err(e) = r {
            for f in &written {
                let _ = std::fs::remove_file(dest.join(f));
            }
            return Err(e);
        }
        written.push(file.clone());
        done += size;
    }
    // Best-effort bundle of swtpm state for cross-node archive restores (§6.5).
    if xml.contains("<tpm")
        && let Some(uuid) = domain_uuid(&xml)
        && let Some(tpm_files) = stage_swtpm_state(Path::new(DEFAULT_SWTPM_DIR), &uuid, dest)
    {
        tracing::info!(%name, files = tpm_files.len(), "staged swtpm state into archive export");
    }
    let map = [(mdir, PathBuf::from(DIR_PLACEHOLDER))];
    let size_bytes = written.iter().map(|f| allocated_bytes(&dest.join(f))).sum();
    Ok(MachineExport {
        backend_ref: name.to_owned(),
        definition: rewrite_paths(&xml, &map),
        files: written,
        size_bytes,
        base_image: base,
    })
}

/// The system disk (first `disk` device, inside the machine's folder) of a domain XML.
pub(crate) fn system_disk(xml: &str, machine_dir: &Path) -> LabResult<PathBuf> {
    let f = crate::inspect::parse_domain(xml)?;
    f.disks
        .iter()
        .filter(|d| d.device == "disk")
        .find_map(|d| d.source.clone())
        .filter(|s| is_confined_to_dir(s, machine_dir))
        .ok_or_else(|| {
            LabError::unsupported_with_hint(
                "Making a base image from a machine whose disk is outside its own folder",
                "Only machines Testlab created can become base images.",
            )
        })
}

/// Flatten a stopped domain's system disk (and backing chain) into one uncompressed qcow2
/// at `dest`. Implements [`lab_core::ArchiveProvider::flatten_disk`] for [`crate::LibvirtProvider`].
pub(crate) fn flatten_disk_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
    dest: &Path,
    progress: &(dyn Fn(f32) + Send + Sync),
) -> LabResult<u64> {
    let dom = lookup_for(inner, conn, name, crate::guard::Access::Use)?;
    if is_active(&dom, name)? {
        return Err(LabError::conflict(
            format!("'{name}' is running"),
            Some("Stop it first."),
        ));
    }
    if has_managed_save(&dom) {
        return Err(hibernated_conflict(
            name,
            "Resume and stop it, or use Force stop to discard its saved state before making a base image.",
        ));
    }
    let xml = dom
        .xml_desc(sys::VIR_DOMAIN_XML_INACTIVE)
        .map_err(|e| from_virt(&e, &format!("read XML of '{name}'")))?;
    let src = system_disk(&xml, &inner.machine_dir(name))?;
    if let Some(d) = dest.parent() {
        std::fs::create_dir_all(d)
            .map_err(|e| LabError::backend(format!("can't create {}: {e}", d.display()), None))?;
    }
    convert(&src, dest, &ConvertOpts::default(), progress)?;
    Ok(allocated_bytes(dest))
}

pub(crate) fn export_size_blocking(inner: &Inner, conn: &Connect, name: &str) -> LabResult<u64> {
    let dom = lookup_for(inner, conn, name, crate::guard::Access::Use)?;
    let mdir = inner.machine_dir(name);
    let xml = dom
        .xml_desc(sys::VIR_DOMAIN_XML_INACTIVE)
        .map_err(|e| from_virt(&e, &format!("read XML of '{name}'")))?;
    let (files, _) = export_plan(&xml, &mdir)?;
    let mut total = 0;
    for (src, _) in files {
        total += measure_required(&src).unwrap_or_else(|_| allocated_bytes(&src));
    }
    Ok(total)
}

/// Validate that an archive's XML `<name>` matches `export.backend_ref` and carries ADR-0003
/// ownership metadata belonging to this Testlab instance before importing.
pub(crate) fn validate_import_definition(
    export: &MachineExport,
    name_prefix: &str,
    instance_id: &str,
) -> LabResult<()> {
    let name = &export.backend_ref;
    crate::guard::validate_new_name(name, name_prefix)?;
    let facts = crate::inspect::parse_domain(&export.definition)?;
    if facts.name != *name {
        return Err(LabError::invalid(
            format!(
                "archive domain <name> '{}' does not match backend_ref '{name}'",
                facts.name
            ),
            Some("Archive XML metadata must match its declared backend_ref."),
        ));
    }
    let class = crate::guard::classify(name, facts.testlab.as_ref(), name_prefix, instance_id);
    if class != crate::guard::DomainClass::Ours {
        return Err(LabError::forbidden(
            format!("archive '{name}' does not belong to this Testlab instance"),
            Some("Only archives exported by this Testlab instance may be imported."),
        ));
    }
    Ok(())
}

pub(crate) fn import_blocking(
    inner: &Inner,
    conn: &Connect,
    src: &Path,
    export: &MachineExport,
    base_image: Option<&str>,
    progress: &(dyn Fn(f32) + Send + Sync),
) -> LabResult<String> {
    let name = &export.backend_ref;
    validate_import_definition(export, &inner.cfg.name_prefix, &inner.cfg.instance_id)?;
    // Validate ALL archive file names BEFORE creating directories, staging, or rollback tracking
    // so a malicious absolute or `..` entry can NEVER trigger arbitrary host file deletion!
    validate_export_filenames(&export.files)?;
    if conn.lookup_domain_by_name(name).is_ok() {
        return Err(LabError::conflict(
            format!("a machine called '{name}' already exists on the host"),
            Some("It was restored already, or a machine with that name was made meanwhile."),
        ));
    }
    let mdir = inner.machine_dir(name);
    std::fs::create_dir_all(&inner.cfg.machines_dir).map_err(|e| {
        LabError::backend(
            format!("can't create {}: {e}", inner.cfg.machines_dir.display()),
            None,
        )
    })?;
    if let Err(e) = std::fs::create_dir(&mdir) {
        return Err(if e.kind() == std::io::ErrorKind::AlreadyExists {
            LabError::conflict(
                format!("leftover files exist in {}", mdir.display()),
                Some("Ask an admin to remove that folder, then restore again."),
            )
        } else {
            LabError::backend(format!("can't create {}: {e}", mdir.display()), None)
        });
    }
    let main_disk = crate::plan::DISK_FILE;
    let base = base_image
        .map(Path::new)
        .filter(|b| b.is_file())
        .map(|b| -> LabResult<(PathBuf, String)> {
            Ok((b.to_path_buf(), crate::disk::info(b)?.format))
        })
        .transpose()?;
    let sizes: Vec<u64> = export
        .files
        .iter()
        .map(|f| allocated_bytes(&src.join(f)).max(1))
        .collect();
    let total: u64 = sizes.iter().sum();
    let mut created_files: Vec<PathBuf> = Vec::with_capacity(export.files.len());
    let build = |created_files: &mut Vec<PathBuf>| -> LabResult<()> {
        let mut done = 0u64;
        for (file, size) in export.files.iter().zip(&sizes) {
            let dst = mdir.join(file);
            created_files.push(dst.clone());
            let before = done;
            let backing = base
                .as_ref()
                .filter(|_| file == main_disk)
                .map(|(b, f)| (b.as_path(), f.as_str()));
            convert(
                &src.join(file),
                &dst,
                &ConvertOpts {
                    compress: false,
                    backing,
                    ..Default::default()
                },
                &|p| progress((before as f64 + f64::from(p) * *size as f64) as f32 / total as f32),
            )?;
            done += size;
        }
        let dir = esc(&mdir.to_string_lossy());
        let xml = export.definition.replace(DIR_PLACEHOLDER, &dir);
        let xml = strip_missing_media(&xml, std::path::Path::exists)?;
        let xml = rewrite_firmware_paths(&xml, &inner.firmware)?;
        validate_import_restored_xml(
            &xml,
            name,
            &mdir,
            &inner.cfg.name_prefix,
            &inner.cfg.instance_id,
        )?;
        conn.define_domain_xml_flags(&xml, sys::VIR_DOMAIN_DEFINE_VALIDATE)
            .map_err(|e| from_virt(&e, &format!("define '{name}'")))?;
        // Best-effort restore of bundled swtpm state AFTER define succeeds so define failures
        // never leak /var/lib/libvirt/swtpm/<uuid> directories.
        if let Some(uuid) = domain_uuid(&xml) {
            match restore_swtpm_state(src, Path::new(DEFAULT_SWTPM_DIR), &uuid) {
                Ok(true) => tracing::info!(%name, "restored bundled swtpm state"),
                Ok(false) => {}
                Err(warn_msg) => {
                    tracing::warn!(
                        %name,
                        reason = %warn_msg,
                        "could not restore bundled swtpm state; continuing with fresh TPM state"
                    );
                }
            }
        }
        Ok(())
    };
    if let Err(e) = build(&mut created_files) {
        for f in &created_files {
            let _ = std::fs::remove_file(f);
        }
        let _ = std::fs::remove_dir(&mdir);
        return Err(e);
    }
    tracing::info!(%name, linked = base.is_some(), "restored machine from an archive");
    Ok(name.clone())
}

/// Remove the TPM state libvirt kept for an exported domain: define it briefly from its
/// definition (nothing is started) and undefine it with `VIR_DOMAIN_UNDEFINE_TPM`.
pub(crate) fn discard_blocking(
    inner: &Inner,
    conn: &Connect,
    export: &MachineExport,
) -> LabResult<()> {
    let name = &export.backend_ref;
    crate::guard::ensure_managed(name, &inner.cfg.name_prefix)?;
    // Only an export of this labd's own machine, and `<name>` MUST match `export.backend_ref`
    // (ADR-0003: prevents redefining/undefining a different domain named in crafted XML).
    let facts = crate::inspect::parse_domain(&export.definition)?;
    if facts.name != *name {
        return Err(LabError::invalid(
            format!(
                "archive domain <name> '{}' does not match backend_ref '{name}'",
                facts.name
            ),
            Some("Archive XML metadata must match its declared backend_ref."),
        ));
    }
    let class = crate::guard::classify(
        &facts.name,
        facts.testlab.as_ref(),
        &inner.cfg.name_prefix,
        &inner.cfg.instance_id,
    );
    if class != crate::guard::DomainClass::Ours
        || !export.definition.contains("<tpm")
        || conn.lookup_domain_by_name(&facts.name).is_ok()
    {
        return Ok(());
    }
    let gone = std::env::temp_dir().join("testlab-discarded-archive");
    let xml = export
        .definition
        .replace(DIR_PLACEHOLDER, &esc(&gone.to_string_lossy()));
    let dom: Domain = conn
        .define_domain_xml_flags(&xml, 0)
        .map_err(|e| from_virt(&e, &format!("clean up after '{name}'")))?;
    dom.undefine_flags(
        sys::VIR_DOMAIN_UNDEFINE_TPM
            | sys::VIR_DOMAIN_UNDEFINE_KEEP_NVRAM
            | sys::VIR_DOMAIN_UNDEFINE_SNAPSHOTS_METADATA,
    )
    .map_err(|e| from_virt(&e, &format!("clean up after '{name}'")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> Vec<(PathBuf, PathBuf)> {
        pairs
            .iter()
            .map(|(a, b)| (PathBuf::from(a), PathBuf::from(b)))
            .collect()
    }

    const DOMAIN: &str = r#"<domain type='kvm'>
  <name>tl-alice-box-1234</name>
  <metadata>
    <testlab:machine xmlns:testlab="https://testlab.local/schema/1" os="linux" variant="ubuntu" base="/data/images/golden/u.qcow2" created="x" instance="abc"/>
    <other:thing xmlns:other="urn:other">/data/machines/kept-as-text-but-rewritten?</other:thing>
  </metadata>
  <os firmware='efi'>
    <nvram format='qcow2'>/data/machines/tl-alice-box-1234/VARS.qcow2</nvram>
  </os>
  <devices>
    <disk type='file' device='disk'>
      <driver name='qemu' type='qcow2'/>
      <source file='/data/machines/tl-alice-box-1234/disk0.qcow2'/>
      <target dev='vda' bus='virtio'/>
    </disk>
    <disk type='file' device='cdrom'>
      <source file='/data/seeds/tl-alice-box-1234.iso'/>
      <target dev='sda' bus='sata'/>
    </disk>
    <disk type='file' device='cdrom'>
      <source file='/data-old/iso/ubuntu.iso'/>
      <target dev='sdb' bus='sata'/>
    </disk>
    <disk type='file' device='cdrom'>
      <source file='/data/images/iso-other/x.iso'/>
      <target dev='sdc' bus='sata'/>
    </disk>
  </devices>
</domain>"#;

    #[test]
    fn rewrites_only_whole_paths_under_the_folder() {
        let out = rewrite_paths(DOMAIN, &map(&[("/data", "/fast/tl")]));
        assert!(out.contains("<source file='/fast/tl/machines/tl-alice-box-1234/disk0.qcow2'/>"));
        assert!(out.contains(">/fast/tl/machines/tl-alice-box-1234/VARS.qcow2</nvram>"));
        assert!(out.contains("'/fast/tl/seeds/tl-alice-box-1234.iso'"));
        assert!(out.contains("base=\"/fast/tl/images/golden/u.qcow2\""));
        // A sibling folder that merely starts with the same letters is left alone.
        assert!(out.contains("'/data-old/iso/ubuntu.iso'"));
        // Everything else, other tools' metadata included, is unchanged.
        assert!(out.contains("instance=\"abc\""));
        assert!(out.contains("<other:thing xmlns:other=\"urn:other\">"));
        assert_eq!(
            out.replace("/fast/tl", "/data"),
            DOMAIN,
            "only the paths changed"
        );
    }

    #[test]
    fn longest_folder_wins_and_trailing_slashes_are_ignored() {
        let out = rewrite_paths(
            DOMAIN,
            &map(&[("/data/", "/a"), ("/data/images/iso-other", "/lib/")]),
        );
        assert!(out.contains("'/lib/x.iso'"));
        assert!(out.contains("'/a/seeds/tl-alice-box-1234.iso'"));
    }

    #[test]
    fn escaped_paths_are_matched_escaped() {
        let xml = "<d><source file='/my &amp; dir/x.qcow2'/></d>";
        let out = rewrite_paths(xml, &map(&[("/my & dir", "/new & <dir>")]));
        assert_eq!(
            out,
            "<d><source file='/new &amp; &lt;dir&gt;/x.qcow2'/></d>"
        );
    }

    #[test]
    fn exact_folder_value_is_rewritten() {
        let xml = "<a>/data</a><b x=\"/data\"/><c>/database</c>";
        assert_eq!(
            rewrite_paths(xml, &map(&[("/data", "/n")])),
            "<a>/n</a><b x=\"/n\"/><c>/database</c>"
        );
    }

    #[test]
    fn missing_media_are_ejected() {
        let out = strip_missing_media(DOMAIN, |p| !p.ends_with("ubuntu.iso")).unwrap();
        assert!(!out.contains("ubuntu.iso"));
        assert!(out.contains("tl-alice-box-1234.iso"));
        assert!(out.contains("<target dev='sdb' bus='sata'/>"));
        crate::inspect::parse_domain(&out).unwrap();
    }

    #[test]
    fn export_plan_takes_the_machine_folder_only() {
        let (files, base) =
            export_plan(DOMAIN, Path::new("/data/machines/tl-alice-box-1234")).unwrap();
        let names: Vec<&str> = files.iter().map(|(_, n)| n.as_str()).collect();
        assert_eq!(names, ["disk0.qcow2", "VARS.qcow2"]);
        assert_eq!(base.as_deref(), Some("/data/images/golden/u.qcow2"));
        let e = export_plan(DOMAIN, Path::new("/elsewhere")).unwrap_err();
        assert_eq!(e.code(), "unsupported");
    }

    #[test]
    fn placeholder_round_trip() {
        let mdir = PathBuf::from("/data/machines/tl-alice-box-1234");
        let def = rewrite_paths(DOMAIN, &[(mdir, PathBuf::from(DIR_PLACEHOLDER))]);
        assert!(def.contains("<source file='{{dir}}/disk0.qcow2'/>"));
        assert_eq!(
            def.replace(DIR_PLACEHOLDER, "/data/machines/tl-alice-box-1234"),
            DOMAIN
        );
    }

    #[test]
    fn progress_lines() {
        assert_eq!(
            parse_progress("    (0.00/100%)\r    (12.50/100%)\r"),
            Some(0.125)
        );
        assert_eq!(parse_progress("nothing"), None);
        assert_eq!(parse_progress("(100.00/100%)"), Some(1.0));
    }

    #[test]
    fn saved_definitions_rewrite_snapshots_too() {
        let d = SavedDefinition {
            name: "tl-x".into(),
            xml: "<domain><source file='/old/a'/></domain>".into(),
            snapshots: vec![(
                "<domainsnapshot><domain><source file='/old/a'/></domain></domainsnapshot>".into(),
                true,
            )],
        };
        let r = d.rewritten(&map(&[("/old", "/new")]));
        assert!(r.xml.contains("'/new/a'"));
        assert!(r.snapshots[0].0.contains("'/new/a'"));
        assert!(r.snapshots[0].1);
    }

    #[test]
    fn rewrites_ovmf_loader_and_vars_template_across_distros() {
        use crate::firmware::Firmware;

        // Domain exported on Debian/Ubuntu (/usr/share/OVMF) with Secure Boot.
        let debian_win11 = r"<domain type='kvm'>
  <name>tl-alice-win11-1234</name>
  <uuid>11111111-2222-3333-4444-555555555555</uuid>
  <os firmware='efi'>
    <type arch='x86_64' machine='q35'>hvm</type>
    <firmware>
      <feature enabled='yes' name='enrolled-keys'/>
      <feature enabled='yes' name='secure-boot'/>
    </firmware>
    <loader readonly='yes' secure='yes' type='pflash' format='raw'>/usr/share/OVMF/OVMF_CODE_4M.secboot.fd</loader>
    <nvram template='/usr/share/OVMF/OVMF_VARS_4M.ms.fd' templateFormat='raw' format='qcow2'>/var/lib/lab-node/machines/tl-alice-win11-1234/VARS.qcow2</nvram>
  </os>
</domain>";

        // Target Fedora/RHEL/Arch host using /usr/share/edk2/ovmf + Testlab-generated keys.
        let target_fw = FirmwareSet {
            uefi: Some(Firmware {
                code: PathBuf::from("/usr/share/edk2/ovmf/OVMF_CODE.fd"),
                code_format: "raw".into(),
                vars_template: PathBuf::from("/usr/share/edk2/ovmf/OVMF_VARS.fd"),
                vars_format: "raw".into(),
                secure_boot: false,
                enrolled_keys: false,
                generated_keys: false,
            }),
            secure: Some(Firmware {
                code: PathBuf::from("/usr/share/edk2/ovmf/OVMF_CODE.secboot.fd"),
                code_format: "raw".into(),
                vars_template: PathBuf::from("/var/lib/lab-node/firmware/OVMF_VARS.ms.fd"),
                vars_format: "raw".into(),
                secure_boot: true,
                enrolled_keys: true,
                generated_keys: true,
            }),
        };

        let rewritten = rewrite_firmware_paths(debian_win11, &target_fw).unwrap();
        assert!(
            rewritten.contains(
                "<loader readonly='yes' secure='yes' type='pflash' format='raw'>/usr/share/edk2/ovmf/OVMF_CODE.secboot.fd</loader>"
            ),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("template='/var/lib/lab-node/firmware/OVMF_VARS.ms.fd'"),
            "{rewritten}"
        );
        assert!(
            rewritten
                .contains(">/var/lib/lab-node/machines/tl-alice-win11-1234/VARS.qcow2</nvram>"),
            "{rewritten}"
        );
        // Because generated_keys == true, enrolled-keys must be flipped to 'no' so libvirt
        // doesn't fail descriptor matching.
        assert!(
            rewritten.contains("<feature enabled='no' name='enrolled-keys'/>"),
            "{rewritten}"
        );
        // Still valid XML.
        crate::inspect::parse_domain(&rewritten).unwrap();

        // Plain Linux UEFI domain uses `uefi` (non-secure) firmware.
        let ubuntu_linux = r"<domain type='kvm'>
  <name>tl-linux</name>
  <os firmware='efi'>
    <type arch='x86_64' machine='q35'>hvm</type>
    <firmware>
      <feature enabled='no' name='enrolled-keys'/>
      <feature enabled='no' name='secure-boot'/>
    </firmware>
    <loader readonly='yes' type='pflash' format='raw'>/usr/share/OVMF/OVMF_CODE_4M.fd</loader>
    <nvram format='qcow2'>/m/tl-linux/VARS.qcow2</nvram>
  </os>
</domain>";
        let rewritten_linux = rewrite_firmware_paths(ubuntu_linux, &target_fw).unwrap();
        assert!(
            rewritten_linux.contains(
                "<loader readonly='yes' type='pflash' format='raw'>/usr/share/edk2/ovmf/OVMF_CODE.fd</loader>"
            ),
            "{rewritten_linux}"
        );
        assert!(rewritten_linux.contains("<nvram format='qcow2'>/m/tl-linux/VARS.qcow2</nvram>"));

        // Non-UEFI BIOS domain is left completely unchanged.
        let bios = "<domain type='kvm'><name>bios</name><os><type>hvm</type></os></domain>";
        assert_eq!(rewrite_firmware_paths(bios, &target_fw).unwrap(), bios);

        // Missing matching firmware returns Unsupported.
        let empty = FirmwareSet::default();
        assert_eq!(
            rewrite_firmware_paths(debian_win11, &empty)
                .unwrap_err()
                .code(),
            "unsupported"
        );
    }

    #[test]
    fn swtpm_state_stages_and_restores_best_effort() {
        let tmp = tempfile::tempdir().unwrap();
        let src_swtpm_root = tmp.path().join("src-swtpm");
        let uuid = "11111111-2222-3333-4444-555555555555";
        std::fs::create_dir_all(src_swtpm_root.join(uuid).join("tpm2")).unwrap();
        std::fs::write(
            src_swtpm_root.join(uuid).join("tpm2/tpm2-00.permall"),
            b"tpm2-state-data",
        )
        .unwrap();

        let export_dir = tmp.path().join("export");
        std::fs::create_dir_all(&export_dir).unwrap();
        let staged = stage_swtpm_state(&src_swtpm_root, uuid, &export_dir).unwrap();
        assert_eq!(staged, vec!["swtpm/tpm2/tpm2-00.permall"]);

        let dst_swtpm_root = tmp.path().join("dst-swtpm");
        let restored = restore_swtpm_state(&export_dir, &dst_swtpm_root, uuid).unwrap();
        assert!(restored);
        assert_eq!(
            std::fs::read(dst_swtpm_root.join(uuid).join("tpm2/tpm2-00.permall")).unwrap(),
            b"tpm2-state-data"
        );
    }

    #[test]
    fn scans_active_backing_files_via_qemu_img_info() {
        if Command::new("qemu-img").arg("--version").output().is_err() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join("cache/sha256");
        let machines_dir = tmp.path().join("machines");
        let vm_dir = machines_dir.join("tl-vm-1");
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&vm_dir).unwrap();

        let base_sha = "a".repeat(64);
        let base_path = cache_dir.join(format!("{base_sha}.qcow2"));
        let overlay_path = vm_dir.join("disk0.qcow2");

        crate::disk::create_blank(&base_path, 1).unwrap();
        crate::disk::create_overlay(&base_path, "qcow2", &overlay_path, None).unwrap();

        let (paths, shas) = scan_active_backing_refs(&machines_dir);
        assert!(
            paths.contains(&base_path) || paths.contains(&base_path.canonicalize().unwrap()),
            "expected {base_path:?} in {paths:?}"
        );
        assert!(shas.contains(&base_sha), "expected {base_sha} in {shas:?}");
    }

    #[test]
    fn validate_import_definition_enforces_name_and_instance_id() {
        let make_export = |backend_ref: &str, xml_name: &str, instance_attr: &str| MachineExport {
            backend_ref: backend_ref.into(),
            definition: format!(
                "<domain type='kvm'><name>{xml_name}</name><metadata>\
                 <testlab:machine xmlns:testlab='{}' os='linux'{instance_attr}/>\
                 </metadata></domain>",
                crate::xml::TESTLAB_NS
            ),
            files: vec![],
            base_image: None,
            size_bytes: 0,
        };

        // Matching name and instance succeeds.
        assert!(
            validate_import_definition(
                &make_export("tl-a", "tl-a", " instance='inst-1'"),
                "tl-",
                "inst-1"
            )
            .is_ok()
        );

        // Mismatched XML <name> is rejected as Invalid.
        let err = validate_import_definition(
            &make_export("tl-a", "win11-legacy", " instance='inst-1'"),
            "tl-",
            "inst-1",
        )
        .unwrap_err();
        assert_eq!(err.code(), "invalid");

        // Foreign instance_id is rejected as Forbidden.
        let err = validate_import_definition(
            &make_export("tl-a", "tl-a", " instance='other-inst'"),
            "tl-",
            "inst-1",
        )
        .unwrap_err();
        assert_eq!(err.code(), "forbidden");

        // Missing instance_id (legacy/unowned) is rejected as Forbidden.
        let err = validate_import_definition(&make_export("tl-a", "tl-a", ""), "tl-", "inst-1")
            .unwrap_err();
        assert_eq!(err.code(), "forbidden");
    }

    #[test]
    fn storage_security_guards_reject_traversal_bad_filenames_and_utf8_tail_never_panics() {
        // 1. validate_export_filenames rejects absolute, .., empty, leading dot, and duplicates.
        assert!(validate_export_filenames(&["disk0.qcow2".into(), "VARS.qcow2".into()]).is_ok());
        assert!(validate_export_filenames(&["/etc/passwd".into()]).is_err());
        assert!(validate_export_filenames(&["../tl-victim/disk0.qcow2".into()]).is_err());
        assert!(validate_export_filenames(&[".hidden".into()]).is_err());
        assert!(validate_export_filenames(&[String::new()]).is_err());
        assert!(validate_export_filenames(&["disk0.qcow2".into(), "disk0.qcow2".into()]).is_err());

        // 2. export_plan and system_disk reject lexical `..` traversal bypass.
        let traversal_xml = "<domain type='kvm'><name>tl-a</name><devices>\
            <disk type='file' device='disk'>\
            <source file='/data/machines/tl-a/../tl-b/disk0.qcow2'/>\
            <target dev='vda'/></disk></devices></domain>";
        assert!(export_plan(traversal_xml, Path::new("/data/machines/tl-a")).is_err());
        assert!(system_disk(traversal_xml, Path::new("/data/machines/tl-a")).is_err());

        // 3. validate_import_restored_xml rejects external disks, .. escape, and raw block devices.
        let mdir = Path::new("/data/machines/tl-a");
        let make_xml = |disk_el: &str| {
            format!(
                "<domain type='kvm'><name>tl-a</name><metadata>\
                 <testlab:machine xmlns:testlab='{}' os='linux' instance='inst-1'/>\
                 </metadata><devices>{disk_el}</devices></domain>",
                crate::xml::TESTLAB_NS
            )
        };
        assert!(
            validate_import_restored_xml(
                &make_xml(
                    "<disk type='file' device='disk'><source file='/data/machines/tl-a/disk0.qcow2'/><target dev='vda'/></disk>"
                ),
                "tl-a",
                mdir,
                "tl-",
                "inst-1",
            )
            .is_ok()
        );
        assert!(
            validate_import_restored_xml(
                &make_xml(
                    "<disk type='file' device='disk'><source file='/data/machines/tl-other/disk0.qcow2'/><target dev='vda'/></disk>"
                ),
                "tl-a",
                mdir,
                "tl-",
                "inst-1",
            )
            .is_err()
        );
        assert!(
            validate_import_restored_xml(
                &make_xml(
                    "<disk type='file' device='disk'><source file='/data/machines/tl-a/../tl-other/disk0.qcow2'/><target dev='vda'/></disk>"
                ),
                "tl-a",
                mdir,
                "tl-",
                "inst-1",
            )
            .is_err()
        );
        assert!(
            validate_import_restored_xml(
                &make_xml(
                    "<disk type='block' device='disk'><source dev='/dev/null'/><target dev='vda'/></disk>"
                ),
                "tl-a",
                mdir,
                "tl-",
                "inst-1",
            )
            .is_err()
        );

        // 4. trim_progress_tail handles multi-byte UTF-8 without panicking on char boundary.
        let mut tail = "é".repeat(300);
        tail.push_str(" (50.00/100%)");
        trim_progress_tail(&mut tail);
        assert!(tail.len() <= 64);
        assert_eq!(parse_progress(&tail), Some(0.5));
    }

    #[test]
    fn merge_media_refs_adds_paths_and_normalized_sha256_stems() {
        let dir = tempfile::tempdir().unwrap();
        let sha = "A".repeat(64);
        let iso = dir.path().join(format!("{sha}.iso"));
        std::fs::write(&iso, b"iso").unwrap();
        let non_sha = dir.path().join("custom.iso");
        std::fs::write(&non_sha, b"iso").unwrap();

        let mut paths = HashSet::new();
        let mut shas = HashSet::new();
        merge_media_refs(&mut paths, &mut shas, [iso.clone(), non_sha.clone()]);

        assert!(paths.contains(&iso));
        assert!(paths.contains(&iso.canonicalize().unwrap()));
        assert!(paths.contains(&non_sha));
        assert!(shas.contains(&"a".repeat(64)));
        assert_eq!(shas.len(), 1);
    }
}
