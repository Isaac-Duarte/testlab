//! The filesystem as storage checks see it ([`Fs`]): the real one ([`RealFs`]) and a fake
//! for tests ([`FakeFs`]). Plus the pure bits: parsing `/proc/self/mountinfo`, finding the
//! mount a path is on, and reading `/sys/block` for "is it a spinning disk / on USB".

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// One line of `/proc/self/mountinfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    pub mount_point: PathBuf,
    /// "major:minor" of the filesystem's device (`0:N` for btrfs/zfs/tmpfs).
    pub majmin: String,
    pub fstype: String,
    /// e.g. "/dev/sda1"
    pub source: String,
}

pub trait Fs: Send + Sync {
    fn is_dir(&self, p: &Path) -> bool;
    fn exists(&self, p: &Path) -> bool;
    /// `st_dev` of `p`.
    fn dev(&self, p: &Path) -> Option<u64>;
    /// `(total, free for unprivileged users)` bytes of the filesystem holding `p`.
    fn statvfs(&self, p: &Path) -> Option<(u64, u64)>;
    /// Can this process create files in `p` (also false on a read-only mount)?
    fn writable(&self, p: &Path) -> bool;
    fn canonicalize(&self, p: &Path) -> Option<PathBuf>;
    /// `/proc/self/mountinfo`, parsed; None if it can't be read.
    fn mounts(&self) -> Option<Vec<MountEntry>>;
    fn read_to_string(&self, p: &Path) -> Option<String>;
    fn read_dir_names(&self, p: &Path) -> Vec<String>;
    fn create_dir_all(&self, p: &Path) -> std::io::Result<()>;
}

/// The real host.
pub struct RealFs;

impl Fs for RealFs {
    fn is_dir(&self, p: &Path) -> bool {
        p.is_dir()
    }
    fn exists(&self, p: &Path) -> bool {
        p.exists()
    }
    fn dev(&self, p: &Path) -> Option<u64> {
        std::fs::metadata(p).ok().map(|m| m.dev())
    }
    fn statvfs(&self, p: &Path) -> Option<(u64, u64)> {
        let st = rustix::fs::statvfs(p).ok()?;
        Some((st.f_blocks * st.f_frsize, st.f_bavail * st.f_frsize))
    }
    fn writable(&self, p: &Path) -> bool {
        rustix::fs::access(
            p,
            rustix::fs::Access::WRITE_OK | rustix::fs::Access::EXEC_OK,
        )
        .is_ok()
    }
    fn canonicalize(&self, p: &Path) -> Option<PathBuf> {
        std::fs::canonicalize(p).ok()
    }
    fn mounts(&self) -> Option<Vec<MountEntry>> {
        std::fs::read_to_string("/proc/self/mountinfo")
            .ok()
            .map(|t| parse_mountinfo(&t))
    }
    fn read_to_string(&self, p: &Path) -> Option<String> {
        std::fs::read_to_string(p).ok()
    }
    fn read_dir_names(&self, p: &Path) -> Vec<String> {
        std::fs::read_dir(p)
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }
    fn create_dir_all(&self, p: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(p)
    }
}

/// Undo mountinfo's octal escapes (`\040` = space).
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0');
            out.push(v);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse `/proc/self/mountinfo`.
pub fn parse_mountinfo(text: &str) -> Vec<MountEntry> {
    text.lines()
        .filter_map(|l| {
            let (left, right) = l.split_once(" - ")?;
            let f: Vec<&str> = left.split(' ').collect();
            let r: Vec<&str> = right.split(' ').collect();
            Some(MountEntry {
                majmin: f.get(2)?.to_string(),
                mount_point: PathBuf::from(unescape(f.get(4)?)),
                fstype: r.first()?.to_string(),
                source: unescape(r.get(1).copied().unwrap_or("")),
            })
        })
        .collect()
}

/// The mount `path` (canonical) is on: the longest mount point containing it (the last one
/// listed wins for stacked mounts).
pub fn mount_for(mounts: &[MountEntry], path: &Path) -> Option<MountEntry> {
    let mut best: Option<&MountEntry> = None;
    for m in mounts {
        if path.starts_with(&m.mount_point)
            && best.is_none_or(|b| {
                m.mount_point.components().count() >= b.mount_point.components().count()
            })
        {
            best = Some(m);
        }
    }
    best.cloned()
}

