//! Domain snapshot lifecycle: listing, creating, reverting, and deleting snapshots.
//!
//! Testlab-created machines have qcow2 disks and qcow2 NVRAM, so they use atomic internal
//! snapshots (`virDomainSnapshotCreateXML` with no flags). Pre-existing domains with raw
//! NVRAM or non-qcow2 disks fall back to external snapshots under
//! `<machines_dir>/<domain>/snapshots/`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use lab_core::{LabError, LabResult, Snapshot};
use virt::connect::Connect;
use virt::domain::Domain;
use virt::domain_snapshot::DomainSnapshot;
use virt::enumutil::Enum;
use virt::error::ErrorNumber;
use virt::sys;

use crate::agent;
use crate::connection::{
    Inner, class_of, has_managed_save, hibernated_conflict, is_active, lookup_for,
    lookup_for_with_facts, stamp,
};
use crate::disk;
use crate::error::from_virt;
use crate::guard::{self, Access, DomainClass};
use crate::inspect;
use crate::qga::DomainAgent;
use crate::xml;

/// Short timeout for best-effort QGA filesystem freeze/thaw calls so an unresponsive
/// or absent guest agent never stalls snapshot creation.
const FSFREEZE_TIMEOUT_SECS: i32 = 10;

/// Best-effort RAII guard around QGA `guest-fsfreeze-freeze` / `guest-fsfreeze-thaw`.
///
/// Always thaws on drop if freezing succeeded. Use directly ONLY across disk-only
/// temporary snapshots (never across a live `savevm`, which would save the frozen state
/// inside guest RAM!). For live snapshots, call [`flush_guest_filesystems`] beforehand.
pub(crate) struct FsFreezeGuard<'a> {
    dom: &'a Domain,
    domain_name: &'a str,
    frozen: bool,
}

impl<'a> FsFreezeGuard<'a> {
    pub(crate) fn try_freeze(dom: &'a Domain, domain_name: &'a str) -> Self {
        let t = DomainAgent {
            dom,
            timeout_secs: FSFREEZE_TIMEOUT_SECS,
        };
        match agent::fsfreeze_freeze(&t) {
            Ok(filesystems) => {
                tracing::debug!(
                    domain = %domain_name,
                    filesystems,
                    "froze guest filesystems via QGA"
                );
                Self {
                    dom,
                    domain_name,
                    frozen: true,
                }
            }
            Err(e) => {
                tracing::debug!(
                    domain = %domain_name,
                    error = %e,
                    "guest fsfreeze unavailable; continuing without quiescing"
                );
                Self {
                    dom,
                    domain_name,
                    frozen: false,
                }
            }
        }
    }
}

impl Drop for FsFreezeGuard<'_> {
    fn drop(&mut self) {
        if !self.frozen {
            return;
        }
        let t = DomainAgent {
            dom: self.dom,
            timeout_secs: FSFREEZE_TIMEOUT_SECS,
        };
        match agent::fsfreeze_thaw(&t) {
            Ok(filesystems) => {
                tracing::debug!(
                    domain = %self.domain_name,
                    filesystems,
                    "thawed guest filesystems via QGA"
                );
            }
            Err(e) => {
                tracing::warn!(
                    domain = %self.domain_name,
                    error = %e,
                    "failed to thaw guest filesystems after snapshot"
                );
            }
        }
    }
}

/// Best-effort flush barrier before a live snapshot (`savevm`): freezes and immediately
/// thaws guest filesystems so dirty guest page cache is flushed to disk without capturing
/// a frozen filesystem inside the saved RAM image.
pub(crate) fn flush_guest_filesystems(dom: &Domain, domain_name: &str) {
    let _guard = FsFreezeGuard::try_freeze(dom, domain_name);
}

/// Best-effort sum of `vm-state-size` per internal snapshot name across the domain's
/// writable qcow2 disks (from `qemu-img info -U --output=json`).
fn internal_snapshot_sizes(dom: &Domain, name: &str) -> HashMap<String, u64> {
    let mut totals: HashMap<String, u64> = HashMap::new();
    let Ok(xml) = dom.xml_desc(sys::VIR_DOMAIN_XML_INACTIVE) else {
        return totals;
    };
    let Ok(facts) = inspect::parse_domain(&xml) else {
        return totals;
    };
    for d in &facts.disks {
        if d.device != "disk" || d.readonly || d.format.as_deref() != Some("qcow2") {
            continue;
        }
        let Some(path) = &d.source else {
            continue;
        };
        match disk::detailed_info(path) {
            Ok(info) => {
                for (snap_name, vm_size) in info.snapshot_sizes {
                    *totals.entry(snap_name).or_insert(0) += vm_size;
                }
            }
            Err(e) => {
                tracing::debug!(
                    domain = %name,
                    disk = %path.display(),
                    error = %e,
                    "failed to inspect qcow2 snapshot sizes"
                );
            }
        }
    }
    totals
}

