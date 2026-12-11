//! Where Testlab keeps things (see `docs/storage.md`):
//!
//! * **data** (`data_dir`): machine disks, golden images, seed discs, build scratch, the
//!   database. Always needed; must be fast.
//! * **library** (`library_dir`, default `<data_dir>/images/iso`): ISOs and downloaded
//!   installers.
//! * **archive** (`archive_dir`, default `<data_dir>/archive`): machine archives and
//!   golden-image backups.
//!
//! The library and archive may live on a drive that can be missing (USB, `nofail`). With
//! `library_mount` / `archive_mount` set, a location is only **available** while that mount
//! point really has a filesystem mounted on it (it's listed in `/proc/self/mountinfo` and
//! sits on a different device than its parent folder). Otherwise the folder underneath is
//! just an empty directory on the system disk, and labd never writes into it: the location
//! is reported "unavailable" with a plain reason, features that need it fail with a hint,
//! and everything else keeps working. Availability is checked on every use, so plugging
//! the drive in (and mounting it) needs no restart.
//!
//! Free space is checked before work starts ([`Storage::require_space`]), so a job fails
//! in its first second with "needs X, has Y" rather than 17 minutes in.
//!
//! All filesystem access goes through [`Fs`], so tests can fake mounts, free space and
//! `/sys/block` (`FakeFs`, available under `test` / `test-support`).

pub mod copy;
pub mod fs;
pub mod migrate;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use lab_core::{LabError, LabResult, StorageKind, StorageLocation};
use uuid::Uuid;

use crate::config::Config;
use crate::images::download::human_bytes;
#[cfg(any(test, feature = "test-support"))]
pub use fs::FakeFs;
pub use fs::{Fs, MountEntry, RealFs};

/// Extra room every space check keeps free on top of what the work needs.
pub const MARGIN_BYTES: u64 = 2 << 30;

/// One configured location.
#[derive(Debug, Clone, PartialEq)]
pub struct Location {
    pub kind: StorageKind,
    pub path: PathBuf,
    /// The mount point it must be on (`*_mount`), if any.
    pub mount: Option<PathBuf>,
}

/// What a location looks like right now.
#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub location: Location,
    /// `Err((reason, hint))` when it can't be used.
    pub usable: Result<(), (String, String)>,
    /// Unusable because its removable drive isn't there (vs. not writable).
    pub drive_missing: bool,
    pub total: Option<u64>,
    pub free: Option<u64>,
    pub mount: Option<MountEntry>,
    pub device: Option<String>,
    pub rotational: Option<bool>,
    pub usb: Option<bool>,
    /// `st_dev` of the folder (or its nearest existing parent).
    pub dev: Option<u64>,
}

/// What members are told when a location can't be used: no host paths or commands, only
/// that an admin can fix it. Admins get the full reason and fix.
pub fn member_text(kind: StorageKind, drive_missing: bool) -> (String, String) {
    if drive_missing {
        (
            format!("The drive for {} isn't connected", label(kind)),
            "Ask an admin to connect it.".to_owned(),
        )
    } else {
        (
            format!("{} can't be used right now", capitalize(label(kind))),
            "Ask an admin to check the host's storage.".to_owned(),
        )
    }
}

pub fn label(kind: StorageKind) -> &'static str {
    match kind {
        StorageKind::Data => "Testlab's data folder",
        StorageKind::Library => "the image library",
        StorageKind::Archive => "the archive",
    }
}

/// The storage locations from the config, and checks on them.
pub struct Storage {
    locations: Vec<Location>,
    fs: RwLock<Arc<dyn Fs>>,
    /// Active in-flight byte reservations keyed by upload/job UUID so concurrent multi-GiB
    /// uploads cannot race to `ENOSPC` (§6.4).
    reservations: Mutex<HashMap<Uuid, (StorageKind, u64)>>,
}

impl Storage {
    pub fn new(config: &Config, fs: Arc<dyn Fs>) -> Self {
        Self {
            locations: vec![
                Location {
                    kind: StorageKind::Data,
                    path: config.data_dir.clone(),
                    mount: None,
                },
                Location {
                    kind: StorageKind::Library,
                    path: config.library_dir(),
                    mount: config.library_mount.clone(),
                },
                Location {
                    kind: StorageKind::Archive,
                    path: config.archive_dir(),
                    mount: config.archive_mount.clone(),
                },
            ],
            fs: RwLock::new(fs),
            reservations: Mutex::new(HashMap::new()),
        }
    }

