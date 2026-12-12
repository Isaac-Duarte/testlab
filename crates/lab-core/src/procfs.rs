//! Pure `&str` parsers for Linux `/proc` files used by both `labd` and `labctl`.
//!
//! Every parser in this module operates strictly on in-memory text without performing I/O,
//! keeping host-inspection logic deterministic and straightforward to unit-test with
//! fixtures.

use std::path::{Path, PathBuf};

/// Memory totals parsed from Linux `/proc/meminfo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemInfo {
    /// Total usable physical RAM in KiB (`MemTotal`).
    pub total_kib: u64,
    /// Estimate of RAM available for starting new workloads in KiB (`MemAvailable`).
    pub available_kib: u64,
}

impl MemInfo {
    /// Total usable physical RAM in MiB (`total_kib / 1024`).
    pub fn total_mib(self) -> u64 {
        self.total_kib / 1024
    }

    /// Estimate of available RAM in MiB (`available_kib / 1024`).
    pub fn available_mib(self) -> u64 {
        self.available_kib / 1024
    }
}

/// Parse `MemTotal` and `MemAvailable` (in KiB) from `/proc/meminfo` text.
///
/// Returns `None` when either required field is missing or cannot be parsed as an integer.
pub fn parse_meminfo(text: &str) -> Option<MemInfo> {
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
            .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
    };
    Some(MemInfo {
        total_kib: field("MemTotal")?,
        available_kib: field("MemAvailable")?,
    })
}

/// One mounted filesystem entry from `/proc/self/mountinfo` or `/proc/mounts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    /// Target directory where the filesystem is mounted (with octal escapes decoded).
    pub mount_point: PathBuf,
    /// Device `"major:minor"` string from `/proc/self/mountinfo` (`0:N` for virtual/btrfs/zfs
    /// filesystems); empty when parsed from `/proc/mounts`.
    pub majmin: String,
    /// Filesystem type, e.g. `"ext4"`, `"btrfs"`, `"tmpfs"`.
    pub fstype: String,
    /// Mount source (with octal escapes decoded), e.g. `"/dev/sda1"` or `"tmpfs"`.
    pub source: String,
}

/// Decode the 3-digit octal escape sequences (`\040` = space, `\011` = tab, `\134` = `\`)
/// that Linux `/proc` mount tables emit for whitespace and control characters.
fn unescape_octal(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        // Restrict the leading octal digit to 0..=3 so the 3-digit value always fits in u8.
        if bytes[i] == b'\\'
            && let Some(&[d1, d2, d3]) = bytes.get(i + 1..i + 4)
            && (b'0'..=b'3').contains(&d1)
            && (b'0'..=b'7').contains(&d2)
            && (b'0'..=b'7').contains(&d3)
        {
            let v = (d1 - b'0') * 64 + (d2 - b'0') * 8 + (d3 - b'0');
            out.push(v);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse `/proc/self/mountinfo` text into [`MountEntry`] records.
///
/// Malformed lines (missing the `" - "` separator or required columns) are skipped.
pub fn parse_mountinfo(text: &str) -> Vec<MountEntry> {
    text.lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            let left_fields: Vec<&str> = left.split(' ').collect();
            if left_fields.len() < 6 {
                return None;
            }
            let right_fields: Vec<&str> = right.split(' ').collect();
            let raw_mount_point = *left_fields.get(4)?;
            let fstype = *right_fields.first()?;
            if raw_mount_point.is_empty() || fstype.is_empty() {
                return None;
            }
            Some(MountEntry {
                majmin: (*left_fields.get(2)?).to_owned(),
                mount_point: PathBuf::from(unescape_octal(raw_mount_point)),
                fstype: fstype.to_owned(),
                source: unescape_octal(right_fields.get(1).copied().unwrap_or("")),
            })
        })
        .collect()
}

/// Parse `/proc/mounts` (or `/etc/mtab`) text into [`MountEntry`] records.
///
/// Because `/proc/mounts` does not include device `major:minor` numbers, [`MountEntry::majmin`]
/// is left empty. Malformed lines with fewer than three whitespace-separated fields are skipped.
pub fn parse_mounts(text: &str) -> Vec<MountEntry> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let (Some(source), Some(mount_point), Some(fstype)) =
                (fields.next(), fields.next(), fields.next())
            else {
                return None;
            };
            Some(MountEntry {
                mount_point: PathBuf::from(unescape_octal(mount_point)),
                majmin: String::new(),
                fstype: fstype.to_owned(),
                source: unescape_octal(source),
            })
        })
        .collect()
}

