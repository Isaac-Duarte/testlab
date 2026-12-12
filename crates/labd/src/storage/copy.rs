//! Copy a folder tree like `rsync -aS` (for `migrate-storage`): regular files keep their
//! holes (sparse VM disks stay sparse), mode, owner (when run as root) and modification
//! time; symlinks are copied as symlinks; nothing outside the tree is followed. Then
//! [`verify_tree`] checks every file's size and SHA-256 against the original.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// One thing in a tree, relative to its root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Dir(PathBuf),
    File { rel: PathBuf, len: u64, alloc: u64 },
    Symlink { rel: PathBuf, target: PathBuf },
}

impl Entry {
    pub fn rel(&self) -> &Path {
        match self {
            Self::Dir(r) | Self::File { rel: r, .. } | Self::Symlink { rel: r, .. } => r,
        }
    }
}

/// Everything under `root` (parents before children), without following symlinks.
/// Only `filter(rel)` = true entries are kept (a skipped folder skips its contents).
pub fn walk(root: &Path, filter: &dyn Fn(&Path) -> bool) -> std::io::Result<Vec<Entry>> {
    let mut out = Vec::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let mut names: Vec<_> = std::fs::read_dir(root.join(&rel))?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(|e| e.file_name())
            .collect();
        names.sort();
        for name in names.into_iter().rev() {
            let r = rel.join(&name);
            if !filter(&r) {
                continue;
            }
            let full = root.join(&r);
            let meta = std::fs::symlink_metadata(&full)?;
            let ft = meta.file_type();
            if ft.is_dir() {
                out.push(Entry::Dir(r.clone()));
                stack.push(r);
            } else if ft.is_symlink() {
                out.push(Entry::Symlink {
                    target: std::fs::read_link(&full)?,
                    rel: r,
                });
            } else if ft.is_file() {
                out.push(Entry::File {
                    rel: r,
                    len: meta.len(),
                    alloc: meta.blocks().saturating_mul(512),
                });
            }
            // Sockets, FIFOs, devices: not Testlab's; skipped.
        }
    }
    // Parents before children.
    out.sort_by(|a, b| a.rel().cmp(b.rel()));
    Ok(out)
}

/// Bytes the files of a tree take on disk.
pub fn allocated(entries: &[Entry]) -> u64 {
    entries.iter().fold(0u64, |acc, e| {
        acc.saturating_add(match e {
            Entry::File { alloc, .. } => *alloc,
            _ => 4096,
        })
    })
}

fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

pub(crate) fn copy_meta(src: &std::fs::Metadata, dst: &Path) -> std::io::Result<()> {
    if is_root() {
        std::os::unix::fs::lchown(dst, Some(src.uid()), Some(src.gid()))?;
    }
    if !src.file_type().is_symlink() {
        std::fs::set_permissions(dst, std::fs::Permissions::from_mode(src.mode() & 0o7777))?;
    }
    Ok(())
}

/// Copy one regular file, data ranges only (holes stay holes).
pub fn copy_sparse(src: &Path, dst: &Path, progress: &mut dyn FnMut(u64)) -> std::io::Result<()> {
    let mut from = File::open(src)?;
    let len = from.metadata()?.len();
    let mut to = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dst)?;
    let mut buf = vec![0u8; 4 << 20];
    let mut pos = 0u64;
    while pos < len {
        let data = match rustix::fs::seek(&from, rustix::fs::SeekFrom::Data(pos)) {
            Ok(d) => d,
            // ENXIO: only a hole is left.
            Err(rustix::io::Errno::NXIO) => break,
            // No SEEK_DATA support: copy everything.
            Err(_) => pos,
        };
        let hole = rustix::fs::seek(&from, rustix::fs::SeekFrom::Hole(data)).unwrap_or(len);
        from.seek(SeekFrom::Start(data))?;
        to.seek(SeekFrom::Start(data))?;
        let mut left = hole.saturating_sub(data);
        while left > 0 {
            let want = buf.len().min(left as usize);
            let n = from.read(&mut buf[..want])?;
            if n == 0 {
                break;
            }
            to.write_all(&buf[..n])?;
            left -= n as u64;
            progress(n as u64);
        }
        pos = hole.max(data.saturating_add(1));
    }
    to.set_len(len)?;
    to.sync_all()?;
    let meta = std::fs::metadata(src)?;
    to.set_modified(meta.modified()?)?;
    drop(to);
    copy_meta(&meta, dst)
}