    /// Swap the filesystem view (tests).
    pub fn replace_fs(&self, fs: Arc<dyn Fs>) {
        *crate::write_unpoison(&self.fs) = fs;
    }

    fn fs(&self) -> Arc<dyn Fs> {
        crate::read_unpoison(&self.fs).clone()
    }

    pub fn location(&self, kind: StorageKind) -> &Location {
        self.locations
            .iter()
            .find(|l| l.kind == kind)
            .expect("every kind is configured")
    }

    pub fn path(&self, kind: StorageKind) -> &Path {
        &self.location(kind).path
    }

    /// The location a path is in (the most specific one), if any.
    pub fn kind_of(&self, path: &Path) -> Option<StorageKind> {
        self.locations
            .iter()
            .filter(|l| path.starts_with(&l.path))
            .max_by_key(|l| l.path.components().count())
            .map(|l| l.kind)
    }

    /// Check one location now.
    pub fn status(&self, kind: StorageKind) -> Status {
        check(&*self.fs(), self.location(kind))
    }

    /// Every location, for `GET /api/host/capacity`.
    pub fn report(&self) -> Vec<StorageLocation> {
        self.report_for(true)
    }

    /// Every location as `admin` (or not) may see it: members get no host paths, devices
    /// or commands (see [`member_text`]).
    pub fn report_for(&self, admin: bool) -> Vec<StorageLocation> {
        let all: Vec<Status> = self.locations.iter().map(|l| self.status(l.kind)).collect();
        all.iter()
            .map(|s| {
                let same: Vec<StorageKind> = all
                    .iter()
                    .filter(|o| o.location.kind != s.location.kind)
                    .filter(|o| s.dev.is_some() && o.dev == s.dev)
                    .map(|o| o.location.kind)
                    .collect();
                let mut loc = to_api(s, same);
                if !admin {
                    loc.path = String::new();
                    loc.required_mount = None;
                    loc.mount_point = None;
                    loc.device = None;
                    if s.usable.is_err() {
                        let (r, h) = member_text(s.location.kind, s.drive_missing);
                        loc.reason = Some(r);
                        loc.hint = Some(h);
                    }
                }
                loc
            })
            .collect()
    }

    /// The location's folder, created if needed, or an error saying why it can't be used.
    pub fn require(&self, kind: StorageKind) -> LabResult<PathBuf> {
        self.require_as(kind, true)
    }

    /// [`Storage::require`], worded for an admin or a member (see [`member_text`]).
    pub fn require_as(&self, kind: StorageKind, admin: bool) -> LabResult<PathBuf> {
        let st = self.status(kind);
        if let Err((reason, hint)) = st.usable {
            if !admin {
                let (r, h) = member_text(kind, st.drive_missing);
                return Err(LabError::conflict(r, Some(&h)));
            }
            return Err(LabError::conflict(reason, Some(&hint)));
        }
        let p = st.location.path.clone();
        self.fs().create_dir_all(&p).map_err(|e| {
            LabError::backend(
                format!("can't create {}: {e}", p.display()),
                Some("Check the folder's owner and permissions (it must be writable by the user labd runs as), or run `labctl doctor`."),
            )
        })?;
        Ok(p)
    }

    /// Sum of active in-flight byte reservations affecting `kind` (including reservations on any
    /// other configured [`StorageKind`] sharing the same underlying filesystem device).
    #[must_use]
    pub fn reserved_bytes(&self, kind: StorageKind) -> u64 {
        let reservations = crate::lock_unpoison(&self.reservations);
        self.reserved_bytes_locked(&reservations, kind, None)
    }

    fn reserved_bytes_locked(
        &self,
        reservations: &HashMap<Uuid, (StorageKind, u64)>,
        kind: StorageKind,
        exclude_id: Option<Uuid>,
    ) -> u64 {
        if reservations.is_empty() {
            return 0;
        }
        let target_dev = self.status(kind).dev;
        let mut dev_cache: HashMap<StorageKind, Option<u64>> = HashMap::new();
        dev_cache.insert(kind, target_dev);

        let mut total = 0u64;
        for (&res_id, &(res_kind, bytes)) in reservations {
            if exclude_id == Some(res_id) {
                continue;
            }
            let same_fs = if res_kind == kind {
                true
            } else if let Some(t_dev) = target_dev {
                let r_dev = *dev_cache
                    .entry(res_kind)
                    .or_insert_with(|| self.status(res_kind).dev);
                r_dev == Some(t_dev)
            } else {
                false
            };
            if same_fs {
                total = total.saturating_add(bytes);
            }
        }
        total
    }