fn resolve_snapshot_size_bytes(
    files: &[PathBuf],
    name: &str,
    internal_sizes: &HashMap<String, u64>,
) -> Option<u64> {
    if files.is_empty() {
        internal_sizes.get(name).copied().filter(|&n| n > 0)
    } else {
        Some(
            files
                .iter()
                .filter_map(|p| std::fs::metadata(p).ok())
                .map(|m| m.len())
                .sum(),
        )
    }
}

/// List all snapshots of `name`, ordered by creation time.
pub(crate) fn list_blocking(inner: &Inner, conn: &Connect, name: &str) -> LabResult<Vec<Snapshot>> {
    let dom = lookup_for(inner, conn, name, Access::Read)?;
    let snaps = dom
        .list_all_snapshots(0)
        .map_err(|e| from_virt(&e, &format!("list snapshots of '{name}'")))?;
    let mut parsed = Vec::with_capacity(snaps.len());
    for s in snaps {
        let xml = s
            .xml_desc(0)
            .map_err(|e| from_virt(&e, &format!("read a snapshot of '{name}'")))?;
        let f = inspect::parse_snapshot(&xml)?;
        let is_current = s.is_current(0).unwrap_or(false);
        parsed.push((f, is_current));
    }
    let internal_sizes = if parsed.iter().any(|(f, _)| f.files.is_empty()) {
        internal_snapshot_sizes(&dom, name)
    } else {
        HashMap::new()
    };
    let mut out = Vec::with_capacity(parsed.len());
    for (f, is_current) in parsed {
        // External snapshots have their own files; for internal qcow2 snapshots,
        // `qemu-img info` reports `vm-state-size` (non-zero for live snapshots).
        let size_bytes = resolve_snapshot_size_bytes(&f.files, &f.name, &internal_sizes);
        out.push(Snapshot {
            created_by: None,
            size_bytes,
            is_current,
            name: f.name,
            description: f.description,
            created_at: time::OffsetDateTime::from_unix_timestamp(f.creation_time)
                .unwrap_or(time::OffsetDateTime::UNIX_EPOCH),
            packs_snapshot: Vec::new(),
            clean_packs: Vec::new(),
        });
    }
    out.sort_by_key(|s| s.created_at);
    Ok(out)
}

/// Create a named snapshot of `name` (internal when supported, otherwise external).
pub(crate) fn create_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
    snap: &str,
    description: &str,
) -> LabResult<()> {
    guard::validate_snapshot_name(snap)?;
    let (dom, _, f) = lookup_for_with_facts(inner, conn, name, Access::Use, 0)?;
    if Domain::lookup_snapshot_by_name(&dom, snap, 0).is_ok() {
        return Err(LabError::invalid(
            format!("'{name}' already has a snapshot called '{snap}'"),
            Some("Pick another name, or delete the old snapshot first."),
        ));
    }
    let active = is_active(&dom, name)?;
    if !active && has_managed_save(&dom) {
        return Err(hibernated_conflict(
            name,
            "Resume it or use Force stop to discard its saved state before taking a snapshot.",
        ));
    }
    let what = format!("snapshot '{name}'");
    if f.supports_internal_snapshots() {
        if active {
            flush_guest_filesystems(&dom, name);
        }
        let xml = xml::render_internal_snapshot(snap, description);
        dom.create_snapshot_xml(&xml, 0)
            .map_err(|e| from_virt(&e, &what))?;
        return Ok(());
    }
    // External fallback for imported domains with raw NVRAM or non-qcow2 disks.
    let dir = inner.machine_dir(name).join("snapshots");
    std::fs::create_dir_all(&dir)
        .map_err(|e| LabError::backend(format!("can't create {}: {e}", dir.display()), None))?;
    let disks: Vec<xml::ExternalDisk> = f
        .disks
        .iter()
        .filter(|d| !d.target.is_empty())
        .map(|d| {
            if d.device == "disk" && !d.readonly && d.source.is_some() {
                xml::ExternalDisk::Overlay {
                    target: d.target.clone(),
                    file: dir.join(format!("{snap}-{}.qcow2", d.target)),
                }
            } else {
                xml::ExternalDisk::Skip {
                    target: d.target.clone(),
                }
            }
        })
        .collect();
    let mem = dir.join(format!("{snap}.mem"));
    let xml = xml::render_external_snapshot(snap, description, active.then_some(&*mem), &disks);
    let mut flags = sys::VIR_DOMAIN_SNAPSHOT_CREATE_ATOMIC;
    if active {
        flush_guest_filesystems(&dom, name);
    } else {
        flags |= sys::VIR_DOMAIN_SNAPSHOT_CREATE_DISK_ONLY;
    }
    dom.create_snapshot_xml(&xml, flags)
        .map_err(|e| from_virt(&e, &what))?;
    Ok(())
}

