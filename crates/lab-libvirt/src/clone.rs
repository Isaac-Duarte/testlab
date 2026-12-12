//! Fast, copy-on-write machine forking on libvirt.
//!
//! **Critical safety invariant:** a forked child NEVER uses another machine's mutable disk as a
//! qcow2 backing file. Parent and child are completely independent after cloning so mutating,
//! snapshotting, or deleting the parent can never corrupt or break the child.
//!
//! Four source modes are supported:
//! 1. **Stopped machine, current state** (`snapshot: None`, inactive): uses instant filesystem
//!    reflink copy (`cp --reflink=auto --sparse=always`) when the disk is qcow2 with no internal
//!    snapshots and no backing file inside `machines_dir`; otherwise extracts only the delta
//!    against the immutable golden base via `qemu-img convert -O qcow2 [-B <golden_base>]`.
//! 2. **Hibernated warm checkpoint** (`!running && has_managed_save`): the source VM's disks are
//!    quiescent on disk and cloned via reflink/delta extraction into a completely independent
//!    child with a fresh domain UUID and fresh MAC address (never mutating or sharing the
//!    parent's managed-save memory image, avoiding DHCP/ARP collisions per ADR-0005).
//! 3. **Specific internal snapshot** (`snapshot: Some(name)`, running, stopped, or hibernated):
//!    extracts the snapshot's delta against the immutable golden base via
//!    `qemu-img convert -U -f qcow2 -l snapshot.name=<name> -O qcow2 [-B <golden_base>]`.
//! 4. **Running machine, current state** (`snapshot: None`, active): creates a temporary internal
//!    snapshot (`_tl-fork-<8hex>`), extracts disks and NVRAM as in (3), and unconditionally
//!    deletes the temporary snapshot in a cleanup guard (even on error).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use lab_core::{CloneSpec, LabError, LabResult};
use virt::connect::Connect;
use virt::domain::Domain;
use virt::enumutil::Enum;
use virt::error::ErrorNumber;
use virt::sys;

use crate::clone_xml::{self, CloneXmlParams};
use crate::connection::{Inner, has_managed_save, is_active, lookup_for};
use crate::disk::{self, DetailedImageInfo};
use crate::error::from_virt;
use crate::guard::{self, Access};
use crate::inspect;
use crate::storage::{self, ConvertOpts};
use crate::xml;

/// Source domain execution state observed before cloning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloneSourceState {
    /// Inactive domain with no managed save image (standard cold/golden checkpoint).
    Stopped,
    /// Inactive domain with a libvirt managed save image (hibernated warm checkpoint).
    ///
    /// Its qcow2 disks are quiescent on disk and can be reflink-cloned or snapshot-forked into an
    /// independent child with a fresh UUID and MAC address without touching or sharing the
    /// parent's saved memory image.
    Hibernated,
    /// Active domain; current-state clones take a temporary internal snapshot (`_tl-fork-*`).
    Running,
}

impl CloneSourceState {
    pub(crate) const fn from_flags(running: bool, managed_save: bool) -> Self {
        if running {
            Self::Running
        } else if managed_save {
            Self::Hibernated
        } else {
            Self::Stopped
        }
    }

    pub(crate) const fn is_running(self) -> bool {
        matches!(self, Self::Running)
    }

    pub(crate) const fn is_hibernated(self) -> bool {
        matches!(self, Self::Hibernated)
    }

    pub(crate) const fn needs_temp_snapshot(self, snapshot: Option<&str>) -> bool {
        matches!(self, Self::Running) && snapshot.is_none()
    }
}

/// Ensure a freshly reflinked child disk or NVRAM file is owner-writable even when cloned from
/// an immutable read-only (`0444`) golden checkpoint file.
fn ensure_owner_writable(path: &Path) -> LabResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let meta = std::fs::metadata(path).map_err(|e| {
            LabError::backend(
                format!("couldn't stat cloned file {}: {e}", path.display()),
                None,
            )
        })?;
        let mode = meta.permissions().mode();
        if mode & 0o200 == 0 {
            let mut perms = meta.permissions();
            perms.set_mode(mode | 0o200);
            std::fs::set_permissions(path, perms).map_err(|e| {
                LabError::backend(
                    format!("couldn't mark cloned file {} writable: {e}", path.display()),
                    None,
                )
            })?;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn random_password() -> String {
    // VNC passwords are limited to 8 characters.
    uuid::Uuid::new_v4().simple().to_string()[..8].to_owned()
}

/// Resolve a qcow2 `backing-filename` relative to the image's own parent directory (matching
/// QEMU's backing-file resolution semantics, never process CWD).
fn resolve_backing_path(img_path: &Path, raw_backing: &str) -> PathBuf {
    let p = Path::new(raw_backing);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        img_path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .map_or_else(|| p.to_path_buf(), |dir| dir.join(p))
    }
}

/// Maximum backing-chain depth walked when verifying independence from `machines_root`.
const MAX_BACKING_CHAIN_DEPTH: usize = 16;

