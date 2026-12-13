//! Virtual optical media (CD-ROM) inspection, live/stopped ISO attach, and eject on libvirt.
//!
//! Only domains owned by this `labd` instance ([`crate::guard::DomainClass::Ours`], enforced
//! via [`Access::Destroy`]) may have their optical media mutated. Hibernated domains are
//! rejected because changing devices under a managed-save image breaks resume.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use lab_core::{CdromSlot, LabError, LabResult};
use virt::connect::Connect;
use virt::sys;

use crate::connection::{Inner, has_managed_save, hibernated_conflict, is_active, lookup_for};
use crate::error::from_virt;
use crate::guard::Access;
use crate::inspect::{self, CdromFacts};
use crate::xml;

fn canonicalize_iso(iso_path: &str) -> LabResult<PathBuf> {
    let canonical = Path::new(iso_path).canonicalize().map_err(|_| {
        LabError::invalid(
            format!("ISO image {iso_path} does not exist on the host"),
            Some("Ensure the ISO image is ready in the library and try again."),
        )
    })?;
    if !canonical.is_file() {
        return Err(LabError::invalid(
            format!("ISO image {iso_path} is not a regular file"),
            Some("Pick a valid ISO file."),
        ));
    }
    Ok(canonical)
}

fn select_attach_slot<'a>(
    slots: &'a [CdromFacts],
    name: &str,
    target_dev: Option<&str>,
) -> LabResult<&'a CdromFacts> {
    match target_dev {
        Some(req) => slots.iter().find(|s| s.target_dev == req).ok_or_else(|| {
            LabError::invalid(
                format!("'{name}' has no CD-ROM slot '{req}'"),
                Some("Pick one of the machine's existing CD-ROM devices or omit target_dev."),
            )
        }),
        None => slots.first().ok_or_else(|| {
            LabError::conflict(
                format!("'{name}' has no virtual CD-ROM drive"),
                Some("Stop the machine first to add a CD-ROM drive."),
            )
        }),
    }
}

fn select_eject_slot<'a>(
    config_slots: &'a [CdromFacts],
    live_slots: Option<&[CdromFacts]>,
    name: &str,
    target_dev: Option<&str>,
) -> LabResult<&'a CdromFacts> {
    if let Some(req) = target_dev {
        config_slots
            .iter()
            .find(|s| s.target_dev == req)
            .ok_or_else(|| {
                LabError::invalid(
                    format!("'{name}' has no CD-ROM slot '{req}'"),
                    Some("Pick one of the machine's existing CD-ROM devices or omit target_dev."),
                )
            })
    } else {
        if let Some(occupied) = config_slots.iter().find(|s| s.source.is_some()) {
            return Ok(occupied);
        }
        if let Some(live) = live_slots
            && let Some(occupied) = config_slots.iter().find(|s| {
                live.iter()
                    .any(|l| l.target_dev == s.target_dev && l.source.is_some())
            })
        {
            return Ok(occupied);
        }
        config_slots.first().ok_or_else(|| {
            LabError::conflict(format!("'{name}' has no virtual CD-ROM drive"), None)
        })
    }
}

/// List virtual optical drive (`device="cdrom"`) slots defined on `name`.
pub(crate) fn list_media_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
) -> LabResult<Vec<CdromSlot>> {
    let dom = lookup_for(inner, conn, name, Access::Read)?;
    let xml = dom
        .xml_desc(0)
        .map_err(|e| from_virt(&e, &format!("read the definition of '{name}'")))?;
    Ok(inspect::parse_cdroms(&xml)?
        .into_iter()
        .map(CdromFacts::into_slot)
        .collect())
}

