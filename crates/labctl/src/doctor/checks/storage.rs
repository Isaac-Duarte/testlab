//! Storage readiness checks: data directory free space, filesystem reflink capability,
//! and configured `data`, `library`, and `archive` storage locations.

use super::{DISK_FAIL_BYTES, DISK_WARN_BYTES, STORAGE_WARN_BYTES, fail, fmt_bytes, pass, warn};
use crate::doctor::parse;
use crate::doctor::{CheckResult, Facts, Status, StorageFacts};

/// Classify data directory free space: under 20 GiB fails, under 100 GiB warns.
pub fn disk_status(free_bytes: u64) -> Status {
    if free_bytes < DISK_FAIL_BYTES {
        Status::Fail
    } else if free_bytes < DISK_WARN_BYTES {
        Status::Warn
    } else {
        Status::Pass
    }
}

pub fn disk_space(f: &Facts) -> CheckResult {
    const ID: &str = "disk-space";
    const T: &str = "Disk space";
    let d = match &f.disk {
        Ok(d) => d,
        Err(e) => {
            return fail(
                ID,
                T,
                format!("Couldn't check free space: {e}."),
                "Check that the data dir's disk is mounted, or pass --data-dir",
            );
        }
    };
    let dir = d.data_dir.display();
    let status = disk_status(d.free_bytes);
    let mut detail = format!(
        "{} free of {} for VM disks in {dir}.",
        fmt_bytes(d.free_bytes),
        fmt_bytes(d.total_bytes)
    );
    if !d.exists {
        detail = format!(
            "{} free of {} on {} ({dir} doesn't exist yet).",
            fmt_bytes(d.free_bytes),
            fmt_bytes(d.total_bytes),
            d.probed.display()
        );
    }
    let more = "Free up space there, or point labd at a bigger disk (data_dir in /etc/labd/labd.toml, and --data-dir here)";
    match status {
        Status::Fail => fail(
            ID,
            T,
            format!("{detail} Under 20 GiB: not enough for even one Windows VM."),
            more,
        ),
        Status::Warn => warn(
            ID,
            T,
            format!("{detail} Under 100 GiB fits only a few VMs."),
            more,
        ),
        Status::Pass if !d.exists => warn(
            ID,
            T,
            detail,
            format!("sudo install -d -o {} {dir}", f.user),
        ),
        Status::Pass => pass(ID, T, detail),
    }
}

pub fn filesystem(f: &Facts) -> CheckResult {
    const ID: &str = "filesystem";
    const T: &str = "Filesystem";
    let probed = f.disk.as_ref().map(|d| d.probed.clone()).ok();
    let mount = probed
        .as_deref()
        .zip(f.mounts.as_deref())
        .and_then(|(p, m)| parse::mount_for(m, p));
    let Some(m) = mount else {
        return pass(
            ID,
            T,
            "Couldn't tell the data dir's filesystem type (informational only).",
        );
    };
    let mp = m.mount_point.display();
    let detail = match m.fstype.as_str() {
        "xfs" => format!(
            "XFS on {mp}: good. Full disk copies can be instant reflinks (XFS made with reflink=1, the default)."
        ),
        "btrfs" => format!(
            "btrfs on {mp}: good. Full disk copies are instant reflinks; consider `chattr +C` on the images folder to avoid copy-on-write slowdowns."
        ),
        fs => format!(
            "{fs} on {mp}: works. Linked clones are fast anyway; XFS (reflink) or btrfs would also make full disk copies instant."
        ),
    };
    pass(ID, T, detail)
}

/// Evaluate each storage location (`data`, `library`, `archive`): existence, write permissions
/// for the `labd` user, mount status, free space, and SSD/NVMe vs spinning/USB media for VM disks.
pub fn storage(f: &Facts) -> Vec<CheckResult> {
    ["data", "library", "archive"]
        .iter()
        .map(|k| match f.storage.iter().find(|s| s.kind == *k) {
            Some(s) => storage_location(s),
            None => pass(&format!("storage-{k}"), &storage_title(k), "Not checked."),
        })
        .collect()
}

fn storage_title(kind: &str) -> String {
    match kind {
        "data" => "Storage: data folder (VM disks)".into(),
        "library" => "Storage: library (ISOs)".into(),
        _ => "Storage: archive".into(),
    }
}