/// Walk the entire backing chain starting from `(first_parent, first_backing_raw)`, verifying
/// every single hop resolves to an existing regular file strictly outside `machines_root`, with
/// no cycles and depth `<= MAX_BACKING_CHAIN_DEPTH`.
fn verify_backing_chain_independent(
    first_parent: &Path,
    first_backing_raw: &str,
    machines_root: &Path,
) -> Result<PathBuf, String> {
    let canon_root = machines_root
        .canonicalize()
        .unwrap_or_else(|_| machines_root.to_path_buf());
    let mut visited = HashSet::new();
    let mut cur_parent = first_parent.to_path_buf();
    let mut cur_raw = first_backing_raw.to_owned();
    let mut first_canon: Option<PathBuf> = None;

    for depth in 0..MAX_BACKING_CHAIN_DEPTH {
        let resolved = resolve_backing_path(&cur_parent, &cur_raw);
        let canon = resolved.canonicalize().map_err(|e| {
            format!(
                "unresolvable backing file '{cur_raw}' (hop {}): {e}",
                depth + 1
            )
        })?;
        if !canon.is_file() {
            return Err(format!(
                "backing file {} (hop {}) is not a regular file",
                canon.display(),
                depth + 1
            ));
        }
        if canon.starts_with(&canon_root) || canon.starts_with(machines_root) {
            return Err(format!(
                "backing file {} (hop {}) lives inside the machines directory",
                canon.display(),
                depth + 1
            ));
        }
        if !visited.insert(canon.clone()) {
            return Err(format!(
                "backing chain cycle detected at {}",
                canon.display()
            ));
        }
        if first_canon.is_none() {
            first_canon = Some(canon.clone());
        }
        match storage::backing_of(&canon) {
            Ok(Some((next_backing, _))) => {
                cur_parent = canon;
                cur_raw = next_backing;
            }
            Ok(None) => return Ok(first_canon.unwrap_or(canon)),
            Err(e) => {
                return Err(format!(
                    "couldn't inspect backing file {} (hop {}): {e}",
                    canon.display(),
                    depth + 1
                ));
            }
        }
    }

    Err(format!(
        "backing chain exceeds maximum supported depth ({MAX_BACKING_CHAIN_DEPTH})"
    ))
}

/// Determine if a disk's full backing chain consists solely of safe, immutable golden base images
/// outside `machines_root`. Returns `None` if there is no backing file, any hop doesn't exist,
/// cycles, exceeds depth limits, or lives inside `machines_root`.
pub(crate) fn safe_golden_backing(
    src_img: &Path,
    info: &DetailedImageInfo,
    machines_root: &Path,
) -> Option<(PathBuf, String)> {
    let raw = info.backing_filename.as_deref()?;
    let canon = verify_backing_chain_independent(src_img, raw, machines_root).ok()?;
    let fmt = info
        .backing_format
        .clone()
        .unwrap_or_else(|| "qcow2".to_owned());
    Some((canon, fmt))
}

/// Belt-and-suspenders post-copy check: walk the full backing chain and refuse any output disk
/// whose backing chain points inside `machines_root` at any hop or cannot be resolved to existing
/// regular files outside it.
pub(crate) fn assert_independent_backing(
    dst: &Path,
    machines_root: &Path,
) -> LabResult<Option<PathBuf>> {
    let Some((backing, _)) = storage::backing_of(dst)? else {
        return Ok(None);
    };
    let canon = verify_backing_chain_independent(dst, &backing, machines_root).map_err(|reason| {
        LabError::backend(
            format!("refused unsafe clone: {} ({reason})", dst.display()),
            Some("Cloned disks must only reference immutable base images outside the machines directory."),
        )
    })?;
    Ok(Some(canon))
}

/// Copy or extract a single disk image `src` -> `dst` cleanly and safely without ever linking to
/// a mutable disk under `machines_root`.
///
/// Returns the immutable golden base path that `dst` is linked to, if any.
pub(crate) fn clone_disk_file(
    src: &Path,
    dst: &Path,
    machines_root: &Path,
    snapshot: Option<&str>,
    running: bool,
    progress: &dyn Fn(f32),
) -> LabResult<Option<PathBuf>> {
    let info = disk::detailed_info(src)?;
    let safe_backing = safe_golden_backing(src, &info, machines_root);
    let has_unsafe_backing = info.backing_filename.is_some() && safe_backing.is_none();

    if let Some(snap) = snapshot {
        if info.format != "qcow2" {
            return Err(LabError::unsupported_with_hint(
                format!("Forking snapshot '{snap}' from a {} disk", info.format),
                "Snapshot forking requires qcow2 disks with internal snapshots.",
            ));
        }
        if !info.snapshots.iter().any(|s| s == snap) {
            return Err(LabError::not_found(format!(
                "internal snapshot '{snap}' in {}",
                src.display()
            )));
        }
        storage::convert(
            src,
            dst,
            &ConvertOpts {
                compress: false,
                backing: safe_backing
                    .as_ref()
                    .map(|(p, f)| (p.as_path(), f.as_str())),
                force_share: true,
                src_format: Some("qcow2"),
                snapshot: Some(snap),
            },
            progress,
        )?;
    } else if !running && info.format == "qcow2" && info.snapshots.is_empty() && !has_unsafe_backing
    {
        // Fast path: stopped or hibernated VM with no internal snapshots and either no backing
        // file or an immutable golden base outside `machines_root`. Reflink is O(1) CoW on
        // XFS/Btrfs/bcachefs and falls back to an independent sparse copy on ext4.
        storage::reflink_or_copy(src, dst)?;
        ensure_owner_writable(dst)?;
        progress(1.0);
    } else {
        // Strip internal snapshots (or flatten external/raw backing chains inside `machines_root`),
        // copying only dirty delta clusters when backed by an immutable golden base.
        storage::convert(
            src,
            dst,
            &ConvertOpts {
                compress: false,
                backing: safe_backing
                    .as_ref()
                    .map(|(p, f)| (p.as_path(), f.as_str())),
                force_share: running,
                src_format: Some(info.format.as_str()),
                snapshot: None,
            },
            progress,
        )?;
    }

    assert_independent_backing(dst, machines_root)
}