/// Copy `entries` (from [`walk`]) from `src` to `dst` (an empty or missing folder).
/// `progress(bytes copied so far)`.
pub fn copy_tree(
    src: &Path,
    dst: &Path,
    entries: &[Entry],
    progress: &mut dyn FnMut(u64),
) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    copy_meta(&std::fs::metadata(src)?, dst)?;
    let mut done = 0u64;
    for e in entries {
        let (from, to) = (src.join(e.rel()), dst.join(e.rel()));
        match e {
            Entry::Dir(_) => {
                std::fs::create_dir(&to)?;
                copy_meta(&std::fs::symlink_metadata(&from)?, &to)?;
            }
            Entry::Symlink { target, .. } => {
                std::os::unix::fs::symlink(target, &to)?;
                copy_meta(&std::fs::symlink_metadata(&from)?, &to)?;
            }
            Entry::File { .. } => {
                copy_sparse(&from, &to, &mut |n| {
                    done = done.saturating_add(n);
                    progress(done);
                })?;
            }
        }
    }
    // Folder times last (creating entries changed them).
    for e in entries.iter().rev() {
        if let Entry::Dir(rel) = e
            && let Ok(m) = std::fs::metadata(src.join(rel))
            && let Ok(t) = m.modified()
            && let Ok(d) = File::open(dst.join(rel))
        {
            let _ = d.set_modified(t);
        }
    }
    Ok(())
}

pub fn sha256(path: &Path, progress: &mut dyn FnMut(u64)) -> std::io::Result<String> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 4 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        progress(n as u64);
    }
    Ok(hex::encode(h.finalize()))
}