/// Find the mount containing `path`: the matching entry with the deepest mount point.
///
/// Matching is component-wise (`Path::starts_with`), so `/srv/testlabx` does not match
/// `/srv/testlab`. When multiple mounts share the same mount point (stacked mounts), the
/// last entry in `mounts` wins because the kernel lists stacked mounts in mount order.
pub fn mount_for<'a>(mounts: &'a [MountEntry], path: &Path) -> Option<&'a MountEntry> {
    let mut best: Option<(&'a MountEntry, usize)> = None;
    for entry in mounts {
        if entry.mount_point.as_os_str().is_empty() {
            continue;
        }
        if path.starts_with(&entry.mount_point) {
            let depth = entry.mount_point.components().count();
            if best.is_none_or(|(_, best_depth)| depth >= best_depth) {
                best = Some((entry, depth));
            }
        }
    }
    best.map(|(entry, _)| entry)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_MOUNTINFO: &str = "\
66 1 259:3 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
101 66 259:6 / /srv/testlab rw,relatime shared:50 - ext4 /dev/nvme2n1p1 rw
120 66 8:1 / /srv/lab\\040store rw,relatime shared:60 - ext4 /dev/sda1 rw
130 66 0:45 / /home rw shared:70 - btrfs /dev/mapper/root rw,subvol=/home
140 66 8:2 / /srv/testlab rw,relatime - xfs /dev/nvme3n1p1 rw
";

    const SAMPLE_MOUNTS: &str = "\
proc /proc proc rw,nosuid 0 0
/dev/nvme0n1p2 / ext4 rw,relatime 0 0
/dev/nvme2n1p1 /srv/testlab ext4 rw,relatime 0 0
/dev/sdb1 /srv/testlab/my\\040disk xfs rw 0 0
/dev/sdc1 /srv/testlabx btrfs rw 0 0
";

    #[test]
    fn meminfo_parses_kib_and_mib() {
        let text = "MemTotal:       131072000 kB\nMemFree:  1 kB\nMemAvailable:   65536000 kB\n";
        let info = parse_meminfo(text).unwrap();
        assert_eq!(
            info,
            MemInfo {
                total_kib: 131_072_000,
                available_kib: 65_536_000,
            }
        );
        assert_eq!(info.total_mib(), 128_000);
        assert_eq!(info.available_mib(), 64_000);
    }

    #[test]
    fn meminfo_rejects_missing_or_invalid_fields() {
        assert_eq!(parse_meminfo(""), None);
        assert_eq!(parse_meminfo("MemTotal: 1024 kB\n"), None);
        assert_eq!(parse_meminfo("MemAvailable: 1024 kB\n"), None);
        assert_eq!(
            parse_meminfo("MemTotal: nope kB\nMemAvailable: 1024 kB\n"),
            None
        );
        // Key prefix must match up to ':'.
        assert_eq!(
            parse_meminfo("MemTotalExtra: 1024 kB\nMemAvailable: 512 kB\n"),
            None
        );
    }

    #[test]
    fn mountinfo_parses_escapes_and_skips_malformed_lines() {
        let input =
            format!("malformed line without separator\n1 2 - ext4 /dev/x\n{SAMPLE_MOUNTINFO}");
        let entries = parse_mountinfo(&input);
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[2].mount_point, PathBuf::from("/srv/lab store"));
        assert_eq!(entries[2].majmin, "8:1");
        assert_eq!(entries[2].source, "/dev/sda1");
        assert_eq!(entries[3].fstype, "btrfs");
        assert_eq!(entries[3].majmin, "0:45");
    }

    #[test]
    fn mount_for_prefers_deepest_and_stacked_top_mount() {
        let entries = parse_mountinfo(SAMPLE_MOUNTINFO);
        let at = |p: &str| mount_for(&entries, Path::new(p)).unwrap();

        // Stacked mount on /srv/testlab: later xfs entry wins over earlier ext4 entry.
        let stacked = at("/srv/testlab/testlab-data/machines");
        assert_eq!(stacked.mount_point, PathBuf::from("/srv/testlab"));
        assert_eq!(stacked.fstype, "xfs");
        assert_eq!(stacked.source, "/dev/nvme3n1p1");

        // Component-wise match: /srv/testlabx falls back to /.
        assert_eq!(at("/srv/testlabx").mount_point, PathBuf::from("/"));
        assert_eq!(
            at("/srv/lab store/archive").mount_point,
            PathBuf::from("/srv/lab store")
        );
        assert!(mount_for(&[], Path::new("/")).is_none());
    }

    #[test]
    fn parse_mounts_handles_proc_mounts_format() {
        let entries = parse_mounts(SAMPLE_MOUNTS);
        assert_eq!(entries.len(), 5);

        let m = mount_for(&entries, Path::new("/srv/testlab/testlab-data")).unwrap();
        assert_eq!(m.mount_point, PathBuf::from("/srv/testlab"));
        assert_eq!(m.fstype, "ext4");
        assert_eq!(m.source, "/dev/nvme2n1p1");
        assert_eq!(m.majmin, "");

        let m = mount_for(&entries, Path::new("/srv/testlabx/a")).unwrap();
        assert_eq!(m.fstype, "btrfs");

        let m = mount_for(&entries, Path::new("/srv/testlab/my disk/vm")).unwrap();
        assert_eq!(m.fstype, "xfs");
        assert_eq!(m.mount_point, PathBuf::from("/srv/testlab/my disk"));

        let m = mount_for(&entries, Path::new("/home/x")).unwrap();
        assert_eq!(m.mount_point, PathBuf::from("/"));
    }

    #[test]
    fn octal_unescape_handles_edge_cases() {
        assert_eq!(unescape_octal(r"/a\040b\011c\134d"), "/a b\tc\\d");
        // Out-of-range octal (> 0o377) and truncated escapes stay literal without panicking.
        assert_eq!(unescape_octal(r"/bad\777/tail\04"), r"/bad\777/tail\04");
        assert_eq!(unescape_octal(r"/notoct\089"), r"/notoct\089");
    }

    #[test]
    fn mountinfo_rejects_empty_fields_and_mount_for_ignores_empty_mount_point() {
        let bad = "1 2 3:4 / /mnt - \n1 2 3:4 /  rw - ext4 /dev/x\n1 2 3:4 / /mnt - ext4 /dev/x\n";
        assert!(parse_mountinfo(bad).is_empty());

        let entries = vec![MountEntry {
            mount_point: PathBuf::new(),
            majmin: String::new(),
            fstype: "ext4".into(),
            source: "/dev/sda1".into(),
        }];
        assert_eq!(mount_for(&entries, Path::new("/any/path")), None);
    }
}