/// Copy or extract a UEFI NVRAM file `src` -> `dst` as qcow2 (always independent of `src`).
pub(crate) fn clone_nvram_file(
    src: &Path,
    dst: &Path,
    machines_root: &Path,
    snapshot: Option<&str>,
    running: bool,
) -> LabResult<()> {
    let info = disk::detailed_info(src)?;
    let has_backing = info.backing_filename.is_some();
    if let Some(snap) = snapshot
        && info.format == "qcow2"
        && info.snapshots.iter().any(|s| s == snap)
    {
        storage::convert(
            src,
            dst,
            &ConvertOpts {
                compress: false,
                backing: None,
                force_share: true,
                src_format: Some("qcow2"),
                snapshot: Some(snap),
            },
            &|_| {},
        )?;
    } else if !running && info.format == "qcow2" && info.snapshots.is_empty() && !has_backing {
        storage::reflink_or_copy(src, dst)?;
        ensure_owner_writable(dst)?;
    } else {
        storage::convert(
            src,
            dst,
            &ConvertOpts {
                compress: false,
                backing: None,
                force_share: running || snapshot.is_some(),
                src_format: Some(info.format.as_str()),
                snapshot: None,
            },
            &|_| {},
        )?;
    }
    let _ = assert_independent_backing(dst, machines_root)?;
    Ok(())
}

/// RAII cleanup guard that unconditionally deletes a temporary internal snapshot when dropped.
struct TempSnapshotGuard<'a> {
    dom: &'a Domain,
    domain_name: &'a str,
    snap_name: String,
    active: bool,
}

impl<'a> TempSnapshotGuard<'a> {
    fn create(dom: &'a Domain, domain_name: &'a str) -> LabResult<Self> {
        let snap_name = format!(
            "_tl-fork-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        );
        let snap_xml = xml::render_internal_snapshot(&snap_name, "Temporary snapshot for CoW fork");
        dom.create_snapshot_xml(&snap_xml, 0).map_err(|e| {
            from_virt(
                &e,
                &format!("create temporary fork snapshot on '{domain_name}'"),
            )
        })?;
        Ok(Self {
            dom,
            domain_name,
            snap_name,
            active: true,
        })
    }

    fn name(&self) -> &str {
        &self.snap_name
    }

    fn cleanup(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        match Domain::lookup_snapshot_by_name(self.dom, &self.snap_name, 0) {
            Ok(s) => {
                if let Err(e) = s.delete(0) {
                    tracing::warn!(
                        domain = %self.domain_name,
                        snapshot = %self.snap_name,
                        error = %e,
                        "failed to delete temporary fork snapshot"
                    );
                }
            }
            Err(e) if e.code() == Enum::Known(ErrorNumber::NoDomainSnapshot) => {}
            Err(e) => {
                tracing::warn!(
                    domain = %self.domain_name,
                    snapshot = %self.snap_name,
                    error = %e,
                    "failed to look up temporary fork snapshot for cleanup"
                );
            }
        }
    }
}

impl Drop for TempSnapshotGuard<'_> {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Clone/fork an existing libvirt domain (or one of its internal snapshots) into a completely
/// independent new domain `spec.target_backend_name`.
pub(crate) fn clone_blocking(
    inner: &Inner,
    conn: &Connect,
    spec: &CloneSpec,
    progress: &(dyn Fn(f32) + Send + Sync),
) -> LabResult<String> {
    let cfg = &inner.cfg;
    let src_name = &spec.source_backend_ref;
    let dst_name = &spec.target_backend_name;

    guard::validate_new_name(dst_name, &cfg.name_prefix)?;
    if let Some(snap) = &spec.snapshot {
        guard::validate_snapshot_name(snap)?;
    }
    if conn.lookup_domain_by_name(dst_name).is_ok() {
        return Err(LabError::conflict(
            format!("a machine called '{dst_name}' already exists"),
            Some("Pick another name."),
        ));
    }

    let dom = lookup_for(inner, conn, src_name, Access::Use)?;
    let source_state =
        CloneSourceState::from_flags(is_active(&dom, src_name)?, has_managed_save(&dom));
    let running = source_state.is_running();
    let hibernated = source_state.is_hibernated();

    if let Some(net) = spec
        .network
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        match conn.lookup_network_by_name(net) {
            Ok(n) if n.is_active().unwrap_or(false) => {}
            Ok(_) => {
                return Err(LabError::invalid(
                    format!("the libvirt network '{net}' is not running"),
                    Some(&format!(
                        "Start it on the host: `virsh -c qemu:///system net-start {net}`."
                    )),
                ));
            }
            Err(_) => {
                return Err(LabError::invalid(
                    format!("there is no libvirt network called '{net}'"),
                    Some("Pick an existing network (`virsh -c qemu:///system net-list --all`)."),
                ));
            }
        }
    }

