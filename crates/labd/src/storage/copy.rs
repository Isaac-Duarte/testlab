//! Sparse-preserving file copy and allocated directory size helpers for local artifact storage
//! and machine/golden-image archives.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Total bytes allocated on disk for all entries under `root`, without following symlinks.
pub(crate) fn allocated_dir_size(root: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(root.join(&rel)) else {
            continue;
        };
        for entry in entries.flatten() {
            let r = rel.join(entry.file_name());
            let full = root.join(&r);
            let Ok(meta) = std::fs::symlink_metadata(&full) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_dir() {
                total = total.saturating_add(4096);
                stack.push(r);
            } else if ft.is_symlink() {
                total = total.saturating_add(4096);
            } else if ft.is_file() {
                total = total.saturating_add(meta.blocks().saturating_mul(512));
            }
        }
    }
    total
}

fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

fn copy_meta(src: &std::fs::Metadata, dst: &Path) -> std::io::Result<()> {
    if is_root() {
        std::os::unix::fs::lchown(dst, Some(src.uid()), Some(src.gid()))?;
    }
    if !src.file_type().is_symlink() {
        std::fs::set_permissions(dst, std::fs::Permissions::from_mode(src.mode() & 0o7777))?;
    }
    Ok(())
}

/// Copy one regular file, data ranges only (holes stay holes).
pub(crate) fn copy_sparse(
    src: &Path,
    dst: &Path,
    progress: &mut dyn FnMut(u64),
) -> std::io::Result<()> {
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
