//! Domain creation and destruction on libvirt.
//!
//! Creation provisions a per-machine directory (`disk0.qcow2` overlay or blank image plus
//! a qcow2 UEFI NVRAM copy), renders and validates domain XML via [`crate::plan`] and
//! [`crate::xml`], and rolls back freshly created files on failure. Destruction refuses
//! unmanaged domains, undefines the domain (optionally keeping TPM state when archiving),
//! and removes only regular files verified to live inside the machine's own directory.

use std::path::{Path, PathBuf};

use lab_core::{CreateSpec, LabError, LabResult, OsFamily, Resources};
use virt::connect::Connect;
use virt::sys;

use crate::connection::{
    Inner, ensure_network_active, facts, has_managed_save, hibernated_conflict, is_active,
    lookup_for, now_rfc3339, random_password,
};
use crate::disk;
use crate::error::from_virt;
use crate::guard::{self, Access};
use crate::inspect;
use crate::plan;
use crate::xml;

/// Returns `true` if `dir` is an existing directory containing solely a regular (non-symlink)
/// `seed.iso` file pre-staged by `lab-node` right before domain creation (§6.3).
fn dir_contains_only_seed_iso(dir: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut saw_seed = false;
    for entry in rd {
        let Ok(entry) = entry else { return false };
        if entry.file_name() != "seed.iso" {
            return false;
        }
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            return false;
        };
        if !meta.file_type().is_file() {
            return false;
        }
        saw_seed = true;
    }
    saw_seed
}