/// Insert or swap an ISO file at `iso_path` into a CD-ROM slot on `name` (running or stopped).
pub(crate) fn attach_media_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
    iso_path: &str,
    target_dev: Option<&str>,
) -> LabResult<CdromSlot> {
    let dom = lookup_for(inner, conn, name, Access::Destroy)?;
    if has_managed_save(&dom) {
        return Err(hibernated_conflict(
            name,
            "Resume or stop the machine before attaching media.",
        ));
    }

    let canonical = canonicalize_iso(iso_path)?;
    let active = is_active(&dom, name)?;
    let config_xml = dom
        .xml_desc(sys::VIR_DOMAIN_XML_INACTIVE | sys::VIR_DOMAIN_XML_SECURE)
        .map_err(|e| from_virt(&e, &format!("read persistent definition of '{name}'")))?;
    let config_cdroms = inspect::parse_cdroms(&config_xml)?;

    if config_cdroms.is_empty() {
        if active {
            return Err(LabError::conflict(
                format!("'{name}' has no virtual CD-ROM drive and cannot add one while running"),
                Some("Stop the machine first, then attach the ISO."),
            ));
        }
        if let Some(req) = target_dev {
            return Err(LabError::invalid(
                format!("'{name}' has no CD-ROM slot '{req}'"),
                Some("Omit target_dev to add a new CD-ROM drive while the machine is stopped."),
            ));
        }
        let (updated_xml, dev) = xml::append_cdrom_slot(&config_xml, Some(&canonical))?;
        conn.define_domain_xml_flags(&updated_xml, sys::VIR_DOMAIN_DEFINE_VALIDATE)
            .map_err(|e| from_virt(&e, &format!("add a CD-ROM drive to '{name}'")))?;
        tracing::info!(
            %name,
            target_dev = %dev,
            iso = %canonical.display(),
            "added SATA CD-ROM slot and attached ISO on stopped legacy VM"
        );
        return Ok(CdromSlot {
            target_dev: dev,
            source_path: Some(canonical.to_string_lossy().into_owned()),
            boot_order: None,
        });
    }

    let slot = select_attach_slot(&config_cdroms, name, target_dev)?;
    let new_config_disk = xml::rewrite_cdrom_source(&slot.xml, Some(&canonical))?;
    dom.update_device_flags(&new_config_disk, sys::VIR_DOMAIN_AFFECT_CONFIG)
        .map_err(|e| {
            from_virt(
                &e,
                &format!(
                    "update CD-ROM '{}' in '{name}' persistent definition",
                    slot.target_dev
                ),
            )
        })?;

    if active {
        let live_xml = dom
            .xml_desc(0)
            .map_err(|e| from_virt(&e, &format!("read live definition of '{name}'")))?;
        let live_cdroms = inspect::parse_cdroms(&live_xml)?;
        let live_slot = live_cdroms
            .iter()
            .find(|s| s.target_dev == slot.target_dev)
            .ok_or_else(|| {
                LabError::conflict(
                    format!(
                        "'{name}' has no active CD-ROM slot '{}' while running",
                        slot.target_dev
                    ),
                    Some("Stop and start the machine so the CD-ROM drive is active."),
                )
            })?;
        let new_live_disk = xml::rewrite_cdrom_source(&live_slot.xml, Some(&canonical))?;
        dom.update_device_flags(
            &new_live_disk,
            sys::VIR_DOMAIN_AFFECT_LIVE | sys::VIR_DOMAIN_DEVICE_MODIFY_FORCE,
        )
        .map_err(|e| {
            from_virt(
                &e,
                &format!(
                    "insert ISO into CD-ROM '{}' on running '{name}'",
                    slot.target_dev
                ),
            )
        })?;
    }

    tracing::info!(
        %name,
        target_dev = %slot.target_dev,
        active,
        iso = %canonical.display(),
        "attached ISO media"
    );
    Ok(CdromSlot {
        target_dev: slot.target_dev.clone(),
        source_path: Some(canonical.to_string_lossy().into_owned()),
        boot_order: slot.boot_order,
    })
}

/// Eject media from a CD-ROM slot on `name` (running or stopped).
pub(crate) fn eject_media_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
    target_dev: Option<&str>,
) -> LabResult<CdromSlot> {
    let dom = lookup_for(inner, conn, name, Access::Destroy)?;
    if has_managed_save(&dom) {
        return Err(hibernated_conflict(
            name,
            "Resume or stop the machine before ejecting media.",
        ));
    }

    let active = is_active(&dom, name)?;
    let config_xml = dom
        .xml_desc(sys::VIR_DOMAIN_XML_INACTIVE)
        .map_err(|e| from_virt(&e, &format!("read persistent definition of '{name}'")))?;
    let config_cdroms = inspect::parse_cdroms(&config_xml)?;
    if config_cdroms.is_empty() {
        return Err(LabError::conflict(
            format!("'{name}' has no virtual CD-ROM drive"),
            None,
        ));
    }

    let live_cdroms = if active {
        let live_xml = dom
            .xml_desc(0)
            .map_err(|e| from_virt(&e, &format!("read live definition of '{name}'")))?;
        Some(inspect::parse_cdroms(&live_xml)?)
    } else {
        None
    };

    let slot = select_eject_slot(&config_cdroms, live_cdroms.as_deref(), name, target_dev)?;
    let new_config_disk = xml::rewrite_cdrom_source(&slot.xml, None)?;
    dom.update_device_flags(&new_config_disk, sys::VIR_DOMAIN_AFFECT_CONFIG)
        .map_err(|e| {
            from_virt(
                &e,
                &format!(
                    "eject CD-ROM '{}' in '{name}' persistent definition",
                    slot.target_dev
                ),
            )
        })?;

    if let Some(live_cdroms) = live_cdroms {
        let live_slot = live_cdroms
            .iter()
            .find(|s| s.target_dev == slot.target_dev)
            .ok_or_else(|| {
                LabError::conflict(
                    format!(
                        "'{name}' has no active CD-ROM slot '{}' while running",
                        slot.target_dev
                    ),
                    Some("Stop and start the machine so its CD-ROM configuration matches."),
                )
            })?;
        let new_live_disk = xml::rewrite_cdrom_source(&live_slot.xml, None)?;
        dom.update_device_flags(
            &new_live_disk,
            sys::VIR_DOMAIN_AFFECT_LIVE | sys::VIR_DOMAIN_DEVICE_MODIFY_FORCE,
        )
        .map_err(|e| {
            from_virt(
                &e,
                &format!("eject CD-ROM '{}' on running '{name}'", slot.target_dev),
            )
        })?;
    }

    tracing::info!(
        %name,
        target_dev = %slot.target_dev,
        active,
        "ejected ISO media"
    );
    Ok(CdromSlot {
        target_dev: slot.target_dev.clone(),
        source_path: None,
        boot_order: slot.boot_order,
    })
}