    /// Atomically verify free space (accounting for all active reservations) and record an
    /// in-flight reservation of `need` bytes under `id` (§6.4).
    pub fn reserve_space(
        &self,
        id: Uuid,
        kind: StorageKind,
        need: u64,
        what: &str,
        admin: bool,
    ) -> LabResult<()> {
        let mut reservations = crate::lock_unpoison(&self.reservations);
        self.check_space_locked(&reservations, Some(id), kind, need, what, admin)?;
        reservations.insert(id, (kind, need));
        Ok(())
    }

    /// Adjust the remaining un-written bytes held by an active reservation (e.g. as chunks flush
    /// to disk so bytes already subtracted from `statvfs` are not double-counted).
    pub fn update_reservation_remaining(&self, id: Uuid, remaining_bytes: u64) {
        let mut reservations = crate::lock_unpoison(&self.reservations);
        if let Some((_, bytes)) = reservations.get_mut(&id) {
            *bytes = remaining_bytes;
        }
    }

    /// Release an in-flight byte reservation when an upload completes, fails, or is reaped.
    pub fn release_reservation(&self, id: Uuid) {
        crate::lock_unpoison(&self.reservations).remove(&id);
    }

    /// Fail unless `kind` has `need` bytes (+ [`MARGIN_BYTES`]) free. `what` completes
    /// "not enough free space for ...", e.g. "the Windows 11 base image".
    pub fn require_space(&self, kind: StorageKind, need: u64, what: &str) -> LabResult<()> {
        self.require_space_as(kind, need, what, true)
    }

    /// [`Storage::require_space`], worded for an admin or a member (no host path).
    /// Subtracts all active in-flight byte reservations on the same filesystem (§6.4).
    pub fn require_space_as(
        &self,
        kind: StorageKind,
        need: u64,
        what: &str,
        admin: bool,
    ) -> LabResult<()> {
        let reservations = crate::lock_unpoison(&self.reservations);
        self.check_space_locked(&reservations, None, kind, need, what, admin)
    }

    fn check_space_locked(
        &self,
        reservations: &HashMap<Uuid, (StorageKind, u64)>,
        exclude_id: Option<Uuid>,
        kind: StorageKind,
        need: u64,
        what: &str,
        admin: bool,
    ) -> LabResult<()> {
        let st = self.status(kind);
        if let Err((reason, hint)) = &st.usable {
            if !admin {
                let (r, h) = member_text(kind, st.drive_missing);
                return Err(LabError::conflict(r, Some(&h)));
            }
            return Err(LabError::conflict(reason.clone(), Some(hint)));
        }
        let reserved = self.reserved_bytes_locked(reservations, kind, exclude_id);
        let free = st.free.map_or(u64::MAX, |f| f.saturating_sub(reserved));
        let want = need.saturating_add(MARGIN_BYTES);
        if free >= want {
            return Ok(());
        }
        if !admin {
            return Err(LabError::Capacity {
                message: format!(
                    "{what} needs about {} free on {}, but only {} is free there",
                    human_bytes(want),
                    label(kind),
                    human_bytes(free),
                ),
                hint: Some("Ask an admin to free up space there.".to_owned()),
            });
        }
        Err(LabError::Capacity {
            message: format!(
                "{what} needs about {} free on {} ({}), but only {} is free there",
                human_bytes(want),
                st.location.path.display(),
                label(kind),
                human_bytes(free),
            ),
            hint: Some(format!(
                "Free up at least {} there (delete machines, images or archives you no longer need), or move {} to a bigger disk (see docs/storage.md).",
                human_bytes(want - free),
                label(kind)
            )),
        })
    }

    /// Fail if `path` is in an unavailable location (e.g. an ISO on a drive that's
    /// unplugged), with that location's reason and hint.
    pub fn require_readable(&self, path: &Path) -> LabResult<()> {
        self.require_readable_as(path, true)
    }

    /// [`Storage::require_readable`], worded for an admin or a member.
    pub fn require_readable_as(&self, path: &Path, admin: bool) -> LabResult<()> {
        if let Some(kind) = self.kind_of(path) {
            let st = self.status(kind);
            if let Err((reason, hint)) = st.usable {
                if !admin {
                    let (r, h) = member_text(kind, st.drive_missing);
                    return Err(LabError::conflict(r, Some(&h)));
                }
                return Err(LabError::conflict(reason, Some(&hint)));
            }
        }
        Ok(())
    }
}

