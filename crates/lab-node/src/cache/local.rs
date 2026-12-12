//! Co-located `local_artifact_dir` cloning (reflink / safe hardlink / sparse copy),
//! streaming SHA-256 hashing, and cache filesystem helpers.

use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use lab_core::{LabError, LabResult};
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;

/// Strategy used to import a verified artifact from a co-located `local_artifact_dir`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalCloneMethod {
    /// Linux copy-on-write reflink via safe `rustix::fs::ioctl_ficlone`.
    Reflink,
    /// Same-UID, same-mount read-only hardlink (`std::fs::hard_link`).
    Hardlink,
    /// Hole-preserving sparse copy (`SEEK_DATA` / `SEEK_HOLE`).
    SparseCopy,
}

/// Locate a candidate file for `sha256` inside `local_artifact_dir`, strictly rejecting symlinks.
pub(super) fn find_local_artifact(
    local_dir: &Path,
    sha256: &str,
    ext: &str,
) -> LabResult<Option<PathBuf>> {
    let candidates = [
        local_dir.join("sha256").join(format!("{sha256}.{ext}")),
        local_dir.join(format!("{sha256}.{ext}")),
        local_dir.join("sha256").join(sha256),
        local_dir.join(sha256),
    ];
    for candidate in candidates {
        match std::fs::symlink_metadata(&candidate) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(LabError::invalid(
                        format!(
                            "Refusing symlink in local_artifact_dir: {}",
                            candidate.display()
                        ),
                        Some(
                            "Symlinks are strictly forbidden in local_artifact_dir and node caches.",
                        ),
                    ));
                }
                if meta.file_type().is_file() {
                    return Ok(Some(candidate));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(LabError::backend(
                    format!("Couldn't inspect {}: {e}", candidate.display()),
                    None,
                ));
            }
        }
    }
    Ok(None)
}

/// Open a regular file without following symlinks (`O_NOFOLLOW` on Unix) and validate via `fstat`.
fn open_regular_nofollow(src: &Path) -> LabResult<(File, std::fs::Metadata)> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        #[expect(
            clippy::cast_possible_wrap,
            reason = "POSIX O_NOFOLLOW flag bit fits cleanly in c_int on Unix targets"
        )]
        let nofollow = rustix::fs::OFlags::NOFOLLOW.bits() as i32;
        opts.custom_flags(nofollow);
    }
    #[cfg(not(unix))]
    {
        let meta = std::fs::symlink_metadata(src).map_err(|e| {
            LabError::backend(format!("Couldn't stat {}: {e}", src.display()), None)
        })?;
        if meta.file_type().is_symlink() {
            return Err(LabError::invalid(
                format!("Refusing symlink source {}", src.display()),
                Some("Symlinks are strictly forbidden in local_artifact_dir and node caches."),
            ));
        }
    }
    let file = opts.open(src).map_err(|e| {
        #[cfg(unix)]
        if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) {
            return LabError::invalid(
                format!("Refusing symlink source {}", src.display()),
                Some("Symlinks are strictly forbidden in local_artifact_dir and node caches."),
            );
        }
        LabError::backend(format!("Couldn't open {}: {e}", src.display()), None)
    })?;
    let meta = file
        .metadata()
        .map_err(|e| LabError::backend(format!("Couldn't fstat {}: {e}", src.display()), None))?;
    if !meta.file_type().is_file() {
        return Err(LabError::invalid(
            format!("Local artifact {} is not a regular file", src.display()),
            None,
        ));
    }
    Ok((file, meta))
}