fn storage_location(s: &StorageFacts) -> CheckResult {
    let id = format!("storage-{}", s.kind);
    let t = storage_title(s.kind);
    let dir = s.path.display();
    let key = format!("{}_dir", s.kind);
    let who = s.labd_user.clone().unwrap_or_else(|| "you".into());
    let owner = s.labd_user.as_deref().unwrap_or("labd");
    if let (Some(m), Some(false)) = (&s.mount, s.mounted) {
        let detail = format!(
            "{dir} is on the drive at {}, which isn't mounted: {} can't be used until it is (labd keeps running and says so).",
            m.display(),
            if s.kind == "library" {
                "ISOs there"
            } else {
                "archives and backups there"
            }
        );
        let fix = format!(
            "Plug the drive in and run `sudo mount {0}` (it should be in /etc/fstab with `nofail`). Keep the empty mountpoint immutable so nothing is written there by mistake: `sudo chattr +i {0}` while unmounted (docs/storage.md).",
            m.display()
        );
        return warn(&id, &t, detail, fix);
    }
    let mut parts = vec![];
    if let (Some(free), Some(total)) = (s.free_bytes, s.total_bytes) {
        parts.push(format!("{} free of {}", fmt_bytes(free), fmt_bytes(total)));
    }
    if let Some(d) = &s.device {
        let mut kind = vec![];
        if s.usb == Some(true) {
            kind.push("USB");
        }
        match s.rotational {
            Some(true) => kind.push("spinning disk"),
            Some(false) => kind.push("SSD/NVMe"),
            None => {}
        }
        parts.push(if kind.is_empty() {
            format!("on {d}")
        } else {
            format!("on {d} ({})", kind.join(", "))
        });
    }
    let facts = if parts.is_empty() {
        String::new()
    } else {
        format!(" {}.", parts.join(", "))
    };
    if !s.exists {
        if s.writable == Some(false) {
            return fail(
                &id,
                &t,
                format!("{dir} doesn't exist and {who} can't create it.{facts}"),
                format!("sudo install -d -o {owner} -g {owner} {dir}"),
            );
        }
        if !s.default_location {
            return warn(
                &id,
                &t,
                format!("{dir} ({key} in labd.toml) doesn't exist yet.{facts}"),
                format!(
                    "sudo install -d -o {owner} -g {owner} {dir}, then re-run `sudo deploy/install.sh --skip-build` so labd may write there"
                ),
            );
        }
        return pass(
            &id,
            &t,
            format!("{dir} will be created when first needed.{facts}"),
        );
    }
    if s.writable == Some(false) {
        return fail(
            &id,
            &t,
            format!("{dir} isn't writable by {who}.{facts}"),
            format!("sudo chown {owner}:{owner} {dir}"),
        );
    }
    if s.kind == "data" && (s.rotational == Some(true) || s.usb == Some(true)) {
        return warn(
            &id,
            &t,
            format!(
                "{dir} holds VM disks and golden images, but it's on a {} disk.{facts} Machines will be slow.",
                if s.usb == Some(true) {
                    "USB"
                } else {
                    "spinning"
                }
            ),
            "Move the data folder to an SSD/NVMe: `sudo systemctl stop labd`, then `sudo labctl migrate-storage --data-dir /new/path` (docs/storage.md). ISOs and archives can stay on the slower disk (library_dir, archive_dir).",
        );
    }
    if s.kind != "data"
        && let Some(free) = s.free_bytes
        && free < STORAGE_WARN_BYTES
    {
        return warn(
            &id,
            &t,
            format!("{dir}: only {} free.{facts}", fmt_bytes(free)),
            format!(
                "Free up space there, or move it to a bigger disk: `sudo labctl migrate-storage --{} /new/path` (docs/storage.md)",
                key.replace('_', "-")
            ),
        );
    }
    pass(&id, &t, format!("{dir}: writable by {who}.{facts}"))
}