/// Revert `dname` to snapshot `snap`, retrying with `REVERT_FORCE` if libvirt flags the
/// revert as risky and waiting past 1-second timestamp collisions on external revert overlays.
pub(crate) fn revert_blocking(
    inner: &Inner,
    conn: &Connect,
    dname: &str,
    snap: &str,
) -> LabResult<()> {
    let dom = lookup_for(inner, conn, dname, Access::Use)?;
    let s = find_snapshot(&dom, dname, snap)?;
    // Reverting discards the current state; remove any managed save image first so libvirt
    // doesn't refuse the revert on a hibernated domain.
    if has_managed_save(&dom) {
        dom.managed_save_remove(0)
            .map_err(|e| from_virt(&e, &format!("discard saved state of '{dname}'")))?;
    }
    let what = format!("revert '{dname}' to '{snap}'");
    let mut flags = 0;
    let mut collisions = 0;
    loop {
        match s.revert(flags) {
            Ok(()) => break,
            Err(e) if flags == 0 && e.code() == Enum::Known(ErrorNumber::SnapshotRevertRisky) => {
                tracing::warn!(%dname, %snap, "risky revert, forcing: {}", e.message());
                flags = sys::VIR_DOMAIN_SNAPSHOT_REVERT_FORCE;
            }
            // Reverting to an external snapshot creates `<disk>.<unix seconds>`
            // overlays; two reverts within one second collide. Wait and retry.
            Err(e)
                if collisions < 3
                    && e.message().contains("external snapshot file")
                    && e.message().contains("already exists") =>
            {
                collisions += 1;
                #[expect(
                    clippy::disallowed_methods,
                    reason = "runs on a spawn_blocking worker thread waiting past libvirt 1s external snapshot overlay timestamp"
                )]
                std::thread::sleep(Duration::from_millis(1100));
            }
            Err(e) => return Err(from_virt(&e, &what)),
        }
    }
    // A snapshot taken before this instance claimed the machine restores a
    // definition without our instance id: stamp it again so ownership stays intact.
    if class_of(inner, &dom, dname)? == DomainClass::Legacy {
        stamp(inner, &dom, dname)?;
    }
    Ok(())
}

/// Delete snapshot `snap` of `dname`.
pub(crate) fn delete_blocking(
    inner: &Inner,
    conn: &Connect,
    dname: &str,
    snap: &str,
) -> LabResult<()> {
    let dom = lookup_for(inner, conn, dname, Access::Use)?;
    find_snapshot(&dom, dname, snap)?
        .delete(0)
        .map_err(|e| from_virt(&e, &format!("delete snapshot '{snap}' of '{dname}'")))
}

pub(crate) fn find_snapshot(dom: &Domain, dname: &str, snap: &str) -> LabResult<DomainSnapshot> {
    Domain::lookup_snapshot_by_name(dom, snap, 0).map_err(|e| {
        if e.code() == Enum::Known(ErrorNumber::NoDomainSnapshot) {
            LabError::not_found(format!("snapshot '{snap}' of '{dname}'"))
        } else {
            from_virt(&e, &format!("find snapshot '{snap}' of '{dname}'"))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_snapshot_size_handles_internal_and_external() {
        let mut sizes = HashMap::new();
        sizes.insert("live".to_owned(), 256_000_000);
        sizes.insert("disk-only".to_owned(), 0);

        assert_eq!(
            resolve_snapshot_size_bytes(&[], "live", &sizes),
            Some(256_000_000)
        );
        assert_eq!(resolve_snapshot_size_bytes(&[], "disk-only", &sizes), None);
        assert_eq!(resolve_snapshot_size_bytes(&[], "unknown", &sizes), None);

        let f = std::env::temp_dir().join(format!("tl-snap-size-{}.bin", uuid::Uuid::new_v4()));
        std::fs::write(&f, [0u8; 123]).unwrap();
        assert_eq!(
            resolve_snapshot_size_bytes(std::slice::from_ref(&f), "ext", &sizes),
            Some(123)
        );
        let _ = std::fs::remove_file(&f);
    }
}