/// Compute SHA-256 directly from an already-opened file descriptor starting at offset 0.
fn sha256_fd(
    file: &mut File,
    label: &Path,
    cancel: &CancellationToken,
) -> LabResult<(String, u64)> {
    use std::io::Seek as _;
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

    // 1. Preferred on Linux btrfs/XFS: safe rustix::fs::ioctl_ficlone on the opened O_NOFOLLOW fd,
    //    then verify SHA-256 on the isolated CoW copy before promoting.
    #[cfg(target_os = "linux")]
    {
        if try_ficlone_fd(&src_file, &part_path)? {
            let verify_res = (|| -> LabResult<()> {
                let (mut cloned, _) = open_regular_nofollow(&part_path)?;
                let (actual_sha, _) = sha256_fd(&mut cloned, &part_path, cancel)?;
                if actual_sha != expected {
                    return Err(LabError::invalid(
                        format!(
                            "Local artifact {} SHA-256 mismatch (expected {expected}, got {actual_sha})",
                            src.display()
                        ),
                        None,
                    ));
                }
                Ok(())
            })();
            if let Err(e) = verify_res {
                let _ = std::fs::remove_file(&part_path);
                return Err(e);
            }
            set_unix_mode(&part_path, 0o444)?;
            sync_and_rename(&part_path, dest)?;
            return Ok(LocalCloneMethod::Reflink);
        }
    }

    // 2. Same-UID + same-mount read-only hardlink (safe under Linux fs.protected_hardlinks=1).
    //    Verify (dev, ino), read-only ownership, and SHA-256 on the linked fd before promoting.
    #[cfg(unix)]
    {
        if can_safe_hardlink(&src_meta, parent) && std::fs::hard_link(src, &part_path).is_ok() {
            use std::os::unix::fs::MetadataExt as _;
            let verify_res = (|| -> LabResult<bool> {
                let (mut linked, linked_meta) = open_regular_nofollow(&part_path)?;
                if linked_meta.dev() != src_meta.dev()
                    || linked_meta.ino() != src_meta.ino()
                    || !can_safe_hardlink(&linked_meta, parent)
                {
                    return Ok(false);
                }
                let (actual_sha, _) = sha256_fd(&mut linked, &part_path, cancel)?;
                if actual_sha != expected {
                    return Err(LabError::invalid(
                        format!(
                            "Local artifact {} SHA-256 mismatch (expected {expected}, got {actual_sha})",
                            src.display()
                        ),
                        None,
                    ));
                }
                Ok(true)
            })();
            match verify_res {
                Ok(true) => {
                    if std::fs::rename(&part_path, dest).is_ok() {
                        return Ok(LocalCloneMethod::Hardlink);
                    }
                    let _ = std::fs::remove_file(&part_path);
                }
                Ok(false) => {
                    let _ = std::fs::remove_file(&part_path);
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&part_path);
                    return Err(e);
                }
            }
        }
    }

    // 3. Fallback: sparse SEEK_DATA/SEEK_HOLE copy from the already-opened O_NOFOLLOW fd,
    //    then verify SHA-256 on the isolated staged copy before promoting.
    let copy_and_verify = (|| -> LabResult<()> {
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
        let (actual_sha, _) = sha256_fd(&mut dest_file, &part_path, cancel)?;
        if actual_sha != expected {
            return Err(LabError::invalid(
                format!(
                    "Local artifact {} SHA-256 mismatch (expected {expected}, got {actual_sha})",
                    src.display()
                ),
                None,
            ));
        }
        Ok(())
    })();
    if let Err(e) = copy_and_verify {
        let _ = std::fs::remove_file(&part_path);
        return Err(e);
    }
    set_unix_mode(&part_path, 0o444)?;
    sync_and_rename(&part_path, dest)?;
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
        Err(
            rustix::io::Errno::OPNOTSUPP
            | rustix::io::Errno::XDEV
            | rustix::io::Errno::INVAL
            | rustix::io::Errno::PERM
            | rustix::io::Errno::TXTBSY,
        ) => {
            drop(dest_file);
            let _ = std::fs::remove_file(dest);
            Ok(false)
        }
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

/// Copy `src` to `dest` while preserving sparse holes using `SEEK_DATA` / `SEEK_HOLE`
/// (`rustix::fs::seek`), avoiding non-sparse full-zero writes on ext4 / cross-mount copies.
///
/// Strictly rejects symlink sources (`O_NOFOLLOW`) and errors on mid-copy source truncation.
pub fn copy_sparse(src: &Path, dest: &Path, cancel: &CancellationToken) -> LabResult<u64> {
    let (mut src_file, meta) = open_regular_nofollow(src)?;
    let total_len = meta.len();

    let mut dest_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(dest)
        .map_err(|e| LabError::backend(format!("Couldn't create {}: {e}", dest.display()), None))?;

    copy_sparse_fd(&mut src_file, &mut dest_file, total_len, cancel)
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

    #[cfg(unix)]
    {
        use std::io::Seek as _;

        let mut offset = 0u64;
        let mut buf = vec![0u8; 256 * 1024];

        while offset < total_len {
            if cancel.is_cancelled() {
                return Err(LabError::backend("Sparse copy cancelled", None));
            }
            let data_start = match rustix::fs::seek(&*src_file, rustix::fs::SeekFrom::Data(offset))
            {
                Ok(pos) => pos,
                Err(rustix::io::Errno::NXIO) => {
                    // Verify source was not truncated out from under us before treating the tail as a hole.
                    let current_len = src_file.metadata().map_or(0, |m| m.len());
                    if current_len < total_len {
                        return Err(LabError::invalid(
                            "Source file was truncated during sparse copy",
                            None,
                        ));
                    }
                    // Remainder of the file is a trailing sparse hole.
                    break;
                }
                Err(_) => {
                    // Filesystem doesn't support SEEK_DATA: fall back to chunked zero-skipping copy.
                    return copy_zero_skipping(src_file, dest_file, offset, total_len, cancel);
                }
            };
            if data_start >= total_len {
                break;
            }
            let hole_start =
                match rustix::fs::seek(&*src_file, rustix::fs::SeekFrom::Hole(data_start)) {
                    Ok(pos) => pos.min(total_len),
                    Err(_) => total_len,
                };

            src_file
                .seek(io::SeekFrom::Start(data_start))
                .map_err(|e| LabError::backend(format!("seek src failed: {e}"), None))?;
            dest_file
                .seek(io::SeekFrom::Start(data_start))
                .map_err(|e| LabError::backend(format!("seek dest failed: {e}"), None))?;

            let mut remaining = hole_start.saturating_sub(data_start);
            while remaining > 0 {
                if cancel.is_cancelled() {
                    return Err(LabError::backend("Sparse copy cancelled", None));
                }
                let to_read = (remaining as usize).min(buf.len());
                let n = src_file
                    .read(&mut buf[..to_read])
                    .map_err(|e| LabError::backend(format!("read src failed: {e}"), None))?;
                if n == 0 {
                    return Err(LabError::invalid(
                        "Source file was truncated during sparse copy",
                        None,
                    ));
                }
                dest_file
                    .write_all(&buf[..n])
                    .map_err(|e| LabError::backend(format!("write dest failed: {e}"), None))?;
                remaining = remaining.saturating_sub(n as u64);
            }
            offset = hole_start;
        }

        // Preserve exact logical size (including any trailing sparse hole).
        dest_file
            .set_len(total_len)
            .map_err(|e| LabError::backend(format!("set_len dest failed: {e}"), None))?;
        Ok(total_len)
    }

    #[cfg(not(unix))]
    {
        copy_zero_skipping(src_file, dest_file, 0, total_len, cancel)
    }
}

