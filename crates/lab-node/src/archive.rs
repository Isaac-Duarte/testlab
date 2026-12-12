//! Cross-node uncompressed `.tar` archive bundling and safe extraction (`tar >= 0.4.45`, §6.5).
//!
//! Uses [`tar`] inside [`tokio::task::spawn_blocking`] (pinned past `RUSTSEC-2026-0067`, avoiding
//! unmaintained `tokio-tar`) to pack already-compressed `qemu-img convert -c` `disk*.qcow2` files,
//! UEFI NVRAM, optional `swtpm/` state, and `export.json` metadata into a single content-verifiable
//! uncompressed `.tar` artifact.
//!
//! Safety invariants on extraction:
//! - Preflights free filesystem space via `rustix::fs::statvfs` before extracting.
//! - Rejects absolute paths, `..` parent traversal, NUL bytes, symlinks, hardlinks, FIFOs, and
//!   character/block device nodes (only regular files and directories are allowed).
//! - Unlinks the `.tar` archive immediately after successful unpack (when `unlink_tar_after` is
//!   `true`) to bound peak temporary disk usage.

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::{Component, Path, PathBuf};

use lab_core::{LabError, LabResult, MachineExport};
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;

/// Metadata filename written inside cross-node archive `.tar` bundles.
pub const ARCHIVE_MANIFEST_ENTRY: &str = "export.json";

/// Maximum directory recursion depth when packing an export directory.
const MAX_PACK_DEPTH: usize = 16;

/// Result of packing an export directory into a content-verifiable `.tar` archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackedArchive {
    pub path: PathBuf,
    pub sha256: String,
    pub size_bytes: u64,
}

/// Result of safely unpacking a `.tar` archive bundle.
#[derive(Debug, Clone, PartialEq)]
pub struct UnpackedArchive {
    pub extracted_files: Vec<PathBuf>,
    pub total_bytes: u64,
    pub manifest: Option<MachineExport>,
}

/// `Write` wrapper that computes SHA-256 and counts bytes written while delegating to an inner
/// writer (`BufWriter<File>`).
struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
    written: u64,
}

impl<W: io::Write> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            written: 0,
        }
    }

    fn finish(mut self) -> io::Result<(W, String, u64)> {
        self.inner.flush()?;
        let digest = hex::encode(self.hasher.finalize());
        Ok((self.inner, digest, self.written))
    }
}

impl<W: io::Write> io::Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.written = self.written.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Pack `src_dir` (e.g. `disk*.qcow2`, `VARS.qcow2`, optional `swtpm/` state) plus `export`
/// metadata (`export.json`) into an uncompressed `.tar` at `dest_tar` inside `spawn_blocking`.
///
/// Writes to a sibling `.part` file, computes SHA-256 while streaming, `sync_all()`s, and
/// atomically renames into `dest_tar`. Rejects symlinks inside `src_dir`.
pub async fn pack_archive_dir(
    src_dir: &Path,
    export: &MachineExport,
    dest_tar: &Path,
    cancel: &CancellationToken,
) -> LabResult<PackedArchive> {
    let src_dir = src_dir.to_path_buf();
    let export = export.clone();
    let dest_tar = dest_tar.to_path_buf();
    let cancel = cancel.clone();

    tokio::task::spawn_blocking(move || {
        pack_archive_blocking(&src_dir, &export, &dest_tar, &cancel)
    })
    .await
    .map_err(|e| LabError::backend(format!("archive pack task panicked: {e}"), None))?
}