    let src_xml = dom
        .xml_desc(sys::VIR_DOMAIN_XML_INACTIVE | sys::VIR_DOMAIN_XML_SECURE)
        .map_err(|e| from_virt(&e, &format!("read XML of '{src_name}'")))?;
    let src_facts = inspect::parse_domain(&src_xml)?;

    // Validate snapshot / running-clone prerequisites before creating any target files.
    if let Some(snap_name) = &spec.snapshot {
        let snap_obj = Domain::lookup_snapshot_by_name(&dom, snap_name, 0).map_err(|e| {
            if e.code() == Enum::Known(ErrorNumber::NoDomainSnapshot) {
                LabError::not_found(format!("snapshot '{snap_name}' of '{src_name}'"))
            } else {
                from_virt(&e, &format!("find snapshot '{snap_name}' of '{src_name}'"))
            }
        })?;
        let snap_xml = snap_obj
            .xml_desc(0)
            .map_err(|e| from_virt(&e, &format!("read snapshot '{snap_name}' of '{src_name}'")))?;
        let sf = inspect::parse_snapshot(&snap_xml)?;
        if !sf.files.is_empty() || !src_facts.supports_internal_snapshots() {
            return Err(LabError::unsupported_with_hint(
                format!("Forking external snapshot '{snap_name}'"),
                "Snapshot forking requires internal qcow2 snapshots (Testlab-created machines). \
                 Stop the machine and clone its current state instead.",
            ));
        }
    } else if running && !src_facts.supports_internal_snapshots() {
        return Err(LabError::unsupported_with_hint(
            format!("Cloning running machine '{src_name}' without internal snapshot support"),
            "Stop the machine first, then clone its current state.",
        ));
    }

    let writable_disks: Vec<PathBuf> = src_facts
        .disks
        .iter()
        .filter(|d| d.device == "disk" && !d.readonly)
        .filter_map(|d| d.source.clone())
        .collect();
    if writable_disks.is_empty() {
        return Err(LabError::unsupported_with_hint(
            format!("Cloning '{src_name}' without writable disks"),
            "The source machine has no disk image to copy.",
        ));
    }

    let src_dir = inner.machine_dir(src_name);
    let dst_dir = inner.machine_dir(dst_name);
    let machines_root = cfg
        .machines_dir
        .canonicalize()
        .unwrap_or_else(|_| cfg.machines_dir.clone());

    let mut disk_renames: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(writable_disks.len());
    let mut used_names: Vec<String> = Vec::new();
    for (idx, src_disk) in writable_disks.iter().enumerate() {
        let base_file = src_disk
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .filter(|f| !f.is_empty() && !f.contains('/') && !f.starts_with('.'))
            .unwrap_or_else(|| format!("disk{idx}.qcow2"));
        let file_name = if used_names.contains(&base_file) {
            format!("disk{idx}.qcow2")
        } else {
            base_file
        };
        used_names.push(file_name.clone());
        disk_renames.push((src_disk.clone(), dst_dir.join(file_name)));
    }

    let nvram_pair: Option<(PathBuf, PathBuf)> = src_facts.nvram.as_ref().map(|src_nv| {
        let nv_name = if used_names.iter().any(|n| n == crate::plan::NVRAM_FILE) {
            "NVRAM.qcow2"
        } else {
            crate::plan::NVRAM_FILE
        };
        (src_nv.clone(), dst_dir.join(nv_name))
    });

    std::fs::create_dir_all(&cfg.machines_dir).map_err(|e| {
        LabError::backend(
            format!("can't create {}: {e}", cfg.machines_dir.display()),
            Some("Make the machines directory writable by labd."),
        )
    })?;
    if let Err(e) = std::fs::create_dir(&dst_dir) {
        return Err(if e.kind() == std::io::ErrorKind::AlreadyExists {
            LabError::conflict(
                format!(
                    "leftover files from an earlier machine exist in {}",
                    dst_dir.display()
                ),
                Some("Ask an admin to remove that folder, or pick another name."),
            )
        } else {
            LabError::backend(format!("can't create {}: {e}", dst_dir.display()), None)
        });
    }