fn copy_zero_skipping(
    src_file: &mut File,
    dest_file: &mut File,
    start: u64,
    total_len: u64,
    cancel: &CancellationToken,
) -> LabResult<u64> {
    use std::io::Seek as _;

    src_file
        .seek(io::SeekFrom::Start(start))
        .map_err(|e| LabError::backend(format!("seek src failed: {e}"), None))?;
    dest_file
        .seek(io::SeekFrom::Start(start))
        .map_err(|e| LabError::backend(format!("seek dest failed: {e}"), None))?;

    let mut buf = vec![0u8; 64 * 1024];
    let mut pos = start;
    while pos < total_len {
        if cancel.is_cancelled() {
            return Err(LabError::backend("Sparse copy cancelled", None));
        }
        let n = src_file
            .read(&mut buf)
            .map_err(|e| LabError::backend(format!("read src failed: {e}"), None))?;
        if n == 0 {
            return Err(LabError::invalid(
                "Source file was truncated during sparse copy",
                None,
            ));
        }
        if buf[..n].iter().all(|&b| b == 0) {
            pos = pos.saturating_add(n as u64);
            dest_file
                .seek(io::SeekFrom::Start(pos))
                .map_err(|e| LabError::backend(format!("seek dest failed: {e}"), None))?;
        } else {
            dest_file
                .write_all(&buf[..n])
                .map_err(|e| LabError::backend(format!("write dest failed: {e}"), None))?;
            pos = pos.saturating_add(n as u64);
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
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        if cancel.is_cancelled() {
            return Err(LabError::backend("SHA-256 computation cancelled", None));
        }
        let n = file.read(&mut buf).map_err(|e| {
            LabError::backend(
                format!("Error reading {} for hashing: {e}", path.display()),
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

fn sync_and_rename(part: &Path, dest: &Path) -> LabResult<()> {
    let f = File::open(part).map_err(|e| {
        LabError::backend(
            format!("Couldn't open {} to fsync: {e}", part.display()),
            None,
        )
    })?;
    f.sync_all()
        .map_err(|e| LabError::backend(format!("Couldn't fsync {}: {e}", part.display()), None))?;
    drop(f);
    std::fs::rename(part, dest).map_err(|e| {
        let _ = std::fs::remove_file(part);
        LabError::backend(
            format!(
                "Couldn't promote {} to {}: {e}",
                part.display(),
                dest.display()
            ),
            None,
        )
    })
}

pub(super) fn part_path_for(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_os_string();
    s.push(".part");
    PathBuf::from(s)
}

pub(super) fn is_valid_cached_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

pub(super) fn touch_file_mtime(path: &Path) {
    let _ = File::open(path).and_then(|f| f.set_modified(SystemTime::now()));
}

#[cfg(unix)]
pub(super) fn set_unix_mode(path: &Path, mode: u32) -> LabResult<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(|e| {
        LabError::backend(
            format!("Couldn't set mode {mode:04o} on {}: {e}", path.display()),
            None,
        )
    })
}

#[cfg(not(unix))]
pub(super) fn set_unix_mode(_path: &Path, _mode: u32) -> LabResult<()> {
    Ok(())
}

/// Validate and normalize a 64-character lowercase hex SHA-256 digest.
pub fn normalize_sha256(raw: &str) -> LabResult<String> {
    let trimmed = raw.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(LabError::invalid(
            format!("Invalid SHA-256 digest {raw:?}"),
            Some("Expected a 64-character hexadecimal SHA-256 digest."),
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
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