/// Create and define a new Testlab domain from `spec`, returning its backend domain name.
pub(crate) fn create_blocking(
    inner: &Inner,
    conn: &Connect,
    spec: &CreateSpec,
) -> LabResult<String> {
    let cfg = &inner.cfg;
    let name = &spec.backend_name;
    guard::validate_new_name(name, &cfg.name_prefix)?;
    if spec.os == OsFamily::MacOs {
        return Err(plan::macos_unsupported());
    }
    if conn.lookup_domain_by_name(name).is_ok() {
        return Err(LabError::invalid(
            format!("a machine called '{name}' already exists"),
            Some("Pick another name."),
        ));
    }

    let network = if spec.network.trim().is_empty() {
        cfg.default_network.clone()
    } else {
        spec.network.clone()
    };
    ensure_network_active(conn, &network)?;

    let existing_file = |p: &str, what: &str| -> LabResult<PathBuf> {
        let path = Path::new(p);
        match path.canonicalize() {
            Ok(c) if c.is_file() => Ok(c),
            _ => Err(LabError::invalid(
                format!("{what} {p} does not exist on the host"),
                Some("Download it again from the Images page, or pick another one."),
            )),
        }
    };
    let base = spec
        .base_image
        .as_deref()
        .map(|b| existing_file(b, "base image"))
        .transpose()?;
    let media = spec
        .install_media
        .iter()
        .map(|m| existing_file(m, "install medium"))
        .collect::<LabResult<Vec<_>>>()?;

    let mdir = inner.machine_dir(name);
    let uuid = uuid::Uuid::new_v4();
    let reconnect_ms = crate::thermal::qemu_uses_reconnect_ms(conn);
    let default_thermal = lab_core::ThermalConfig::default_enabled();
    let thermal_bmc = if spec.hardware.thermal_sensors == Some(true) {
        let ports = inner
            .thermal
            .ensure_running(name, 0, 0, default_thermal.clone(), uuid)?;
        Some(crate::thermal::ThermalBmcAttachment {
            bmc_port: ports.bmc_port,
            acpi_port: ports.acpi_port,
            ssdt_path: crate::thermal::acpi::ssdt_path(&mdir),
            reconnect_ms,
        })
    } else {
        None
    };
    let has_thermal = thermal_bmc.is_some();
    let default_battery = lab_core::BatteryConfig::default_enabled();
    let battery = if spec.hardware.battery == Some(true) {
        match inner
            .battery
            .ensure_running(name, 0, default_battery.clone())
        {
            Ok(acpi_port) => Some(crate::battery::BatteryAttachment {
                acpi_port,
                ssdt_path: crate::battery::acpi::ssdt_path(&mdir),
                reconnect_ms,
            }),
            Err(e) => {
                if has_thermal {
                    inner.thermal.stop(name);
                }
                return Err(e);
            }
        }
    } else {
        None
    };
    let has_battery = battery.is_some();
    let stop_listeners = || {
        if has_thermal {
            inner.thermal.stop(name);
        }
        if has_battery {
            inner.battery.stop(name);
        }
    };
    let p = match plan::plan(plan::PlanInputs {
        spec,
        network,
        firmware: &inner.firmware,
        machine_dir: &mdir,
        created: now_rfc3339(),
        uuid,
        console_password: random_password(),
        base_image: base.clone(),
        install_media: media,
        instance: cfg.instance_id.clone(),
        thermal_bmc,
        battery,
    }) {
        Ok(p) => p,
        Err(e) => {
            stop_listeners();
            return Err(e);
        }
    };
    // A base inside machines_dir would be another machine's disk, which deleting that
    // machine would remove and break this clone. Golden images must live elsewhere.
    let machines_root = cfg
        .machines_dir
        .canonicalize()
        .unwrap_or_else(|_| cfg.machines_dir.clone());
    if let Some(b) = &base
        && b.starts_with(&machines_root)
    {
        stop_listeners();
        return Err(LabError::invalid(
            "the base image can't be inside the machines directory",
            Some("Use a golden image from the images folder, not another machine's disk."),
        ));
    }

    if let Err(e) = std::fs::create_dir_all(&cfg.machines_dir) {
        stop_listeners();
        return Err(LabError::backend(
            format!("can't create {}: {e}", cfg.machines_dir.display()),
            Some("Make the machines directory writable by labd."),
        ));
    }
    let mut pre_existing_seed_dir = false;
    if let Err(e) = std::fs::create_dir(&mdir) {
        if e.kind() == std::io::ErrorKind::AlreadyExists && dir_contains_only_seed_iso(&mdir) {
            // Node-local SeedSpec ISO may be pre-staged at <mdir>/seed.iso right before create (§6.3).
            pre_existing_seed_dir = true;
        } else {
            stop_listeners();
            return Err(if e.kind() == std::io::ErrorKind::AlreadyExists {
                LabError::invalid(
                    format!(
                        "leftover files from an earlier machine exist in {}",
                        mdir.display()
                    ),
                    Some("Ask an admin to remove that folder, or pick another name."),
                )
            } else {
                LabError::backend(format!("can't create {}: {e}", mdir.display()), None)
            });
        }
    }

    let build = || -> LabResult<()> {
        match &base {
            Some(b) => {
                let info = disk::info(b)?;
                let want = spec.resources.disk_gib.saturating_mul(1 << 30);
                let grow = (want > info.virtual_size).then_some(want);
                disk::create_overlay(b, &info.format, &p.disk_path, grow)?;
            }
            None => disk::create_blank(&p.disk_path, spec.resources.disk_gib)?,
        }
        disk::convert_to_qcow2(
            &p.firmware.vars_template,
            &p.firmware.vars_format,
            &p.nvram_path,
        )?;
        if has_thermal {
            crate::thermal::acpi::write_ssdt_file(&mdir, &default_thermal)?;
        }
        if has_battery {
            crate::battery::acpi::write_ssdt_file(&mdir, &default_battery)?;
        }
        let xml = xml::render_domain(&p);
        if tracing::enabled!(tracing::Level::DEBUG) {
            let redacted = xml::redact_graphics_passwords(&xml);
            tracing::debug!(%name, "defining domain:\n{redacted}");
        }
        conn.define_domain_xml_flags(&xml, sys::VIR_DOMAIN_DEFINE_VALIDATE)
            .map_err(|e| from_virt(&e, &format!("define '{name}'")))?;
        Ok(())
    };
    if let Err(e) = build() {
        if has_thermal {
            crate::thermal::acpi::remove_ssdt_file(&mdir);
        }
        if has_battery {
            crate::battery::acpi::remove_ssdt_file(&mdir);
        }
        stop_listeners();
        // Roll back only what we just created inside the fresh machine directory.
        for f in [&p.disk_path, &p.nvram_path] {
            let _ = std::fs::remove_file(f);
        }
        if !pre_existing_seed_dir {
            let _ = std::fs::remove_dir(&mdir);
        }
        return Err(e);
    }
    tracing::info!(%name, os = ?spec.os, "created machine");
    Ok(name.clone())
}