    let mut created_files: Vec<PathBuf> = Vec::new();
    let result = (|| -> LabResult<()> {
        let mut temp_guard = if source_state.needs_temp_snapshot(spec.snapshot.as_deref()) {
            progress(0.05);
            Some(TempSnapshotGuard::create(&dom, src_name)?)
        } else {
            None
        };
        let effective_snap = spec
            .snapshot
            .as_deref()
            .or_else(|| temp_guard.as_ref().map(TempSnapshotGuard::name));

        let sizes: Vec<u64> = disk_renames
            .iter()
            .map(|(s, _)| storage::allocated_bytes(s).max(1))
            .collect();
        let total: u64 = sizes.iter().sum();
        let mut done = 0u64;
        let mut first_base: Option<PathBuf> = None;

        for ((src_disk, dst_disk), size) in disk_renames.iter().zip(&sizes) {
            let before = done;
            created_files.push(dst_disk.clone());
            let base = clone_disk_file(
                src_disk,
                dst_disk,
                &machines_root,
                effective_snap,
                running,
                &|p| {
                    let frac = (before as f64 + f64::from(p) * *size as f64) / total as f64;
                    progress((0.1 + frac * 0.8) as f32);
                },
            )?;
            if first_base.is_none() {
                first_base = base;
            }
            done += size;
        }

        if let Some((src_nv, dst_nv)) = &nvram_pair {
            created_files.push(dst_nv.clone());
            clone_nvram_file(src_nv, dst_nv, &machines_root, effective_snap, running)?;
        }

        // Delete the temporary snapshot promptly before defining the child domain.
        if let Some(ref mut g) = temp_guard {
            g.cleanup();
        }
        drop(temp_guard);

        // Optional grow-only virtual disk resize on the first disk.
        if let Some(ref res) = spec.resources
            && res.disk_gib > 0
            && let Some((_, first_dst)) = disk_renames.first()
        {
            let info = disk::info(first_dst)?;
            let want_bytes = res.disk_gib.saturating_mul(1 << 30);
            if want_bytes > info.virtual_size {
                disk::resize(first_dst, res.disk_gib)?;
            }
        }

        let variant = src_facts
            .testlab
            .as_ref()
            .and_then(|t| t.variant.as_deref())
            .unwrap_or("custom");
        let base_str = first_base
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned());
        let child_xml = clone_xml::rewrite_for_clone(
            &src_xml,
            &CloneXmlParams {
                target_name: dst_name,
                uuid: uuid::Uuid::new_v4(),
                created: &now_rfc3339(),
                instance: &cfg.instance_id,
                console_password: &random_password(),
                os_hint: src_facts.os_hint(),
                variant_hint: variant,
                base_image: base_str.as_deref(),
                src_dir: &src_dir,
                disk_renames: &disk_renames,
                nvram_dest: nvram_pair.as_ref().map(|(_, d)| d.as_path()),
                resources: spec.resources.as_ref(),
                network: spec
                    .network
                    .as_deref()
                    .map(str::trim)
                    .filter(|n| !n.is_empty()),
            },
            Path::exists,
        )?;

        if tracing::enabled!(tracing::Level::DEBUG) {
            let redacted = crate::xml::redact_graphics_passwords(&child_xml);
            tracing::debug!(%src_name, %dst_name, "defining cloned domain:\n{redacted}");
        }
        conn.define_domain_xml_flags(&child_xml, sys::VIR_DOMAIN_DEFINE_VALIDATE)
            .map_err(|e| from_virt(&e, &format!("define cloned machine '{dst_name}'")))?;
        progress(1.0);
        Ok(())
    })();

    if let Err(e) = result {
        for f in &created_files {
            let _ = std::fs::remove_file(f);
        }
        let _ = std::fs::remove_dir(&dst_dir);
        return Err(e);
    }

    tracing::info!(
        source = %src_name,
        target = %dst_name,
        snapshot = ?spec.snapshot,
        running,
        hibernated,
        "cloned machine"
    );
    Ok(dst_name.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn run_qemu_img(args: &[&str]) {
        let out = Command::new("qemu-img")
            .args(args)
            .output()
            .expect("qemu-img must be installed for tests");
        assert!(
            out.status.success(),
            "qemu-img {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn stopped_clone_without_snapshots_uses_cow_and_keeps_golden_base() {
        let tmp = tempfile::tempdir().unwrap();
        let images_dir = tmp.path().join("images");
        let machines_dir = tmp.path().join("machines");
        let parent_dir = machines_dir.join("tl-parent");
        let child_dir = machines_dir.join("tl-child");
        for d in [&images_dir, &parent_dir, &child_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let golden = images_dir.join("golden.qcow2");
        let parent_disk = parent_dir.join("disk0.qcow2");
        let child_disk = child_dir.join("disk0.qcow2");

        run_qemu_img(&["create", "-f", "qcow2", golden.to_str().unwrap(), "2M"]);
        run_qemu_img(&[
            "create",
            "-f",
            "qcow2",
            "-F",
            "qcow2",
            "-b",
            golden.to_str().unwrap(),
            parent_disk.to_str().unwrap(),
        ]);

        let base = clone_disk_file(
            &parent_disk,
            &child_disk,
            &machines_dir.canonicalize().unwrap(),
            None,
            false,
            &|_| {},
        )
        .unwrap();

        assert_eq!(base, Some(golden.canonicalize().unwrap()));
        // Deleting the parent disk must leave the child completely valid.
        std::fs::remove_file(&parent_disk).unwrap();
        storage::check(&child_disk).unwrap();
        let child_info = disk::detailed_info(&child_disk).unwrap();
        assert_eq!(
            child_info.backing_filename.as_deref(),
            Some(golden.to_str().unwrap())
        );
    }

    #[test]
    fn stopped_clone_with_snapshots_strips_snapshots_and_keeps_golden_base() {
        let tmp = tempfile::tempdir().unwrap();
        let images_dir = tmp.path().join("images");
        let machines_dir = tmp.path().join("machines");
        let parent_dir = machines_dir.join("tl-parent");
        let child_dir = machines_dir.join("tl-child");
        for d in [&images_dir, &parent_dir, &child_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let golden = images_dir.join("golden.qcow2");
        let parent_disk = parent_dir.join("disk0.qcow2");
        let child_disk = child_dir.join("disk0.qcow2");

        run_qemu_img(&["create", "-f", "qcow2", golden.to_str().unwrap(), "2M"]);
        run_qemu_img(&[
            "create",
            "-f",
            "qcow2",
            "-F",
            "qcow2",
            "-b",
            golden.to_str().unwrap(),
            parent_disk.to_str().unwrap(),
        ]);
        run_qemu_img(&["snapshot", "-c", "clean", parent_disk.to_str().unwrap()]);

        let base = clone_disk_file(
            &parent_disk,
            &child_disk,
            &machines_dir.canonicalize().unwrap(),
            None,
            false,
            &|_| {},
        )
        .unwrap();

        assert_eq!(base, Some(golden.canonicalize().unwrap()));
        std::fs::remove_file(&parent_disk).unwrap();
        storage::check(&child_disk).unwrap();
        let child_info = disk::detailed_info(&child_disk).unwrap();
        assert!(child_info.snapshots.is_empty(), "{child_info:?}");
        assert_eq!(
            child_info.backing_filename.as_deref().map(Path::new),
            Some(golden.canonicalize().unwrap().as_path())
        );
    }

    #[test]
    fn snapshot_fork_extracts_delta_against_golden_base() {
        let tmp = tempfile::tempdir().unwrap();
        let images_dir = tmp.path().join("images");
        let machines_dir = tmp.path().join("machines");
        let parent_dir = machines_dir.join("tl-parent");
        let child_dir = machines_dir.join("tl-child");
        for d in [&images_dir, &parent_dir, &child_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let golden = images_dir.join("golden.qcow2");
        let parent_disk = parent_dir.join("disk0.qcow2");
        let child_disk = child_dir.join("disk0.qcow2");

        run_qemu_img(&["create", "-f", "qcow2", golden.to_str().unwrap(), "2M"]);
        run_qemu_img(&[
            "create",
            "-f",
            "qcow2",
            "-F",
            "qcow2",
            "-b",
            golden.to_str().unwrap(),
            parent_disk.to_str().unwrap(),
            "4M",
        ]);
        run_qemu_img(&[
            "snapshot",
            "-c",
            "before-upgrade",
            parent_disk.to_str().unwrap(),
        ]);

        let base = clone_disk_file(
            &parent_disk,
            &child_disk,
            &machines_dir.canonicalize().unwrap(),
            Some("before-upgrade"),
            true,
            &|_| {},
        )
        .unwrap();

        assert_eq!(base, Some(golden.canonicalize().unwrap()));
        std::fs::remove_file(&parent_disk).unwrap();
        storage::check(&child_disk).unwrap();
        let child_info = disk::detailed_info(&child_disk).unwrap();
        assert!(child_info.snapshots.is_empty());
        assert_eq!(child_info.virtual_size, 4 * 1024 * 1024);
    }

    #[test]
    fn unsafe_backing_inside_machines_dir_is_flattened_never_linked() {
        let tmp = tempfile::tempdir().unwrap();
        let machines_dir = tmp.path().join("machines");
        let parent_dir = machines_dir.join("tl-parent");
        let child_dir = machines_dir.join("tl-child");
        for d in [&parent_dir, &child_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let base_in_machines = parent_dir.join("base.qcow2");
        let parent_overlay = parent_dir.join("disk0.qcow2");
        let child_disk = child_dir.join("disk0.qcow2");

        run_qemu_img(&[
            "create",
            "-f",
            "qcow2",
            base_in_machines.to_str().unwrap(),
            "2M",
        ]);
        run_qemu_img(&[
            "create",
            "-f",
            "qcow2",
            "-F",
            "qcow2",
            "-b",
            base_in_machines.to_str().unwrap(),
            parent_overlay.to_str().unwrap(),
        ]);

        let base = clone_disk_file(
            &parent_overlay,
            &child_disk,
            &machines_dir.canonicalize().unwrap(),
            None,
            false,
            &|_| {},
        )
        .unwrap();

        // Must be flattened (no backing file), never linked into machines_dir!
        assert_eq!(base, None);
        std::fs::remove_file(&parent_overlay).unwrap();
        std::fs::remove_file(&base_in_machines).unwrap();
        storage::check(&child_disk).unwrap();
        let child_info = disk::detailed_info(&child_disk).unwrap();
        assert_eq!(child_info.backing_filename, None);
    }

    #[test]
    fn relative_backing_inside_machines_dir_is_rejected_and_flattened() {
        let tmp = tempfile::tempdir().unwrap();
        let machines_dir = tmp.path().join("machines");
        let other_dir = machines_dir.join("tl-other");
        let parent_dir = machines_dir.join("tl-parent");
        let child_dir = machines_dir.join("tl-child");
        for d in [&other_dir, &parent_dir, &child_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let other_disk = other_dir.join("disk0.qcow2");
        let parent_disk = parent_dir.join("disk0.qcow2");
        let child_disk = child_dir.join("disk0.qcow2");

        run_qemu_img(&["create", "-f", "qcow2", other_disk.to_str().unwrap(), "2M"]);
        // Relative backing path pointing across sibling machine folders inside `machines_dir`.
        run_qemu_img(&[
            "create",
            "-f",
            "qcow2",
            "-F",
            "qcow2",
            "-b",
            "../tl-other/disk0.qcow2",
            parent_disk.to_str().unwrap(),
        ]);

        let machines_root = machines_dir.canonicalize().unwrap();
        let parent_info = disk::detailed_info(&parent_disk).unwrap();
        assert_eq!(
            safe_golden_backing(&parent_disk, &parent_info, &machines_root),
            None
        );

        // Post-copy guard directly refuses a disk with a relative backing inside machines_dir.
        assert!(assert_independent_backing(&parent_disk, &machines_root).is_err());

        // Cloning flattens it cleanly into an independent disk with no backing file.
        let base = clone_disk_file(
            &parent_disk,
            &child_disk,
            &machines_root,
            None,
            false,
            &|_| {},
        )
        .unwrap();
        assert_eq!(base, None);
        std::fs::remove_file(&parent_disk).unwrap();
        std::fs::remove_file(&other_disk).unwrap();
        storage::check(&child_disk).unwrap();
        assert_eq!(
            disk::detailed_info(&child_disk).unwrap().backing_filename,
            None
        );

        // Post-copy guard also refuses an unresolvable/dangling relative backing file.
        let broken_disk = child_dir.join("broken.qcow2");
        run_qemu_img(&[
            "create",
            "-f",
            "qcow2",
            "-F",
            "qcow2",
            "-b",
            "../tl-missing/disk0.qcow2",
            "-u",
            broken_disk.to_str().unwrap(),
            "2M",
        ]);
        assert!(assert_independent_backing(&broken_disk, &machines_root).is_err());
    }

    #[test]
    fn clone_source_state_allows_stopped_and_hibernated_checkpoints_without_temp_snapshot() {
        let stopped = CloneSourceState::from_flags(false, false);
        assert_eq!(stopped, CloneSourceState::Stopped);
        assert!(!stopped.is_running());
        assert!(!stopped.is_hibernated());
        assert!(!stopped.needs_temp_snapshot(None));
        assert!(!stopped.needs_temp_snapshot(Some("auth-ready")));

        let hibernated = CloneSourceState::from_flags(false, true);
        assert_eq!(hibernated, CloneSourceState::Hibernated);
        assert!(!hibernated.is_running());
        assert!(hibernated.is_hibernated());
        assert!(!hibernated.needs_temp_snapshot(None));
        assert!(!hibernated.needs_temp_snapshot(Some("auth-ready")));

        let running = CloneSourceState::from_flags(true, false);
        assert_eq!(running, CloneSourceState::Running);
        assert!(running.is_running());
        assert!(!running.is_hibernated());
        assert!(running.needs_temp_snapshot(None));
        assert!(!running.needs_temp_snapshot(Some("auth-ready")));
    }

    #[test]
    fn immutable_readonly_checkpoint_disk_reflinks_to_writable_independent_child() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let images_dir = tmp.path().join("images");
        let machines_dir = tmp.path().join("machines");
        let checkpoint_dir = machines_dir.join("tl-checkpoint");
        let child_dir = machines_dir.join("tl-child");
        for d in [&images_dir, &checkpoint_dir, &child_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let golden = images_dir.join("golden.qcow2");
        let checkpoint_disk = checkpoint_dir.join("disk0.qcow2");
        let child_disk = child_dir.join("disk0.qcow2");

        run_qemu_img(&["create", "-f", "qcow2", golden.to_str().unwrap(), "2M"]);
        run_qemu_img(&[
            "create",
            "-f",
            "qcow2",
            "-F",
            "qcow2",
            "-b",
            golden.to_str().unwrap(),
            checkpoint_disk.to_str().unwrap(),
        ]);

        // Mark the golden checkpoint disk read-only (immutable checkpoint).
        #[cfg(unix)]
        std::fs::set_permissions(&checkpoint_disk, std::fs::Permissions::from_mode(0o444)).unwrap();

        let base = clone_disk_file(
            &checkpoint_disk,
            &child_disk,
            &machines_dir.canonicalize().unwrap(),
            None,
            false,
            &|_| {},
        )
        .unwrap();

        assert_eq!(base, Some(golden.canonicalize().unwrap()));
        // Child disk must be owner-writable while source checkpoint stays untouched and read-only.
        #[cfg(unix)]
        {
            let child_mode = std::fs::metadata(&child_disk).unwrap().permissions().mode();
            assert_ne!(child_mode & 0o200, 0, "cloned disk must be writable");
            let src_mode = std::fs::metadata(&checkpoint_disk)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(src_mode & 0o200, 0, "source checkpoint must stay read-only");
            // Restore permissions so tempdir cleanup succeeds everywhere.
            std::fs::set_permissions(&checkpoint_disk, std::fs::Permissions::from_mode(0o644))
                .unwrap();
        }
        storage::check(&child_disk).unwrap();
        assert_independent_backing(&child_disk, &machines_dir.canonicalize().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlink_outside_machines_dir_pointing_into_machines_dir_is_flattened() {
        let tmp = tempfile::tempdir().unwrap();
        let outside_dir = tmp.path().join("outside");
        let machines_dir = tmp.path().join("machines");
        let parent_dir = machines_dir.join("tl-parent");
        let child_dir = machines_dir.join("tl-child");
        for d in [&outside_dir, &parent_dir, &child_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let mutable_disk = parent_dir.join("mutable.qcow2");
        let symlink_escape = outside_dir.join("sneaky.qcow2");
        let parent_overlay = parent_dir.join("disk0.qcow2");
        let child_disk = child_dir.join("disk0.qcow2");

        run_qemu_img(&[
            "create",
            "-f",
            "qcow2",
            mutable_disk.to_str().unwrap(),
            "2M",
        ]);
        std::os::unix::fs::symlink(&mutable_disk, &symlink_escape).unwrap();
        run_qemu_img(&[
            "create",
            "-f",
            "qcow2",
            "-F",
            "qcow2",
            "-b",
            symlink_escape.to_str().unwrap(),
            parent_overlay.to_str().unwrap(),
        ]);

        let machines_root = machines_dir.canonicalize().unwrap();
        assert!(assert_independent_backing(&parent_overlay, &machines_root).is_err());

        // Cloning MUST flatten rather than link through the symlink into machines_root.
        let base = clone_disk_file(
            &parent_overlay,
            &child_disk,
            &machines_root,
            None,
            false,
            &|_| {},
        )
        .unwrap();
        assert_eq!(base, None);
        assert_independent_backing(&child_disk, &machines_root).unwrap();
        assert_eq!(
            disk::detailed_info(&child_disk).unwrap().backing_filename,
            None
        );
    }

    #[test]
    fn multi_hop_backing_chain_into_machines_dir_is_rejected_and_flattened() {
        let tmp = tempfile::tempdir().unwrap();
        let outside_dir = tmp.path().join("outside");
        let machines_dir = tmp.path().join("machines");
        let other_dir = machines_dir.join("tl-other");
        let parent_dir = machines_dir.join("tl-parent");
        let child_dir = machines_dir.join("tl-child");
        for d in [&outside_dir, &other_dir, &parent_dir, &child_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let other_disk = other_dir.join("disk0.qcow2");
        let mid_outside = outside_dir.join("mid.qcow2");
        let parent_overlay = parent_dir.join("disk0.qcow2");
        let child_disk = child_dir.join("disk0.qcow2");

        // 2-hop chain: tl-parent/disk0.qcow2 -> outside/mid.qcow2 -> machines/tl-other/disk0.qcow2
        run_qemu_img(&["create", "-f", "qcow2", other_disk.to_str().unwrap(), "2M"]);
        run_qemu_img(&[
            "create",
            "-f",
            "qcow2",
            "-F",
            "qcow2",
            "-b",
            other_disk.to_str().unwrap(),
            mid_outside.to_str().unwrap(),
        ]);
        run_qemu_img(&[
            "create",
            "-f",
            "qcow2",
            "-F",
            "qcow2",
            "-b",
            mid_outside.to_str().unwrap(),
            parent_overlay.to_str().unwrap(),
        ]);

        let machines_root = machines_dir.canonicalize().unwrap();
        // Multi-hop check MUST reject parent_overlay even though hop 1 is outside machines_root.
        assert!(assert_independent_backing(&parent_overlay, &machines_root).is_err());

        let base = clone_disk_file(
            &parent_overlay,
            &child_disk,
            &machines_root,
            None,
            false,
            &|_| {},
        )
        .unwrap();
        assert_eq!(base, None, "multi-hop unsafe chain must be flattened");
        assert_independent_backing(&child_disk, &machines_root).unwrap();
        assert_eq!(
            disk::detailed_info(&child_disk).unwrap().backing_filename,
            None
        );
    }
}