/// Non-blocking free-space hint for libvirt's managed-save directory (`/var/lib/libvirt/qemu/save`).
pub fn hibernate_save(f: &Facts) -> CheckResult {
    const ID: &str = "hibernate-save";
    const T: &str = "Hibernation save space";
    let Some(d) = &f.hibernate_save else {
        return pass(
            ID,
            T,
            "Couldn't read /var/lib/libvirt/qemu/save (informational; run as root or a libvirt group member to check).",
        );
    };
    let dir = d.data_dir.display();
    let detail = if d.exists {
        format!(
            "{} free of {} for hibernated VM memory in {dir}.",
            fmt_bytes(d.free_bytes),
            fmt_bytes(d.total_bytes)
        )
    } else {
        format!(
            "{} free of {} on {} ({dir} doesn't exist yet).",
            fmt_bytes(d.free_bytes),
            fmt_bytes(d.total_bytes),
            d.probed.display()
        )
    };
    if d.free_bytes < STORAGE_WARN_BYTES {
        warn(
            ID,
            T,
            format!(
                "{detail} Under 20 GiB is tight for hibernating multiple VMs (idle hibernation falls back to stop if space runs low)."
            ),
            "Free space on that filesystem, or bind-mount /var/lib/libvirt/qemu/save onto your data_dir disk (docs/storage.md)",
        )
    } else {
        pass(ID, T, detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::DiskFacts;
    use crate::doctor::checks::GIB;
    use crate::doctor::checks::tests::{healthy, one};

    fn loc(kind: &'static str, path: &str) -> StorageFacts {
        StorageFacts {
            kind,
            path: path.into(),
            default_location: false,
            mount: None,
            mounted: None,
            exists: true,
            labd_user: Some("labd".into()),
            writable: Some(true),
            free_bytes: Some(500 * GIB),
            total_bytes: Some(1000 * GIB),
            device: Some("nvme0n1".into()),
            rotational: Some(false),
            usb: Some(false),
        }
    }

    #[test]
    fn storage_locations() {
        let mut f = healthy();
        f.storage = vec![
            loc("data", "/srv/data"),
            loc("library", "/srv/data/images/iso"),
            loc("archive", "/srv/data/archive"),
        ];
        for k in ["storage-data", "storage-library", "storage-archive"] {
            assert_eq!(one(&f, k).status, Status::Pass, "{:?}", one(&f, k));
        }
        assert!(one(&f, "storage-data").detail.contains("SSD/NVMe"));

        // data_dir on a USB spinning disk: warn, with the migrate command.
        f.storage[0].rotational = Some(true);
        f.storage[0].usb = Some(true);
        f.storage[0].device = Some("sda".into());
        let r = one(&f, "storage-data");
        assert_eq!(r.status, Status::Warn);
        assert!(r.detail.contains("USB"), "{r:?}");
        assert!(r.fix.unwrap().contains("migrate-storage --data-dir"));

        // The archive drive unplugged: warn, mount + chattr hint.
        f.storage[2] = StorageFacts {
            path: "/srv/labstore/archive".into(),
            mount: Some("/srv/labstore".into()),
            mounted: Some(false),
            free_bytes: None,
            ..loc("archive", "")
        };
        let r = one(&f, "storage-archive");
        assert_eq!(r.status, Status::Warn);
        assert!(r.detail.contains("isn't mounted"), "{r:?}");
        let fix = r.fix.unwrap();
        assert!(
            fix.contains("sudo mount /srv/labstore") && fix.contains("chattr +i"),
            "{fix}"
        );

        // Not writable by labd: fail with a chown.
        f.storage[1].writable = Some(false);
        let r = one(&f, "storage-library");
        assert_eq!(r.status, Status::Fail);
        assert!(
            r.fix
                .unwrap()
                .contains("chown labd:labd /srv/data/images/iso")
        );

        // Default library folder not created yet: fine. Configured one missing: warn.
        f.storage[1] = StorageFacts {
            exists: false,
            default_location: true,
            ..loc("library", "/srv/data/images/iso")
        };
        assert_eq!(one(&f, "storage-library").status, Status::Pass);
        f.storage[1].default_location = false;
        assert_eq!(one(&f, "storage-library").status, Status::Warn);
        // Nearly full archive: warn.
        f.storage[2] = StorageFacts {
            free_bytes: Some(5 * GIB),
            ..loc("archive", "/x")
        };
        assert_eq!(one(&f, "storage-archive").status, Status::Warn);
    }

    #[test]
    fn disk_thresholds() {
        assert_eq!(disk_status(19 * GIB), Status::Fail);
        assert_eq!(disk_status(20 * GIB), Status::Warn);
        assert_eq!(disk_status(99 * GIB + GIB / 2), Status::Warn);
        assert_eq!(disk_status(100 * GIB), Status::Pass);
        let mut f = healthy();
        f.disk = Ok(DiskFacts {
            free_bytes: 50 * GIB,
            ..f.disk.clone().unwrap()
        });
        let r = one(&f, "disk-space");
        assert_eq!(r.status, Status::Warn);
        assert!(
            r.detail.starts_with("50.0 GiB free of 1000.0 GiB"),
            "{}",
            r.detail
        );
        // Missing data dir: measured on the parent, warn with a create command.
        f.disk = Ok(DiskFacts {
            exists: false,
            probed: "/srv".into(),
            free_bytes: 500 * GIB,
            ..f.disk.clone().unwrap()
        });
        let r = one(&f, "disk-space");
        assert_eq!(r.status, Status::Warn);
        assert_eq!(r.fix.as_deref(), Some("sudo install -d -o alice /srv/data"));
    }

    #[test]
    fn hibernate_save_is_non_blocking_and_warns_when_tight() {
        let mut f = healthy();
        let r = one(&f, "hibernate-save");
        assert_eq!(r.status, Status::Pass, "{r:?}");

        // Tight save space (< 20 GiB): warn (never fail) with actionable hint.
        f.hibernate_save = Some(DiskFacts {
            data_dir: "/var/lib/libvirt/qemu/save".into(),
            exists: true,
            probed: "/var/lib/libvirt/qemu/save".into(),
            free_bytes: 12 * GIB,
            total_bytes: 50 * GIB,
        });
        let r = one(&f, "hibernate-save");
        assert_eq!(r.status, Status::Warn, "{r:?}");
        assert!(r.fix.as_deref().unwrap().contains("docs/storage.md"));

        // Inaccessible save directory: informational pass (non-blocking).
        f.hibernate_save = None;
        let r = one(&f, "hibernate-save");
        assert_eq!(r.status, Status::Pass, "{r:?}");
    }
}