fn to_api(s: &Status, same_disk_as: Vec<StorageKind>) -> StorageLocation {
    let (reason, hint) = match &s.usable {
        Ok(()) => (None, None),
        Err((r, h)) => (Some(r.clone()), Some(h.clone())),
    };
    let ok = s.usable.is_ok();
    StorageLocation {
        kind: s.location.kind,
        path: s.location.path.to_string_lossy().into_owned(),
        available: ok,
        reason,
        hint,
        total_bytes: s.total.filter(|_| ok),
        free_bytes: s.free.filter(|_| ok),
        required_mount: s
            .location
            .mount
            .as_ref()
            .map(|m| m.to_string_lossy().into_owned()),
        mount_point: s
            .mount
            .as_ref()
            .map(|m| m.mount_point.to_string_lossy().into_owned()),
        device: s.device.clone(),
        rotational: s.rotational,
        usb: s.usb,
        same_disk_as,
    }
}

/// The nearest existing folder at or above `p`.
pub(crate) fn existing_ancestor(fs: &dyn Fs, p: &Path) -> PathBuf {
    let mut cur = p;
    loop {
        if fs.is_dir(cur) {
            return cur.to_path_buf();
        }
        match cur.parent() {
            Some(parent) => cur = parent,
            None => return PathBuf::from("/"),
        }
    }
}

/// Is `p` the root of a mounted filesystem? Listed in mountinfo, or (if mountinfo can't be
/// read) on a different device than its parent folder.
pub fn is_mount_point(fs: &dyn Fs, p: &Path) -> bool {
    let canon = fs.canonicalize(p).unwrap_or_else(|| p.to_path_buf());
    if let Some(mounts) = fs.mounts() {
        return mounts.iter().any(|m| m.mount_point == canon);
    }
    match (fs.dev(&canon), canon.parent().map(|q| fs.dev(q))) {
        (Some(a), Some(Some(b))) => a != b,
        _ => false,
    }
}