/// Power off, undefine, and remove files belonging to a Testlab-owned domain.
///
/// When `keep_tpm` is true (used when removing an exported machine for archiving), swtpm
/// state is preserved on the host so BitLocker and Windows Hello keys survive a restore;
/// see [`crate::storage::discard_blocking`] for cleanup when an archive is discarded.
pub(crate) fn delete_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
    keep_tpm: bool,
) -> LabResult<()> {
    let dom = lookup_for(inner, conn, name, Access::Destroy)?;
    let mdir = inner.machine_dir(name);

    // Collect every file the domain references (live + persistent XML + snapshots).
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut protected: Vec<PathBuf> = Vec::new();
    for flags in [0, sys::VIR_DOMAIN_XML_INACTIVE] {
        let f = facts(&dom, flags, name)?;
        for d in &f.disks {
            if d.device == "disk" {
                candidates.extend(d.source.iter().cloned());
                candidates.extend(d.backing.iter().cloned());
            } else if d.device == "cdrom" {
                // Include node-local seed.iso inside machine_dir (guard::deletable_files
                // guarantees anything outside machine_dir is never touched).
                candidates.extend(d.source.iter().cloned());
            }
        }
        candidates.extend(f.nvram.iter().cloned());
        if let Some(b) = f.testlab.as_ref().and_then(|t| t.base.clone()) {
            protected.push(PathBuf::from(b));
        }
    }
    // Always consider node-local seed.iso and ACPI SSDTs inside machine_dir.
    candidates.push(mdir.join("seed.iso"));
    candidates.push(crate::thermal::acpi::ssdt_path(&mdir));
    candidates.push(crate::battery::acpi::ssdt_path(&mdir));
    if let Ok(snaps) = dom.list_all_snapshots(0) {
        for s in snaps {
            if let Ok(x) = s.xml_desc(0)
                && let Ok(sf) = inspect::parse_snapshot(&x)
            {
                candidates.extend(sf.files);
            }
        }
    }

    if is_active(&dom, name)? {
        dom.destroy()
            .map_err(|e| from_virt(&e, &format!("power off '{name}'")))?;
    }
    inner.thermal.stop(name);
    inner.battery.stop(name);
    let flags = sys::VIR_DOMAIN_UNDEFINE_MANAGED_SAVE
        | sys::VIR_DOMAIN_UNDEFINE_SNAPSHOTS_METADATA
        | sys::VIR_DOMAIN_UNDEFINE_CHECKPOINTS_METADATA
        | sys::VIR_DOMAIN_UNDEFINE_NVRAM
        | if keep_tpm {
            sys::VIR_DOMAIN_UNDEFINE_KEEP_TPM
        } else {
            sys::VIR_DOMAIN_UNDEFINE_TPM
        };
    dom.undefine_flags(flags)
        .map_err(|e| from_virt(&e, &format!("remove '{name}'")))?;

    for f in guard::deletable_files(&candidates, &mdir, &protected) {
        match std::fs::remove_file(&f) {
            Ok(()) => tracing::info!(file = %f.display(), "deleted"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(LabError::backend(
                    format!(
                        "machine removed, but {} could not be deleted: {e}",
                        f.display()
                    ),
                    Some("Ask an admin to delete the file manually."),
                ));
            }
        }
    }
    let _ = std::fs::remove_dir(mdir.join("snapshots"));
    if mdir.exists()
        && let Err(e) = std::fs::remove_dir(&mdir)
    {
        tracing::warn!(dir = %mdir.display(), "machine directory not empty after delete: {e}");
    }
    tracing::info!(%name, "deleted machine");
    Ok(())
}