/// Collect every host file path currently mounted on any domain's CD-ROM drive (live or
/// persistent) so worker cache LRU eviction never deletes an actively mounted ISO.
pub(crate) fn attached_media_paths_blocking(conn: &Connect) -> Vec<PathBuf> {
    let Ok(doms) = conn.list_all_domains(0) else {
        return Vec::new();
    };
    let mut paths = BTreeSet::new();
    for dom in doms {
        for flags in [0, sys::VIR_DOMAIN_XML_INACTIVE] {
            let Ok(xml) = dom.xml_desc(flags) else {
                continue;
            };
            let Ok(cdroms) = inspect::parse_cdroms(&xml) else {
                continue;
            };
            for slot in cdroms {
                if let Some(src) = slot.source {
                    paths.insert(src);
                }
            }
        }
    }
    paths.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(dev: &str, src: Option<&str>) -> CdromFacts {
        CdromFacts {
            target_dev: dev.into(),
            source: src.map(PathBuf::from),
            boot_order: None,
            xml: String::new(),
        }
    }

    #[test]
    fn slot_selection_for_attach_and_eject() {
        let slots = vec![mk("sda", None), mk("sdb", Some("/iso/tools.iso"))];

        // Attach without target_dev defaults to slot 0 (sda).
        assert_eq!(
            select_attach_slot(&slots, "tl-vm", None)
                .unwrap()
                .target_dev,
            "sda"
        );
        // Attach with explicit target_dev selects that slot.
        assert_eq!(
            select_attach_slot(&slots, "tl-vm", Some("sdb"))
                .unwrap()
                .target_dev,
            "sdb"
        );
        // Unknown slot fails with invalid.
        assert_eq!(
            select_attach_slot(&slots, "tl-vm", Some("sdc"))
                .unwrap_err()
                .code(),
            "invalid"
        );

        // Eject without target_dev picks the first occupied slot (sdb).
        assert_eq!(
            select_eject_slot(&slots, None, "tl-vm", None)
                .unwrap()
                .target_dev,
            "sdb"
        );
        // Eject when all empty falls back to slot 0 (sda).
        let empty = vec![mk("sda", None), mk("sdb", None)];
        assert_eq!(
            select_eject_slot(&empty, None, "tl-vm", None)
                .unwrap()
                .target_dev,
            "sda"
        );
        // Eject falls back to live occupied slot if config is empty.
        let live = vec![mk("sda", None), mk("sdb", Some("/iso/live.iso"))];
        assert_eq!(
            select_eject_slot(&empty, Some(&live), "tl-vm", None)
                .unwrap()
                .target_dev,
            "sdb"
        );
    }

    #[test]
    fn canonicalize_iso_rejects_missing_and_directories() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.iso");
        std::fs::write(&file, b"iso").unwrap();

        assert_eq!(
            canonicalize_iso(file.to_str().unwrap()).unwrap(),
            file.canonicalize().unwrap()
        );
        assert_eq!(
            canonicalize_iso(dir.path().to_str().unwrap())
                .unwrap_err()
                .code(),
            "invalid"
        );
        assert_eq!(
            canonicalize_iso(dir.path().join("nope.iso").to_str().unwrap())
                .unwrap_err()
                .code(),
            "invalid"
        );
    }
}