fn pack_archive_blocking(
    src_dir: &Path,
    export: &MachineExport,
    dest_tar: &Path,
    cancel: &CancellationToken,
) -> LabResult<PackedArchive> {
    if cancel.is_cancelled() {
        return Err(LabError::backend("Archive packing cancelled", None));
    }
    let parent = dest_tar
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| LabError::invalid("Archive destination has no parent directory", None))?;
    std::fs::create_dir_all(parent).map_err(|e| {
        LabError::backend(
            format!("Couldn't create directory {}: {e}", parent.display()),
            None,
        )
    })?;

    let part_path = dest_tar.with_extension("tar.part");
    let _ = std::fs::remove_file(&part_path);

    let result = (|| -> LabResult<(String, u64)> {
        let file = File::create(&part_path).map_err(|e| {
            LabError::backend(
                format!("Couldn't create archive file {}: {e}", part_path.display()),
                None,
            )
        })?;
        let writer = HashingWriter::new(io::BufWriter::with_capacity(256 * 1024, file));
        let mut builder = tar::Builder::new(writer);
        builder.follow_symlinks(false);

        // 1. Write export.json manifest entry first.
        let manifest_bytes = serde_json::to_vec_pretty(export).map_err(|e| {
            LabError::backend(format!("Couldn't encode archive manifest: {e}"), None)
        })?;
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(manifest_bytes.len() as u64);
        header.set_mode(0o640);
        header.set_cksum();
        builder
            .append_data(
                &mut header,
                ARCHIVE_MANIFEST_ENTRY,
                manifest_bytes.as_slice(),
            )
            .map_err(|e| {
                LabError::backend(format!("Couldn't write archive manifest: {e}"), None)
            })?;

        // 2. Walk src_dir deterministically and append regular files and directories.
        let mut rel_entries = Vec::new();
        collect_pack_entries(src_dir, Path::new(""), 0, &mut rel_entries)?;
        rel_entries.sort();

        for (rel_path, is_dir) in rel_entries {
            if cancel.is_cancelled() {
                return Err(LabError::backend("Archive packing cancelled", None));
            }
            if rel_path == Path::new(ARCHIVE_MANIFEST_ENTRY) {
                continue;
            }
            let full_path = src_dir.join(&rel_path);
            if is_dir {
                builder.append_dir(&rel_path, &full_path).map_err(|e| {
                    LabError::backend(
                        format!(
                            "Couldn't add directory {} to archive: {e}",
                            rel_path.display()
                        ),
                        None,
                    )
                })?;
            } else {
                append_file_cancellable(&mut builder, &rel_path, &full_path, cancel)?;
            }
        }

        let hashing = builder
            .into_inner()
            .map_err(|e| LabError::backend(format!("Couldn't finalize tar archive: {e}"), None))?;
        let (buf_writer, sha256, size_bytes) = hashing
            .finish()
            .map_err(|e| LabError::backend(format!("Couldn't flush tar archive: {e}"), None))?;
        let file = buf_writer
            .into_inner()
            .map_err(|e| LabError::backend(format!("Couldn't flush tar buffer: {e}"), None))?;
        file.sync_all()
            .map_err(|e| LabError::backend(format!("Couldn't fsync tar archive: {e}"), None))?;
        drop(file);

        std::fs::rename(&part_path, dest_tar).map_err(|e| {
            LabError::backend(
                format!("Couldn't move archive into {}: {e}", dest_tar.display()),
                None,
            )
        })?;
        Ok((sha256, size_bytes))
    })();

    match result {
        Ok((sha256, size_bytes)) => Ok(PackedArchive {
            path: dest_tar.to_path_buf(),
            sha256,
            size_bytes,
        }),
        Err(e) => {
            let _ = std::fs::remove_file(&part_path);
            Err(e)
        }
    }
}