/// Check a location: mounted if it must be, writable, and how much space it has.
pub fn check(fs: &dyn Fs, loc: &Location) -> Status {
    let mut st = Status {
        location: loc.clone(),
        usable: Ok(()),
        drive_missing: false,
        total: None,
        free: None,
        mount: None,
        device: None,
        rotational: None,
        usb: None,
        dev: None,
    };
    if let Some(m) = &loc.mount {
        st.drive_missing = !fs.is_dir(m) || !is_mount_point(fs, m);
        if !fs.is_dir(m) {
            st.usable = Err((
                format!(
                    "The storage drive for {} should be mounted at {}, but that folder doesn't exist",
                    label(loc.kind),
                    m.display()
                ),
                format!(
                    "Create the mount point (`sudo mkdir -p {0}`), plug the drive in and run `sudo mount {0}`. See docs/storage.md.",
                    m.display()
                ),
            ));
            return st;
        }
        if !is_mount_point(fs, m) {
            st.usable = Err((
                format!(
                    "The storage drive at {} isn't connected, so {} can't be used",
                    m.display(),
                    label(loc.kind)
                ),
                format!(
                    "Plug it in, then run `sudo mount {}`. Testlab won't write into the empty folder while the drive is missing.",
                    m.display()
                ),
            ));
            return st;
        }
    }
    let probe = existing_ancestor(fs, &loc.path);
    st.dev = fs.dev(&probe);
    if let Some((total, free)) = fs.statvfs(&probe) {
        st.total = Some(total);
        st.free = Some(free);
    }
    let canon = fs.canonicalize(&probe).unwrap_or(probe.clone());
    let mounts = fs.mounts().unwrap_or_default();
    if let Some(m) = fs::mount_for(&mounts, &canon) {
        let (device, rotational, usb) = fs::block_device(fs, m);
        st.device = device;
        st.rotational = rotational;
        st.usb = usb;
        st.mount = Some(m.clone());
    }
    if !fs.writable(&probe) {
        let what = if probe == loc.path {
            format!("{} isn't writable", loc.path.display())
        } else {
            format!(
                "{} doesn't exist and {} isn't writable, so it can't be created",
                loc.path.display(),
                probe.display()
            )
        };
        st.usable = Err((
            format!("{} can't be used: {what}", capitalize(label(loc.kind))),
            format!(
                "Make it writable by the user labd runs as (e.g. `sudo install -d -o labd -g labd {}`), and re-run `sudo deploy/install.sh` so the service may write there. `labctl doctor` checks this.",
                loc.path.display()
            ),
        ));
    }
    st
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

// ---------------------------------------------------- size estimates ---

/// Expected size of a finished golden image when nothing better is known.
/// A sysprepped Windows 11 24H2 golden takes about 14–20 GB on disk (its 64 GB disk is
/// mostly empty); the build VM's disk peaks a little higher than the golden itself.
pub fn golden_estimate(os: lab_core::OsFamily) -> u64 {
    match os {
        lab_core::OsFamily::Windows => 22 << 30,
        _ => 6 << 30,
    }
}

/// Space a golden build needs on the data disk: the build VM's disk, then the golden copy
/// of it, both at once (the copy is made before the build VM is deleted).
pub fn golden_build_need(expected_golden: u64) -> u64 {
    expected_golden.saturating_mul(2)
}

/// Space a new linked clone needs up front: its overlay starts small but grows with the
/// first boot (Windows specialize writes a few GB).
pub const CLONE_NEED_BYTES: u64 = 4 << 30;

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config::from_toml(
            r#"
data_dir = "/fast/tl"
library_dir = "/srv/labstore/library"
library_mount = "/srv/labstore"
archive_dir = "/srv/labstore/archive"
archive_mount = "/srv/labstore"
"#,
        )
        .unwrap()
    }

    fn base_fs() -> FakeFs {
        let fs = FakeFs::default();
        fs.mount("/", 1, "/dev/nvme0n1p2", "259:3", 900 << 30, 100 << 30);
        fs.mount("/fast", 2, "/dev/nvme2n1p1", "259:6", 230 << 30, 120 << 30);
        fs.dir("/fast/tl");
        fs.dir("/srv/labstore");
        fs.sys_block(
            "259:3",
            "/sys/devices/pci0000:00/nvme/nvme0/nvme0n1/nvme0n1p2",
            false,
        );
        fs.sys_block(
            "259:6",
            "/sys/devices/pci0000:00/nvme/nvme2/nvme2n1/nvme2n1p1",
            false,
        );
        fs.sys_block(
            "8:1",
            "/sys/devices/pci0000:00/usb1/1-10/host10/block/sda/sda1",
            true,
        );
        fs
    }

    #[test]
    fn missing_drive_is_unavailable_and_never_written() {
        let fs = Arc::new(base_fs());
        let s = Storage::new(&cfg(), fs.clone());
        let st = s.status(StorageKind::Archive);
        let (reason, hint) = st.usable.unwrap_err();
        assert_eq!(
            reason,
            "The storage drive at /srv/labstore isn't connected, so the archive can't be used"
        );
        assert!(hint.starts_with("Plug it in, then run `sudo mount /srv/labstore`."));
        let e = s.require(StorageKind::Archive).unwrap_err();
        assert_eq!(e.code(), "conflict");
        assert!(
            fs.created().is_empty(),
            "nothing was created: {:?}",
            fs.created()
        );
        // Data keeps working.
        assert!(s.status(StorageKind::Data).usable.is_ok());
        assert_eq!(
            s.require(StorageKind::Data).unwrap(),
            PathBuf::from("/fast/tl")
        );
        let api = s.report();
        let arch = api.iter().find(|l| l.kind == StorageKind::Archive).unwrap();
        assert!(!arch.available);
        assert_eq!(arch.free_bytes, None);
        assert_eq!(arch.required_mount.as_deref(), Some("/srv/labstore"));
    }

    #[test]
    fn mounted_usb_drive_is_available_and_detected() {
        let fs = Arc::new(base_fs());
        fs.mount(
            "/srv/labstore",
            9,
            "/dev/sda1",
            "8:1",
            4000 << 30,
            3900 << 30,
        );
        let s = Storage::new(&cfg(), fs.clone());
        let st = s.status(StorageKind::Library);
        assert!(st.usable.is_ok(), "{:?}", st.usable);
        assert_eq!(st.free, Some(3900 << 30));
        assert_eq!(st.device.as_deref(), Some("sda1"));
        assert_eq!(st.rotational, Some(true));
        assert_eq!(st.usb, Some(true));
        assert_eq!(
            s.require(StorageKind::Library).unwrap(),
            PathBuf::from("/srv/labstore/library")
        );
        assert_eq!(fs.created(), [PathBuf::from("/srv/labstore/library")]);
        let data = s.status(StorageKind::Data);
        assert_eq!(data.device.as_deref(), Some("nvme2n1p1"));
        assert_eq!((data.rotational, data.usb), (Some(false), Some(false)));
        let api = s.report();
        let lib = api.iter().find(|l| l.kind == StorageKind::Library).unwrap();
        assert_eq!(lib.same_disk_as, [StorageKind::Archive]);
    }

    #[test]
    fn mount_point_by_device_when_mountinfo_is_unreadable() {
        let fs = base_fs();
        fs.hide_mountinfo();
        assert!(!is_mount_point(&fs, Path::new("/srv/labstore")));
        fs.mount("/srv/labstore", 9, "/dev/sda1", "8:1", 1, 1);
        assert!(is_mount_point(&fs, Path::new("/srv/labstore")));
    }

    #[test]
    fn read_only_location_is_unavailable() {
        let fs = Arc::new(base_fs());
        fs.read_only("/fast/tl");
        let s = Storage::new(&Config::from_toml("data_dir = \"/fast/tl\"").unwrap(), fs);
        let (reason, hint) = s.status(StorageKind::Library).usable.unwrap_err();
        assert!(reason.contains("isn't writable"), "{reason}");
        assert!(hint.contains("deploy/install.sh"), "{hint}");
    }

    #[test]
    fn space_check_says_needed_free_and_where() {
        let fs = Arc::new(base_fs());
        let s = Storage::new(&Config::from_toml("data_dir = \"/fast/tl\"").unwrap(), fs);
        s.require_space(StorageKind::Data, 50 << 30, "the build")
            .unwrap();
        let e = s
            .require_space(StorageKind::Data, 130 << 30, "the Windows 11 base image")
            .unwrap_err();
        assert_eq!(e.code(), "capacity");
        let msg = e.to_string();
        assert!(
            msg.contains("the Windows 11 base image needs about 141.7 GB free on /fast/tl (Testlab's data folder), but only 128.8 GB is free there"),
            "{msg}"
        );
        assert!(
            e.hint().unwrap().contains("Free up at least 12.9 GB"),
            "{:?}",
            e.hint()
        );
        // The default library is inside the data folder: same disk, same answer.
        assert!(
            s.require_space(StorageKind::Library, 130 << 30, "x")
                .is_err()
        );
    }

    #[test]
    fn kind_of_picks_the_most_specific_location() {
        let s = Storage::new(
            &Config::from_toml("data_dir = \"/d\"").unwrap(),
            Arc::new(FakeFs::default()),
        );
        assert_eq!(
            s.kind_of(Path::new("/d/images/iso/x.iso")),
            Some(StorageKind::Library)
        );
        assert_eq!(
            s.kind_of(Path::new("/d/archive/m/disk")),
            Some(StorageKind::Archive)
        );
        assert_eq!(
            s.kind_of(Path::new("/d/machines/x")),
            Some(StorageKind::Data)
        );
        assert_eq!(s.kind_of(Path::new("/elsewhere")), None);
    }

    #[test]
    fn estimates() {
        assert_eq!(
            golden_build_need(golden_estimate(lab_core::OsFamily::Windows)),
            44 << 30
        );
    }

    #[test]
    fn inflight_reservations_prevent_concurrent_enospc_races() {
        let fs = Arc::new(base_fs());
        // `/fast/tl` has 120 GiB free; MARGIN_BYTES is 2 GiB -> 118 GiB usable.
        let s = Storage::new(&Config::from_toml("data_dir = \"/fast/tl\"").unwrap(), fs);
        let u1 = Uuid::new_v4();
        let u2 = Uuid::new_v4();

        s.reserve_space(u1, StorageKind::Data, 70 << 30, "upload 1", true)
            .unwrap();
        assert_eq!(s.reserved_bytes(StorageKind::Data), 70 << 30);
        // Same disk (default library is inside /fast/tl): 70 + 60 + 2 > 120 -> rejected!
        let err = s
            .reserve_space(u2, StorageKind::Library, 60 << 30, "upload 2", true)
            .unwrap_err();
        assert_eq!(err.code(), "capacity");
        // Smaller upload fits: 70 + 40 + 2 = 112 <= 120.
        s.reserve_space(u2, StorageKind::Library, 40 << 30, "upload 2", true)
            .unwrap();
        assert_eq!(s.reserved_bytes(StorageKind::Data), 110 << 30);

        s.release_reservation(u1);
        assert_eq!(s.reserved_bytes(StorageKind::Data), 40 << 30);
        s.require_space(StorageKind::Data, 70 << 30, "after release")
            .unwrap();
        s.release_reservation(u2);
        assert_eq!(s.reserved_bytes(StorageKind::Data), 0);
    }
}
