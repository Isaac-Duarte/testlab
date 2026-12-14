//! Local artifact cloning for post-build cache warming (reflink / safe hardlink / sparse copy),
//! streaming SHA-256 hashing, and cache filesystem helpers.

use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Seek as _, Write as _};
use std::path::Path;

use lab_core::{LabError, LabResult};
use lab_node_proto::fsutil::{
    TempPathGuard, open_regular_nofollow, part_path_for, set_unix_mode, sync_and_rename,
};
pub use lab_node_proto::normalize_sha256;
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;

/// Strategy used to install a verified local image into the worker artifact cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalCloneMethod {
    /// Linux copy-on-write reflink via safe `rustix::fs::ioctl_ficlone`.
    Reflink,
    /// Same-UID, same-mount read-only hardlink (`std::fs::hard_link`).
    Hardlink,
    /// Hole-preserving sparse copy.
    SparseCopy,
}

fn sha256_fd(
    file: &mut File,
    label: &Path,
    cancel: &CancellationToken,
) -> LabResult<(String, u64)> {
    file.seek(io::SeekFrom::Start(0)).map_err(|e| {
        LabError::backend(
            format!("Couldn't rewind {} for hashing: {e}", label.display()),
            None,
        )
    })?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        if cancel.is_cancelled() {
            return Err(LabError::backend("SHA-256 computation cancelled", None));
        }
        let n = file.read(&mut buf).map_err(|e| {
            LabError::backend(
                format!("Error reading {} for hashing: {e}", label.display()),
                None,
            )
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((hex::encode(hasher.finalize()), total))
}

fn verify_fd_sha256(
    file: &mut File,
    src_label: &Path,
    expected: &str,
    cancel: &CancellationToken,
) -> LabResult<()> {
    let (actual, _) = sha256_fd(file, src_label, cancel)?;
    if actual != expected {
        return Err(LabError::invalid(
            format!(
                "Local artifact {} SHA-256 mismatch (expected {expected}, got {actual})",
                src_label.display()
            ),
            None,
        ));
    }
    Ok(())
}

/// Verify SHA-256 of `src` and clone it into `dest` via `rustix::fs::ioctl_ficlone` ->
/// same-UID same-mount read-only hardlink -> hole-preserving [`copy_sparse`].
///
/// Opens `src` once with `O_NOFOLLOW` and verifies SHA-256 on the isolated staged copy (or
/// verified read-only hardlink fd) before promoting under the content-addressed destination key,
/// eliminating hash-then-clone TOCTOU symlink/truncation attacks.
pub fn clone_local_artifact(
    src: &Path,
    expected_sha256: &str,
    dest: &Path,
    cancel: &CancellationToken,
) -> LabResult<LocalCloneMethod> {
    let expected = normalize_sha256(expected_sha256)?;
    let (mut src_file, src_meta) = open_regular_nofollow(src)?;

    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| LabError::invalid("Cache destination has no parent dir", None))?;
    std::fs::create_dir_all(parent).map_err(|e| {
        LabError::backend(
            format!("Couldn't create cache directory {}: {e}", parent.display()),
            None,
        )
    })?;

    let part_path = part_path_for(dest);
    let _ = std::fs::remove_file(&part_path);
    let mut guard = TempPathGuard::single(part_path.clone());

    // 1. Preferred on Linux btrfs/XFS: safe rustix::fs::ioctl_ficlone on the opened O_NOFOLLOW fd.
    #[cfg(target_os = "linux")]
    if try_ficlone_fd(&src_file, &part_path)? {
        let (mut cloned, _) = open_regular_nofollow(&part_path)?;
        verify_fd_sha256(&mut cloned, src, &expected, cancel)?;
        set_unix_mode(&part_path, 0o444)?;
        sync_and_rename(&part_path, dest)?;
        guard.disarm();
        return Ok(LocalCloneMethod::Reflink);
    }

    // 2. Same-UID + same-mount read-only hardlink (safe under Linux fs.protected_hardlinks=1).
    #[cfg(unix)]
    if can_safe_hardlink(&src_meta, parent) && std::fs::hard_link(src, &part_path).is_ok() {
        use std::os::unix::fs::MetadataExt as _;
        let (mut linked, linked_meta) = open_regular_nofollow(&part_path)?;
        if linked_meta.dev() == src_meta.dev()
            && linked_meta.ino() == src_meta.ino()
            && can_safe_hardlink(&linked_meta, parent)
        {
            verify_fd_sha256(&mut linked, src, &expected, cancel)?;
            if std::fs::rename(&part_path, dest).is_ok() {
                guard.disarm();
                return Ok(LocalCloneMethod::Hardlink);
            }
        }
        let _ = std::fs::remove_file(&part_path);
    }

    // 3. Fallback: hole-preserving sparse copy from the already-opened O_NOFOLLOW fd.
    let mut dest_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(&part_path)
        .map_err(|e| {
            LabError::backend(
                format!("Couldn't create {}: {e}", part_path.display()),
                None,
            )
        })?;
    copy_sparse_fd(&mut src_file, &mut dest_file, src_meta.len(), cancel)?;
    verify_fd_sha256(&mut dest_file, src, &expected, cancel)?;
    drop(dest_file);
    set_unix_mode(&part_path, 0o444)?;
    sync_and_rename(&part_path, dest)?;
    guard.disarm();
    Ok(LocalCloneMethod::SparseCopy)
}

#[cfg(target_os = "linux")]
fn try_ficlone_fd(src_file: &File, dest: &Path) -> LabResult<bool> {
    let dest_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(dest)
        .map_err(|e| LabError::backend(format!("Couldn't create {}: {e}", dest.display()), None))?;

    match rustix::fs::ioctl_ficlone(&dest_file, src_file) {
        Ok(()) => Ok(true),
        Err(e) => {
            drop(dest_file);
            let _ = std::fs::remove_file(dest);
            tracing::debug!(error = %e, "ioctl_ficlone unavailable; falling back");
            Ok(false)
        }
    }
}

#[cfg(unix)]
fn can_safe_hardlink(src_meta: &std::fs::Metadata, dest_parent: &Path) -> bool {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let Ok(parent_meta) = std::fs::metadata(dest_parent) else {
        return false;
    };
    let my_uid = rustix::process::geteuid().as_raw();
    let is_readonly = (src_meta.permissions().mode() & 0o222) == 0;
    src_meta.uid() == my_uid && src_meta.dev() == parent_meta.dev() && is_readonly
}

/// Copy `src` to `dest` while preserving sparse holes by skipping zero-filled blocks.
///
/// Strictly rejects symlink sources (`O_NOFOLLOW`) and errors on mid-copy source truncation.
pub fn copy_sparse(src: &Path, dest: &Path, cancel: &CancellationToken) -> LabResult<u64> {
    let (mut src_file, meta) = open_regular_nofollow(src)?;
    let mut dest_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(dest)
        .map_err(|e| LabError::backend(format!("Couldn't create {}: {e}", dest.display()), None))?;
    copy_sparse_fd(&mut src_file, &mut dest_file, meta.len(), cancel)
}

fn copy_sparse_fd(
    src_file: &mut File,
    dest_file: &mut File,
    total_len: u64,
    cancel: &CancellationToken,
) -> LabResult<u64> {
    if total_len == 0 {
        return Ok(0);
    }
    src_file
        .seek(io::SeekFrom::Start(0))
        .map_err(|e| LabError::backend(format!("seek src failed: {e}"), None))?;
    dest_file
        .seek(io::SeekFrom::Start(0))
        .map_err(|e| LabError::backend(format!("seek dest failed: {e}"), None))?;

    let mut buf = vec![0u8; 64 * 1024];
    let mut pos = 0u64;
    while pos < total_len {
        if cancel.is_cancelled() {
            return Err(LabError::backend("Sparse copy cancelled", None));
        }
        let to_read = ((total_len - pos) as usize).min(buf.len());
        let n = src_file
            .read(&mut buf[..to_read])
            .map_err(|e| LabError::backend(format!("read src failed: {e}"), None))?;
        if n == 0 {
            return Err(LabError::invalid(
                "Source file was truncated during sparse copy",
                None,
            ));
        }
        pos = pos.saturating_add(n as u64);
        if buf[..n].iter().all(|&b| b == 0) {
            dest_file
                .seek(io::SeekFrom::Start(pos))
                .map_err(|e| LabError::backend(format!("seek dest failed: {e}"), None))?;
        } else {
            dest_file
                .write_all(&buf[..n])
                .map_err(|e| LabError::backend(format!("write dest failed: {e}"), None))?;
        }
    }
    dest_file
        .set_len(total_len)
        .map_err(|e| LabError::backend(format!("set_len dest failed: {e}"), None))?;
    Ok(total_len)
}

/// Compute lowercase hex SHA-256 and exact byte length of `path` (streaming, cancellable).
pub async fn sha256_file(path: &Path, cancel: &CancellationToken) -> LabResult<(String, u64)> {
    let path = path.to_path_buf();
    let cancel = cancel.clone();
    tokio::task::spawn_blocking(move || sha256_file_blocking(&path, &cancel))
        .await
        .map_err(|e| LabError::backend(format!("SHA-256 task panicked: {e}"), None))?
}

/// Blocking streaming SHA-256 computation over `path`.
pub fn sha256_file_blocking(path: &Path, cancel: &CancellationToken) -> LabResult<(String, u64)> {
    let mut file = File::open(path).map_err(|e| {
        LabError::backend(
            format!("Couldn't open {} for hashing: {e}", path.display()),
            None,
        )
    })?;
    sha256_fd(&mut file, path, cancel)
}

pub(super) fn is_valid_cached_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

pub(super) fn touch_file_mtime(path: &Path) {
    let _ = File::open(path).and_then(|f| f.set_modified(std::time::SystemTime::now()));
}

pub(super) fn sanitize_extension(raw: &str) -> LabResult<String> {
    let cleaned = raw.trim().trim_start_matches('.').to_ascii_lowercase();
    if cleaned.is_empty()
        || cleaned.len() > 16
        || !cleaned.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return Err(LabError::invalid(
            format!("Invalid artifact format extension {raw:?}"),
            Some("Expected an alphanumeric extension such as 'qcow2' or 'iso'."),
        ));
    }
    Ok(cleaned)
}