fn collect_pack_entries(
    root: &Path,
    rel: &Path,
    depth: usize,
    out: &mut Vec<(PathBuf, bool)>,
) -> LabResult<()> {
    if depth > MAX_PACK_DEPTH {
        return Err(LabError::invalid(
            "Archive source directory nesting exceeds safe limit",
            None,
        ));
    }
    let dir = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let entries = std::fs::read_dir(&dir).map_err(|e| {
        LabError::backend(
            format!("Couldn't read export directory {}: {e}", dir.display()),
            None,
        )
    })?;
    for entry in entries {
        let entry = entry
            .map_err(|e| LabError::backend(format!("Couldn't read directory entry: {e}"), None))?;
        let file_name = entry.file_name();
        let entry_path = entry.path();
        let meta = std::fs::symlink_metadata(&entry_path).map_err(|e| {
            LabError::backend(format!("Couldn't stat {}: {e}", entry_path.display()), None)
        })?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            return Err(LabError::invalid(
                format!(
                    "Refusing to pack symlink {} into archive",
                    entry_path.display()
                ),
                None,
            ));
        }
        let child_rel = if rel.as_os_str().is_empty() {
            PathBuf::from(&file_name)
        } else {
            rel.join(&file_name)
        };
        if ft.is_dir() {
            out.push((child_rel.clone(), true));
            collect_pack_entries(root, &child_rel, depth + 1, out)?;
        } else if ft.is_file() {
            out.push((child_rel, false));
        } else {
            return Err(LabError::invalid(
                format!(
                    "Refusing to pack special file {} into archive",
                    entry_path.display()
                ),
                None,
            ));
        }
    }
    Ok(())
}

fn append_file_cancellable<W: io::Write>(
    builder: &mut tar::Builder<W>,
    rel_path: &Path,
    full_path: &Path,
    cancel: &CancellationToken,
) -> LabResult<()> {
    let meta = std::fs::symlink_metadata(full_path).map_err(|e| {
        LabError::backend(format!("Couldn't stat {}: {e}", full_path.display()), None)
    })?;
    if !meta.file_type().is_file() {
        return Err(LabError::invalid(
            format!("Refusing non-regular file {}", full_path.display()),
            None,
        ));
    }
    let file = File::open(full_path).map_err(|e| {
        LabError::backend(format!("Couldn't open {}: {e}", full_path.display()), None)
    })?;

    let mut header = tar::Header::new_gnu();
    header.set_metadata_in_mode(&meta, tar::HeaderMode::Deterministic);
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(meta.len());
    header.set_cksum();

    let reader = CancelReader {
        inner: file,
        cancel: cancel.clone(),
    };
    builder
        .append_data(&mut header, rel_path, reader)
        .map_err(|e| {
            if cancel.is_cancelled() {
                LabError::backend("Archive packing cancelled", None)
            } else {
                LabError::backend(
                    format!("Couldn't pack {} into archive: {e}", rel_path.display()),
                    None,
                )
            }
        })
}

struct CancelReader<R> {
    inner: R,
    cancel: CancellationToken,
}

impl<R: io::Read> io::Read for CancelReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "archive operation cancelled",
            ));
        }
        self.inner.read(buf)
    }
}

/// Safely unpack an uncompressed `.tar` archive at `tar_path` into `dest_dir` inside
/// `spawn_blocking`.
///
/// - Checks available filesystem space on `dest_dir` (`>= tar_size_bytes`) before extracting.
/// - Rejects absolute paths, `..` traversal, NUL bytes, symlinks, hardlinks, FIFOs, and device
///   nodes.
/// - Unlinks `tar_path` immediately after successful extraction when `unlink_tar_after` is `true`.
pub async fn unpack_archive_tar(
    tar_path: &Path,
    dest_dir: &Path,
    unlink_tar_after: bool,
    cancel: &CancellationToken,
) -> LabResult<UnpackedArchive> {
    unpack_archive_tar_with_free_space_override(tar_path, dest_dir, unlink_tar_after, None, cancel)
        .await
}

/// Same as [`unpack_archive_tar`], with an optional `free_space_override` (used by unit tests to
/// exercise free-space preflight rejection deterministically).
pub async fn unpack_archive_tar_with_free_space_override(
    tar_path: &Path,
    dest_dir: &Path,
    unlink_tar_after: bool,
    free_space_override: Option<u64>,
    cancel: &CancellationToken,
) -> LabResult<UnpackedArchive> {
    let tar_path = tar_path.to_path_buf();
    let dest_dir = dest_dir.to_path_buf();
    let cancel = cancel.clone();

    tokio::task::spawn_blocking(move || {
        unpack_archive_blocking(
            &tar_path,
            &dest_dir,
            unlink_tar_after,
            free_space_override,
            &cancel,
        )
    })
    .await
    .map_err(|e| LabError::backend(format!("archive unpack task panicked: {e}"), None))?
}