/// `(device name, rotational, on USB)` of a mount, from `/sys/dev/block/<maj:min>` (or the
/// source device for btrfs and friends), following device-mapper/RAID to the first disk.
pub fn block_device(fs: &dyn Fs, m: &MountEntry) -> (Option<String>, Option<bool>, Option<bool>) {
    let mut dir = fs.canonicalize(&Path::new("/sys/dev/block").join(&m.majmin));
    if dir.is_none() && m.source.starts_with("/dev/") {
        dir = fs
            .canonicalize(Path::new(&m.source))
            .and_then(|d| d.file_name().map(|n| n.to_owned()))
            .and_then(|n| fs.canonicalize(&Path::new("/sys/class/block").join(n)));
    }
    let Some(dir) = dir else {
        return (None, None, None);
    };
    let name = dir.file_name().map(|n| n.to_string_lossy().into_owned());
    let (rot, usb) = disk_facts(fs, &dir, 0);
    (name, rot, usb)
}

fn disk_facts(fs: &dyn Fs, dir: &Path, depth: u8) -> (Option<bool>, Option<bool>) {
    let disk = if fs.exists(&dir.join("partition")) {
        dir.parent().unwrap_or(dir).to_path_buf()
    } else {
        dir.to_path_buf()
    };
    if depth < 4
        && let Some(slave) = fs.read_dir_names(&disk.join("slaves")).into_iter().min()
        && let Some(sd) = fs.canonicalize(&Path::new("/sys/class/block").join(slave))
    {
        return disk_facts(fs, &sd, depth + 1);
    }
    let rot = fs
        .read_to_string(&disk.join("queue").join("rotational"))
        .map(|s| s.trim() == "1");
    let usb = dir.to_string_lossy().contains("/usb");
    (rot, Some(usb))
}

/// An in-memory filesystem for tests: folders, mounts (each its own device with fixed
/// size/free), read-only folders and `/sys/block` entries. Records what was created.
#[derive(Default)]
pub struct FakeFs {
    s: Mutex<FakeState>,
}

#[derive(Default)]
struct FakeState {
    dirs: BTreeSet<PathBuf>,
    /// mount point → (entry, dev, total, free)
    mounts: BTreeMap<PathBuf, (MountEntry, u64, u64, u64)>,
    read_only: BTreeSet<PathBuf>,
    created: Vec<PathBuf>,
    hide_mountinfo: bool,
    /// canonical path → target (symlinks such as /sys/dev/block/8:1)
    links: BTreeMap<PathBuf, PathBuf>,
    files: BTreeMap<PathBuf, String>,
}

impl FakeFs {
    fn add_dir(s: &mut FakeState, p: &Path) {
        for a in p.ancestors() {
            s.dirs.insert(a.to_path_buf());
        }
    }

    /// A folder (and its parents).
    pub fn dir(&self, p: &str) {
        Self::add_dir(&mut self.s.lock().unwrap(), Path::new(p));
    }

    /// Mount a filesystem at `p` (device `dev`, `/dev/...` source, "maj:min").
    pub fn mount(&self, p: &str, dev: u64, source: &str, majmin: &str, total: u64, free: u64) {
        let mut s = self.s.lock().unwrap();
        Self::add_dir(&mut s, Path::new(p));
        s.mounts.insert(
            PathBuf::from(p),
            (
                MountEntry {
                    mount_point: p.into(),
                    majmin: majmin.into(),
                    fstype: "ext4".into(),
                    source: source.into(),
                },
                dev,
                total,
                free,
            ),
        );
    }

    pub fn set_free(&self, mount_point: &str, free: u64) {
        if let Some(m) = self
            .s
            .lock()
            .unwrap()
            .mounts
            .get_mut(Path::new(mount_point))
        {
            m.3 = free;
        }
    }

    pub fn read_only(&self, p: &str) {
        self.s.lock().unwrap().read_only.insert(p.into());
    }

    pub fn hide_mountinfo(&self) {
        self.s.lock().unwrap().hide_mountinfo = true;
    }

    /// `/sys/dev/block/<majmin>` → `sysfs_path`; a partition if its parent folder's name
    /// starts its own name (sda/sda1, nvme0n1/nvme0n1p2).
    pub fn sys_block(&self, majmin: &str, sysfs_path: &str, rotational: bool) {
        let mut s = self.s.lock().unwrap();
        let p = PathBuf::from(sysfs_path);
        s.links
            .insert(Path::new("/sys/dev/block").join(majmin), p.clone());
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        let parent = p.parent().unwrap().to_path_buf();
        let pname = parent.file_name().unwrap().to_string_lossy().into_owned();
        let disk = if name.starts_with(&pname) && name != pname {
            s.files.insert(p.join("partition"), "1".into());
            parent
        } else {
            p.clone()
        };
        s.files.insert(
            disk.join("queue").join("rotational"),
            if rotational { "1\n" } else { "0\n" }.into(),
        );
    }