/// Check that `dst` holds the same `entries` as `src`: same kinds, sizes and (with
/// `checksums`) SHA-256. Returns the first difference.
pub fn verify_tree(
    src: &Path,
    dst: &Path,
    entries: &[Entry],
    checksums: bool,
    progress: &mut dyn FnMut(u64),
) -> Result<(), String> {
    for e in entries {
        let (a, b) = (src.join(e.rel()), dst.join(e.rel()));
        let mb = std::fs::symlink_metadata(&b)
            .map_err(|err| format!("{} is missing from the copy: {err}", b.display()))?;
        match e {
            Entry::Dir(_) if mb.is_dir() => {}
            Entry::Symlink { target, .. } if mb.file_type().is_symlink() => {
                let t = std::fs::read_link(&b).map_err(|err| err.to_string())?;
                if &t != target {
                    return Err(format!("{} points elsewhere in the copy", b.display()));
                }
            }
            Entry::File { len, .. } if mb.is_file() => {
                if mb.len() != *len {
                    return Err(format!(
                        "{} has {} bytes in the copy but {len} in the original",
                        b.display(),
                        mb.len()
                    ));
                }
                if checksums {
                    let x =
                        sha256(&a, &mut |_| {}).map_err(|err| format!("{}: {err}", a.display()))?;
                    let y = sha256(&b, &mut *progress)
                        .map_err(|err| format!("{}: {err}", b.display()))?;
                    if x != y {
                        return Err(format!(
                            "{} differs from the original (SHA-256)",
                            b.display()
                        ));
                    }
                }
            }
            _ => {
                return Err(format!(
                    "{} is a different kind of file in the copy",
                    b.display()
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_sparse_files_symlinks_and_modes() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        std::fs::create_dir_all(src.join("machines/tl-a")).unwrap();
        // A 64 MiB sparse file with data at both ends.
        {
            let mut f = File::create(src.join("machines/tl-a/disk0.qcow2")).unwrap();
            f.write_all(b"QFI\xfbhead").unwrap();
            f.seek(SeekFrom::Start(64 << 20)).unwrap();
            f.write_all(b"tail").unwrap();
        }
        std::fs::set_permissions(
            src.join("machines/tl-a/disk0.qcow2"),
            std::fs::Permissions::from_mode(0o444),
        )
        .unwrap();
        std::fs::write(src.join("labd.sqlite"), b"db").unwrap();
        std::os::unix::fs::symlink("labd.sqlite", src.join("link")).unwrap();
        let entries = walk(&src, &|_| true).unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|e| e.rel().to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            [
                "labd.sqlite",
                "link",
                "machines",
                "machines/tl-a",
                "machines/tl-a/disk0.qcow2"
            ]
        );
        let dst = t.path().join("dst");
        let mut copied = 0;
        copy_tree(&src, &dst, &entries, &mut |n| copied = n).unwrap();
        verify_tree(&src, &dst, &entries, true, &mut |_| {}).unwrap();
        let m = std::fs::metadata(dst.join("machines/tl-a/disk0.qcow2")).unwrap();
        assert_eq!(m.len(), (64 << 20) + 4);
        assert!(
            m.blocks() * 512 < 1 << 20,
            "still sparse: {} bytes",
            m.blocks() * 512
        );
        assert_eq!(m.mode() & 0o777, 0o444);
        assert!(copied < 1 << 20, "only data was copied: {copied}");
        assert_eq!(
            std::fs::read_link(dst.join("link")).unwrap(),
            PathBuf::from("labd.sqlite")
        );
        // A changed byte is caught.
        std::fs::set_permissions(
            dst.join("machines/tl-a/disk0.qcow2"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let mut f = OpenOptions::new()
            .write(true)
            .open(dst.join("machines/tl-a/disk0.qcow2"))
            .unwrap();
        f.write_all(b"X").unwrap();
        let e = verify_tree(&src, &dst, &entries, true, &mut |_| {}).unwrap_err();
        assert!(e.contains("differs"), "{e}");
    }

    #[test]
    fn filter_skips_whole_folders() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("archive/m")).unwrap();
        std::fs::write(t.path().join("archive/m/x"), b"x").unwrap();
        std::fs::write(t.path().join("keep"), b"x").unwrap();
        let e = walk(t.path(), &|r| r != Path::new("archive")).unwrap();
        assert_eq!(e.len(), 1);
    }

    #[test]
    fn copy_sparse_creates_destination_0600_before_writing_and_preserves_final_mode() {
        let t = tempfile::tempdir().unwrap();

        // 1. Sensitive 0600 file stays 0600 both in-flight and after completion.
        let secret_src = t.path().join("secret.key");
        let secret_dst = t.path().join("secret.key.copy");
        std::fs::write(&secret_src, b"top-secret-key-material").unwrap();
        std::fs::set_permissions(&secret_src, std::fs::Permissions::from_mode(0o600)).unwrap();

        let mut mid_secret_mode = None;
        copy_sparse(&secret_src, &secret_dst, &mut |_| {
            mid_secret_mode = Some(std::fs::metadata(&secret_dst).unwrap().mode() & 0o777);
        })
        .unwrap();
        assert_eq!(mid_secret_mode, Some(0o600));
        assert_eq!(
            std::fs::metadata(&secret_dst).unwrap().mode() & 0o777,
            0o600
        );

        // 2. A 0644 file is also created 0600 during copy, then promoted to 0644 by copy_meta.
        let pub_src = t.path().join("public.bin");
        let pub_dst = t.path().join("public.bin.copy");
        std::fs::write(&pub_src, b"public-payload").unwrap();
        std::fs::set_permissions(&pub_src, std::fs::Permissions::from_mode(0o644)).unwrap();

        let mut mid_pub_mode = None;
        copy_sparse(&pub_src, &pub_dst, &mut |_| {
            mid_pub_mode = Some(std::fs::metadata(&pub_dst).unwrap().mode() & 0o777);
        })
        .unwrap();
        assert_eq!(mid_pub_mode, Some(0o600));
        assert_eq!(std::fs::metadata(&pub_dst).unwrap().mode() & 0o777, 0o644);
    }

    #[test]
    fn allocated_saturates_without_overflow() {
        let entries = vec![
            Entry::File {
                rel: PathBuf::from("a"),
                len: 1,
                alloc: u64::MAX - 10,
            },
            Entry::File {
                rel: PathBuf::from("b"),
                len: 1,
                alloc: 100,
            },
            Entry::Dir(PathBuf::from("dir")),
        ];
        assert_eq!(allocated(&entries), u64::MAX);
    }
}