/// Available bytes on the filesystem containing `path` (walking up missing ancestors).
pub fn available_disk_bytes(path: &Path) -> Option<u64> {
    let mut cur = Some(path);
    while let Some(p) = cur {
        match rustix::fs::statvfs(p) {
            Ok(st) => {
                let block_size = if st.f_frsize > 0 {
                    u128::from(st.f_frsize)
                } else {
                    u128::from(st.f_bsize)
                };
                let avail = u128::from(st.f_bavail).saturating_mul(block_size);
                return Some(avail.min(u128::from(u64::MAX)) as u64);
            }
            Err(rustix::io::Errno::NOENT) => {
                cur = p.parent();
            }
            Err(_) => return None,
        }
    }
    None
}

/// Validate a tar entry path strictly: relative only, no `..`, no root/prefix, no NUL bytes.
pub fn sanitize_tar_entry_path(raw: &Path) -> LabResult<PathBuf> {
    if raw.as_os_str().is_empty() {
        return Err(LabError::invalid(
            "Tar archive contains an empty entry path",
            None,
        ));
    }
    if raw.to_string_lossy().contains('\0') {
        return Err(LabError::invalid(
            "Tar archive entry path contains a NUL byte",
            None,
        ));
    }
    let mut clean = PathBuf::new();
    for comp in raw.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                if seg.is_empty() {
                    continue;
                }
                clean.push(seg);
            }
            Component::ParentDir => {
                return Err(LabError::invalid(
                    format!(
                        "Tar archive entry escapes destination via '..': {}",
                        raw.display()
                    ),
                    Some("Archive appears malformed or malicious and was rejected."),
                ));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(LabError::invalid(
                    format!(
                        "Tar archive entry uses a forbidden absolute path: {}",
                        raw.display()
                    ),
                    Some("Archive appears malformed or malicious and was rejected."),
                ));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(LabError::invalid(
            format!(
                "Tar archive entry resolves to empty path: {}",
                raw.display()
            ),
            None,
        ));
    }
    Ok(clean)
}