/// Update a stopped Testlab-owned domain's vCPU, memory, and (grow-only) system disk.
pub(crate) fn resize_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
    resources: &Resources,
) -> LabResult<()> {
    let dom = lookup_for(inner, conn, name, Access::Destroy)?;
    if is_active(&dom, name)? {
        return Err(LabError::conflict(
            format!("'{name}' is running"),
            Some("Stop the machine before resizing it, or choose Stop, resize & start."),
        ));
    }
    if has_managed_save(&dom) {
        return Err(hibernated_conflict(
            name,
            "Resume and stop it, or use Force stop to discard its saved state before resizing.",
        ));
    }

    let xml = dom
        .xml_desc(sys::VIR_DOMAIN_XML_INACTIVE | sys::VIR_DOMAIN_XML_SECURE)
        .map_err(|e| from_virt(&e, &format!("read XML of '{name}'")))?;
    let f = inspect::parse_domain(&xml)?;

    // Grow the system disk if requested (shrinking is refused; growing a file outside the
    // machine's own directory is refused so base images are never altered).
    if resources.disk_gib > 0
        && let Some(disk_path) = f
            .disks
            .iter()
            .find(|d| d.device == "disk")
            .and_then(|d| d.source.as_ref())
    {
        let info = disk::info(disk_path)?;
        let want_bytes = resources.disk_gib.saturating_mul(1 << 30);
        if want_bytes < info.virtual_size {
            let cur_gib = info.virtual_size.div_ceil(1 << 30);
            return Err(LabError::invalid(
                format!(
                    "Disk size can only grow (currently {cur_gib} GiB, asked for {} GiB)",
                    resources.disk_gib
                ),
                Some("Keep the disk at its current size or make it larger."),
            )
            .on_field("disk_gib"));
        }
        if want_bytes > info.virtual_size {
            let mdir = inner.machine_dir(name);
            let mdir_canon = mdir.canonicalize().unwrap_or(mdir);
            let disk_canon = disk_path
                .canonicalize()
                .unwrap_or_else(|_| disk_path.clone());
            if !disk_canon.starts_with(&mdir_canon) {
                return Err(LabError::invalid(
                    format!("'{name}' disk is outside its machine folder and won't be resized"),
                    None,
                ));
            }
            disk::resize(&disk_canon, resources.disk_gib)?;
        }
    }

    let updated = xml::rewrite_resources(&xml, resources.vcpus, resources.memory_mib)?;
    conn.define_domain_xml_flags(&updated, sys::VIR_DOMAIN_DEFINE_VALIDATE)
        .map_err(|e| from_virt(&e, &format!("resize '{name}'")))?;
    tracing::info!(
        %name,
        vcpus = resources.vcpus,
        memory_mib = resources.memory_mib,
        disk_gib = resources.disk_gib,
        "resized machine"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_are_vnc_sized() {
        let p = random_password();
        assert_eq!(p.len(), 8);
        assert!(p.bytes().all(|b| b.is_ascii_alphanumeric()));
        assert_ne!(p, random_password());
    }

    #[test]
    fn seed_iso_only_dir_guard_allows_only_regular_seed_iso() {
        let tmp = tempfile::tempdir().unwrap();
        let empty = tmp.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        assert!(!dir_contains_only_seed_iso(&empty));

        let only_seed = tmp.path().join("only-seed");
        std::fs::create_dir(&only_seed).unwrap();
        std::fs::write(only_seed.join("seed.iso"), b"iso").unwrap();
        assert!(dir_contains_only_seed_iso(&only_seed));

        // Adding another file (e.g. leftover disk0.qcow2) must fail the guard.
        std::fs::write(only_seed.join("disk0.qcow2"), b"leftover").unwrap();
        assert!(!dir_contains_only_seed_iso(&only_seed));

        // Symlinked seed.iso must be refused.
        let sym_dir = tmp.path().join("sym-seed");
        std::fs::create_dir(&sym_dir).unwrap();
        let target = tmp.path().join("outside.iso");
        std::fs::write(&target, b"iso").unwrap();
        std::os::unix::fs::symlink(&target, sym_dir.join("seed.iso")).unwrap();
        assert!(!dir_contains_only_seed_iso(&sym_dir));
    }
}