    /// Folders created through [`Fs::create_dir_all`].
    pub fn created(&self) -> Vec<PathBuf> {
        self.s.lock().unwrap().created.clone()
    }

    fn mount_of(s: &FakeState, p: &Path) -> Option<(MountEntry, u64, u64, u64)> {
        s.mounts
            .iter()
            .filter(|(mp, _)| p.starts_with(mp))
            .max_by_key(|(mp, _)| mp.components().count())
            .map(|(_, v)| v.clone())
    }
}

impl Fs for FakeFs {
    fn is_dir(&self, p: &Path) -> bool {
        self.s.lock().unwrap().dirs.contains(p)
    }
    fn exists(&self, p: &Path) -> bool {
        let s = self.s.lock().unwrap();
        s.dirs.contains(p) || s.files.contains_key(p) || s.links.contains_key(p)
    }
    fn dev(&self, p: &Path) -> Option<u64> {
        let s = self.s.lock().unwrap();
        s.dirs
            .contains(p)
            .then(|| Self::mount_of(&s, p).map(|m| m.1))
            .flatten()
    }
    fn statvfs(&self, p: &Path) -> Option<(u64, u64)> {
        Self::mount_of(&self.s.lock().unwrap(), p).map(|m| (m.2, m.3))
    }
    fn writable(&self, p: &Path) -> bool {
        let s = self.s.lock().unwrap();
        s.dirs.contains(p) && !p.ancestors().any(|a| s.read_only.contains(a))
    }
    fn canonicalize(&self, p: &Path) -> Option<PathBuf> {
        let s = self.s.lock().unwrap();
        if let Some(t) = s.links.get(p) {
            return Some(t.clone());
        }
        (s.dirs.contains(p) || s.files.contains_key(p)).then(|| p.to_path_buf())
    }
    fn mounts(&self) -> Option<Vec<MountEntry>> {
        let s = self.s.lock().unwrap();
        (!s.hide_mountinfo).then(|| s.mounts.values().map(|m| m.0.clone()).collect())
    }
    fn read_to_string(&self, p: &Path) -> Option<String> {
        self.s.lock().unwrap().files.get(p).cloned()
    }
    fn read_dir_names(&self, _p: &Path) -> Vec<String> {
        vec![]
    }
    fn create_dir_all(&self, p: &Path) -> std::io::Result<()> {
        if !self.writable(&super::existing_ancestor(self, p)) {
            return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        }
        let mut s = self.s.lock().unwrap();
        if !s.dirs.contains(p) {
            s.created.push(p.to_path_buf());
            Self::add_dir(&mut s, p);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOUNTINFO: &str = "\
66 1 259:3 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
101 66 259:6 / /srv/controlup rw,relatime shared:50 - ext4 /dev/nvme2n1p1 rw
120 66 8:1 / /srv/lab\\040store rw,relatime shared:60 - ext4 /dev/sda1 rw
130 66 0:45 / /home rw shared:70 - btrfs /dev/mapper/root rw,subvol=/home
";

    #[test]
    fn parses_mountinfo_with_escapes() {
        let m = parse_mountinfo(MOUNTINFO);
        assert_eq!(m.len(), 4);
        assert_eq!(m[2].mount_point, PathBuf::from("/srv/lab store"));
        assert_eq!(m[2].majmin, "8:1");
        assert_eq!(m[2].source, "/dev/sda1");
        assert_eq!(m[3].fstype, "btrfs");
    }

    #[test]
    fn finds_the_most_specific_mount() {
        let m = parse_mountinfo(MOUNTINFO);
        let f = |p: &str| mount_for(&m, Path::new(p)).unwrap().mount_point;
        assert_eq!(
            f("/srv/controlup/testlab-data/machines"),
            PathBuf::from("/srv/controlup")
        );
        assert_eq!(f("/srv/controlupx"), PathBuf::from("/"));
        assert_eq!(f("/srv/lab store/archive"), PathBuf::from("/srv/lab store"));
    }

    #[test]
    fn real_fs_reports_this_host() {
        let fs = RealFs;
        let m = fs.mounts().unwrap();
        let root = mount_for(&m, Path::new("/")).unwrap();
        assert_eq!(root.mount_point, PathBuf::from("/"));
        assert!(fs.statvfs(Path::new("/")).unwrap().0 > 0);
        // Whatever the root disk is, this must not panic.
        let _ = block_device(&fs, &root);
    }
}