fn unpack_archive_blocking(
    tar_path: &Path,
    dest_dir: &Path,
    unlink_tar_after: bool,
    free_space_override: Option<u64>,
    cancel: &CancellationToken,
) -> LabResult<UnpackedArchive> {
    if cancel.is_cancelled() {
        return Err(LabError::backend("Archive extraction cancelled", None));
    }

    let tar_meta = std::fs::symlink_metadata(tar_path).map_err(|e| {
        LabError::backend(
            format!("Couldn't stat archive {}: {e}", tar_path.display()),
            None,
        )
    })?;
    if !tar_meta.file_type().is_file() {
        return Err(LabError::invalid(
            format!("Archive path {} is not a regular file", tar_path.display()),
            None,
        ));
    }
    let tar_size = tar_meta.len();

    // Preflight free space: uncompressed tar payload cannot exceed tar file size.
    let free_bytes = free_space_override.or_else(|| available_disk_bytes(dest_dir));
    if let Some(avail) = free_bytes
        && avail < tar_size
    {
        return Err(LabError::Capacity {
            message: format!(
                "Not enough free disk space to unpack archive (need {} MiB, have {} MiB)",
                tar_size.div_ceil(1024 * 1024),
                avail / (1024 * 1024)
            ),
            hint: Some("Free up space in the worker node's data directory and retry.".into()),
        });
    }

    std::fs::create_dir_all(dest_dir).map_err(|e| {
        LabError::backend(
            format!(
                "Couldn't create archive unpack dir {}: {e}",
                dest_dir.display()
            ),
            None,
        )
    })?;
    let canon_dest = dest_dir.canonicalize().map_err(|e| {
        LabError::backend(
            format!(
                "Couldn't resolve archive unpack dir {}: {e}",
                dest_dir.display()
            ),
            None,
        )
    })?;

    let mut extracted_files = Vec::new();
    let mut created_dirs = Vec::new();
    let mut total_bytes = 0u64;

    let unpack_result = (|| -> LabResult<()> {
        let tar_file = File::open(tar_path).map_err(|e| {
            LabError::backend(
                format!("Couldn't open archive {}: {e}", tar_path.display()),
                None,
            )
        })?;
        let mut archive = tar::Archive::new(io::BufReader::with_capacity(256 * 1024, tar_file));
        let entries = archive
            .entries()
            .map_err(|e| LabError::invalid(format!("Invalid tar archive: {e}"), None))?;

        for entry_res in entries {
            if cancel.is_cancelled() {
                return Err(LabError::backend("Archive extraction cancelled", None));
            }
            let mut entry = entry_res
                .map_err(|e| LabError::invalid(format!("Corrupt tar archive entry: {e}"), None))?;
            let entry_type = entry.header().entry_type();

            // Strictly allow ONLY regular files and directories (reject symlinks, hardlinks,
            // device nodes, FIFOs, etc.).
            match entry_type {
                tar::EntryType::Regular | tar::EntryType::Directory => {}
                tar::EntryType::Symlink | tar::EntryType::Link => {
                    return Err(LabError::invalid(
                        "Tar archive contains a forbidden symlink or hardlink entry",
                        Some("Archive was rejected for safety."),
                    ));
                }
                tar::EntryType::Char | tar::EntryType::Block | tar::EntryType::Fifo => {
                    return Err(LabError::invalid(
                        "Tar archive contains a forbidden device or FIFO entry",
                        Some("Archive was rejected for safety."),
                    ));
                }
                other => {
                    return Err(LabError::invalid(
                        format!("Tar archive contains an unsupported entry type: {other:?}"),
                        Some("Archive was rejected for safety."),
                    ));
                }
            }

            let raw_path = entry.path().map_err(|e| {
                LabError::invalid(format!("Invalid path in tar archive: {e}"), None)
            })?;
            // Check raw path bytes too (tar::Entry::path strips some prefixes on certain inputs;
            // checking path_bytes catches absolute paths and `..` before normalization).
            let raw_bytes = entry.path_bytes();
            if raw_bytes.starts_with(b"/") || raw_bytes.contains(&0) {
                return Err(LabError::invalid(
                    format!(
                        "Tar archive entry uses a forbidden absolute or NUL path: {}",
                        raw_path.display()
                    ),
                    Some("Archive was rejected for safety."),
                ));
            }
            let clean_rel = sanitize_tar_entry_path(&raw_path)?;
            let target = canon_dest.join(&clean_rel);

            // Ensure no existing intermediate component is a symlink and target stays inside dest.
            ensure_no_symlink_components(&canon_dest, &clean_rel)?;

            if entry_type == tar::EntryType::Directory {
                if !target.exists() {
                    std::fs::create_dir_all(&target).map_err(|e| {
                        LabError::backend(
                            format!("Couldn't create dir {}: {e}", target.display()),
                            None,
                        )
                    })?;
                    created_dirs.push(target);
                }
                continue;
            }

            let entry_size = entry.size();
            total_bytes = total_bytes.saturating_add(entry_size);
            if total_bytes > tar_size {
                return Err(LabError::invalid(
                    "Tar archive claims more payload bytes than archive size",
                    Some("Archive appears corrupted or crafted and was rejected."),
                ));
            }

            if let Some(parent) = target.parent()
                && !parent.exists()
            {
                std::fs::create_dir_all(parent).map_err(|e| {
                    LabError::backend(
                        format!("Couldn't create dir {}: {e}", parent.display()),
                        None,
                    )
                })?;
            }

            let mut out_file = File::create(&target).map_err(|e| {
                LabError::backend(
                    format!("Couldn't create unpacked file {}: {e}", target.display()),
                    None,
                )
            })?;
            extracted_files.push(clean_rel);

            let mut buf = vec![0u8; 256 * 1024];
            loop {
                if cancel.is_cancelled() {
                    return Err(LabError::backend("Archive extraction cancelled", None));
                }
                let n = entry.read(&mut buf).map_err(|e| {
                    LabError::invalid(format!("Failed reading tar entry payload: {e}"), None)
                })?;
                if n == 0 {
                    break;
                }
                out_file.write_all(&buf[..n]).map_err(|e| {
                    LabError::backend(
                        format!("Failed writing unpacked file {}: {e}", target.display()),
                        None,
                    )
                })?;
            }
            out_file.sync_all().map_err(|e| {
                LabError::backend(
                    format!("Failed syncing unpacked file {}: {e}", target.display()),
                    None,
                )
            })?;
        }
        Ok(())
    })();

    if let Err(e) = unpack_result {
        for rel in &extracted_files {
            let _ = std::fs::remove_file(canon_dest.join(rel));
        }
        for d in created_dirs.iter().rev() {
            let _ = std::fs::remove_dir_all(d);
        }
        return Err(e);
    }

    let manifest_path = canon_dest.join(ARCHIVE_MANIFEST_ENTRY);
    let manifest =
        if manifest_path.is_file() {
            let raw = std::fs::read_to_string(&manifest_path).map_err(|e| {
                LabError::invalid(format!("Couldn't read archive export.json: {e}"), None)
            })?;
            Some(serde_json::from_str::<MachineExport>(&raw).map_err(|e| {
                LabError::invalid(format!("Invalid archive export.json: {e}"), None)
            })?)
        } else {
            None
        };

    if unlink_tar_after && let Err(e) = std::fs::remove_file(tar_path) {
        tracing::warn!(
            path = %tar_path.display(),
            error = %e,
            "failed to unlink archive tar immediately after unpack"
        );
    }

    Ok(UnpackedArchive {
        extracted_files,
        total_bytes,
        manifest,
    })
}

fn ensure_no_symlink_components(root: &Path, rel: &Path) -> LabResult<()> {
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            return Err(LabError::invalid(
                format!("Unsafe tar path component in {}", rel.display()),
                None,
            ));
        };
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(LabError::invalid(
                        format!("Refusing to extract through symlink {}", cur.display()),
                        None,
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(LabError::backend(
                    format!("Couldn't inspect {}: {e}", cur.display()),
                    None,
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_export() -> MachineExport {
        MachineExport {
            backend_ref: "tl-alice-win11-1234".into(),
            definition: "<domain><name>tl-alice-win11-1234</name></domain>".into(),
            files: vec!["disk0.qcow2".into(), "VARS.qcow2".into()],
            size_bytes: 24,
            base_image: Some("abc123".into()),
        }
    }

    #[tokio::test]
    async fn pack_and_unpack_round_trip_with_swtpm_and_unlinks_tar() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join("swtpm/tpm2")).unwrap();
        std::fs::write(src.join("disk0.qcow2"), b"compressed-qcow2-bytes").unwrap();
        std::fs::write(src.join("VARS.qcow2"), b"nvram-bytes").unwrap();
        std::fs::write(src.join("swtpm/tpm2/tpm2-00.permall"), b"tpm-state").unwrap();

        let tar_path = tmp.path().join("archive.tar");
        let export = sample_export();
        let cancel = CancellationToken::new();

        let packed = pack_archive_dir(&src, &export, &tar_path, &cancel)
            .await
            .unwrap();
        assert!(tar_path.is_file());
        assert_eq!(packed.sha256.len(), 64);
        assert!(packed.size_bytes > 0);

        // Verify computed SHA-256 matches actual bytes on disk.
        let disk_bytes = std::fs::read(&tar_path).unwrap();
        assert_eq!(disk_bytes.len() as u64, packed.size_bytes);
        assert_eq!(hex::encode(Sha256::digest(&disk_bytes)), packed.sha256);

        let dest = tmp.path().join("dest");
        let unpacked = unpack_archive_tar(&tar_path, &dest, true, &cancel)
            .await
            .unwrap();
        // Tar must be unlinked immediately after unpack.
        assert!(!tar_path.exists());
        assert_eq!(unpacked.manifest, Some(export));
        assert_eq!(
            std::fs::read(dest.join("disk0.qcow2")).unwrap(),
            b"compressed-qcow2-bytes"
        );
        assert_eq!(
            std::fs::read(dest.join("VARS.qcow2")).unwrap(),
            b"nvram-bytes"
        );
        assert_eq!(
            std::fs::read(dest.join("swtpm/tpm2/tpm2-00.permall")).unwrap(),
            b"tpm-state"
        );
    }

    /// Build a raw tar file containing a hand-crafted header (bypassing `tar::Builder`'s own
    /// path guards so we can genuinely test malicious archives!).
    fn write_crafted_tar(
        path: &Path,
        name: &[u8],
        entry_type: tar::EntryType,
        link: Option<&[u8]>,
    ) {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(entry_type);
        header.set_size(0);
        header.set_mode(0o644);
        {
            let raw = header.as_gnu_mut().unwrap();
            raw.name[..name.len()].copy_from_slice(name);
            if let Some(target) = link {
                raw.linkname[..target.len()].copy_from_slice(target);
            }
        }
        header.set_cksum();

        let mut bytes = Vec::new();
        bytes.extend_from_slice(header.as_bytes());
        // Two 512-byte zero blocks terminate a tar stream.
        bytes.extend_from_slice(&[0u8; 1024]);
        std::fs::write(path, bytes).unwrap();
    }

    #[tokio::test]
    async fn unpack_rejects_traversal_absolute_symlinks_hardlinks_and_devices() {
        type BadTarCase<'a> = (&'a str, &'a [u8], tar::EntryType, Option<&'a [u8]>);

        let tmp = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();

        let cases: &[BadTarCase<'_>] = &[
            ("abs.tar", b"/etc/passwd", tar::EntryType::Regular, None),
            (
                "dotdot.tar",
                b"../escape.txt",
                tar::EntryType::Regular,
                None,
            ),
            (
                "nested_dotdot.tar",
                b"sub/../../escape.txt",
                tar::EntryType::Regular,
                None,
            ),
            (
                "symlink.tar",
                b"link",
                tar::EntryType::Symlink,
                Some(b"/etc/passwd"),
            ),
            (
                "hardlink.tar",
                b"hlink",
                tar::EntryType::Link,
                Some(b"/etc/passwd"),
            ),
            ("chardev.tar", b"devnull", tar::EntryType::Char, None),
            ("blockdev.tar", b"sda", tar::EntryType::Block, None),
            ("fifo.tar", b"pipe", tar::EntryType::Fifo, None),
        ];

        for (file, name, kind, link) in cases {
            let tar_path = tmp.path().join(file);
            write_crafted_tar(&tar_path, name, *kind, *link);
            let dest = tmp.path().join(format!("out-{file}"));
            let err = unpack_archive_tar(&tar_path, &dest, false, &cancel)
                .await
                .unwrap_err();
            assert_eq!(err.code(), "invalid", "case {file} got {err}");
        }
    }

    #[tokio::test]
    async fn unpack_preflights_free_space_before_extracting() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("disk0.qcow2"), vec![42u8; 4096]).unwrap();

        let tar_path = tmp.path().join("big.tar");
        let cancel = CancellationToken::new();
        pack_archive_dir(&src, &sample_export(), &tar_path, &cancel)
            .await
            .unwrap();

        let dest = tmp.path().join("dest");
        let err = unpack_archive_tar_with_free_space_override(
            &tar_path,
            &dest,
            true,
            Some(1024), // less than tar size
            &cancel,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), "capacity");
        // Tar should NOT have been unlinked on failed preflight.
        assert!(tar_path.exists());
    }
}
