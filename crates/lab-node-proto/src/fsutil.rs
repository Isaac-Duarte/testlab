//! Shared worker filesystem utilities for `lab-node-worker`, `lab-node-bin`, `lab-libvirt`, and
//! `lab-tart`.
//!
//! Centralizes ancestor-walking `rustix::fs::statvfs` disk-space probes, private `0700`/`0600`
//! directory and file creation with symlink/UID verification, `O_NOFOLLOW` regular-file opening,
//! Unix permission helpers, safe `.part` sibling path generation, and `fsync` + atomic rename
//! promotion.

use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use lab_core::{LabError, LabResult};
use uuid::Uuid;

const GIB_BYTES: u128 = 1024 * 1024 * 1024;
const STAT_BLOCK_BYTES: u64 = 512;

/// Filesystem capacity snapshot returned by [`probe_disk_space`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskSpace {
    /// Total filesystem capacity in bytes.
    pub total_bytes: u64,
    /// Available space for unprivileged processes in bytes (`f_bavail * block_size`).
    pub available_bytes: u64,
    /// Existing path (either the requested path or its nearest existing ancestor) that was probed.
    pub probed_path: PathBuf,
}

impl DiskSpace {
    /// Total filesystem capacity rounded down to whole GiB.
    pub const fn total_gib(&self) -> u64 {
        self.total_bytes / (1024 * 1024 * 1024)
    }

    /// Available filesystem space rounded down to whole GiB.
    pub const fn available_gib(&self) -> u64 {
        self.available_bytes / (1024 * 1024 * 1024)
    }
}

/// Probe `(total_bytes, available_bytes, probed_path)` on the filesystem backing `path` via
/// `rustix::fs::statvfs`.
///
/// Walks up ancestor directories only on `ENOENT` so nonexistent target paths probe the volume
/// they will be created on without silently masking `EACCES` or other errors on mounted volumes.
/// Relative nonexistent paths (e.g. `Path::new("nonexistent")`) fall back to `"."` rather than
/// failing on an empty parent path or probing `"/"`.
pub fn probe_disk_space(path: &Path) -> std::io::Result<DiskSpace> {
    let mut cur: Option<&Path> = Some(path);
    while let Some(p) = cur {
        match rustix::fs::statvfs(p) {
            Ok(st) => {
                let block_size = if st.f_frsize > 0 {
                    u128::from(st.f_frsize)
                } else {
                    u128::from(st.f_bsize)
                };
                let total = u128::from(st.f_blocks).saturating_mul(block_size);
                let available = u128::from(st.f_bavail).saturating_mul(block_size);
                return Ok(DiskSpace {
                    total_bytes: u64::try_from(total).unwrap_or(u64::MAX),
                    available_bytes: u64::try_from(available).unwrap_or(u64::MAX),
                    probed_path: p.to_path_buf(),
                });
            }
            Err(rustix::io::Errno::NOENT) => {
                cur = next_statvfs_ancestor(p);
            }
            Err(errno) => return Err(std::io::Error::from(errno)),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("couldn't stat {}", path.display()),
    ))
}

fn next_statvfs_ancestor(p: &Path) -> Option<&Path> {
    let parent = p.parent()?;
    if parent.as_os_str().is_empty() {
        if p.is_relative() && p != Path::new(".") {
            return Some(Path::new("."));
        }
        return None;
    }
    Some(parent)
}

/// Probe `(total_gib, free_gib)` on the filesystem backing `path` via `rustix::fs::statvfs`.
///
/// Uses `u128` byte math before dividing by `1 GiB` so filesystems larger than `u64::MAX` bytes
/// still report accurate GiB values.
pub fn probe_disk_gib(path: &Path) -> Option<(u64, u64)> {
    let mut cur: Option<&Path> = Some(path);
    while let Some(p) = cur {
        match rustix::fs::statvfs(p) {
            Ok(st) => {
                let block_size = if st.f_frsize > 0 {
                    u128::from(st.f_frsize)
                } else {
                    u128::from(st.f_bsize)
                };
                let total_gib =
                    u64::try_from(u128::from(st.f_blocks).saturating_mul(block_size) / GIB_BYTES)
                        .unwrap_or(u64::MAX);
                let free_gib =
                    u64::try_from(u128::from(st.f_bavail).saturating_mul(block_size) / GIB_BYTES)
                        .unwrap_or(u64::MAX);
                return Some((total_gib, free_gib));
            }
            Err(rustix::io::Errno::NOENT) => {
                cur = next_statvfs_ancestor(p);
            }
            Err(_) => return None,
        }
    }
    None
}

/// Ensure `path` exists as a real directory (never a symlink) owned by the current user and
/// restricted to mode `0700` on Unix.
pub async fn ensure_private_dir(path: &Path) -> LabResult<()> {
    tokio::fs::create_dir_all(path).await.map_err(|e| {
        LabError::backend(
            format!("Couldn't create private directory {}: {e}", path.display()),
            None,
        )
    })?;
    let meta = tokio::fs::symlink_metadata(path).await.map_err(|e| {
        LabError::backend(
            format!("Couldn't stat private directory {}: {e}", path.display()),
            None,
        )
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(LabError::invalid(
            format!(
                "Refusing non-directory or symlink private dir {}",
                path.display()
            ),
            None,
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let my_uid = rustix::process::geteuid().as_raw();
        if meta.uid() != my_uid {
            return Err(LabError::forbidden(
                format!(
                    "Private directory {} is not owned by current user (uid {my_uid})",
                    path.display()
                ),
                None,
            ));
        }
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .await
            .map_err(|e| {
                LabError::backend(
                    format!(
                        "Couldn't set 0700 permissions on private directory {}: {e}",
                        path.display()
                    ),
                    None,
                )
            })?;
    }
    Ok(())
}

/// Atomically create a brand-new file at `path` (`O_CREAT | O_EXCL`) with mode `0600` on Unix.
pub async fn create_private_file(path: &Path) -> LabResult<tokio::fs::File> {
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    opts.open(path).await.map_err(|e| {
        LabError::backend(
            format!("Couldn't create private file {}: {e}", path.display()),
            None,
        )
    })
}

/// Open an existing regular file for reading without following symlinks (`O_NOFOLLOW` on Unix)
/// and verify `fstat().is_file()`.
///
/// Mitigates symlink-swap / guest-to-host VirtioFS TOCTOU attacks by
/// refusing symlinks and non-regular files (directories, FIFOs, device nodes) with
/// [`LabError::forbidden`].
pub fn open_regular_nofollow(path: &Path) -> LabResult<(File, std::fs::Metadata)> {
    let mut opts = std::fs::OpenOptions::new();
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
        let meta = std::fs::symlink_metadata(path).map_err(|e| {
            LabError::backend(format!("Couldn't stat {}: {e}", path.display()), None)
        })?;
        if meta.file_type().is_symlink() {
            return Err(LabError::forbidden(
                format!("Refusing symlink {}", path.display()),
                Some("Symlinks are strictly forbidden here."),
            ));
        }
    }
    let file = opts.open(path).map_err(|e| {
        #[cfg(unix)]
        if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) {
            return LabError::forbidden(
                format!("Refusing symlink {}", path.display()),
                Some("Symlinks are strictly forbidden here."),
            );
        }
        LabError::backend(format!("Couldn't open {}: {e}", path.display()), None)
    })?;
    let meta = file
        .metadata()
        .map_err(|e| LabError::backend(format!("Couldn't fstat {}: {e}", path.display()), None))?;
    if !meta.file_type().is_file() {
        return Err(LabError::forbidden(
            format!("Refusing non-regular file {}", path.display()),
            None,
        ));
    }
    Ok((file, meta))
}

/// Set POSIX permissions `mode` on `path` synchronously (intended for blocking threads).
#[cfg(unix)]
pub fn set_unix_mode(path: &Path, mode: u32) -> LabResult<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(|e| {
        LabError::backend(
            format!("Couldn't set mode {mode:04o} on {}: {e}", path.display()),
            None,
        )
    })
}

/// Set POSIX permissions `mode` on `path` synchronously (no-op on non-Unix targets).
#[cfg(not(unix))]
pub fn set_unix_mode(_path: &Path, _mode: u32) -> LabResult<()> {
    Ok(())
}

/// Set POSIX permissions `mode` on `path` asynchronously without blocking Tokio worker threads.
#[cfg(unix)]
pub async fn set_unix_mode_async(path: &Path, mode: u32) -> LabResult<()> {
    use std::os::unix::fs::PermissionsExt as _;
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .await
        .map_err(|e| {
            LabError::backend(
                format!("Couldn't set mode {mode:04o} on {}: {e}", path.display()),
                None,
            )
        })
}

/// Set POSIX permissions `mode` on `path` asynchronously (no-op on non-Unix targets).
#[cfg(not(unix))]
pub async fn set_unix_mode_async(_path: &Path, _mode: u32) -> LabResult<()> {
    Ok(())
}

/// Build the sibling `.part` staging path for `dest` by appending `".part"` to its full OS string.
///
/// Unlike [`Path::with_extension`], this never collides with files that lack an extension or
/// already end in `.part`.
pub fn part_path_for(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_os_string();
    s.push(".part");
    PathBuf::from(s)
}

/// Flush `part` to durable storage via `sync_all()` and atomically rename it into `dest`.
///
/// On rename failure, best-effort removes `part` so failed promotions do not leak orphan partial
/// files. On Unix, also best-effort `fsync`s the destination parent directory so the renamed
/// directory entry survives power loss.
pub fn sync_and_rename(part: &Path, dest: &Path) -> LabResult<()> {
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
    })?;
    sync_parent_dir(dest);
    Ok(())
}

/// Best-effort `fsync` of `path`'s parent directory on Unix so atomic renames survive power loss.
pub fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// RAII cleanup guard that best-effort removes tracked temporary files or directories on drop
/// unless [`Self::disarm`] is called first.
#[derive(Debug, Default)]
pub struct TempPathGuard {
    paths: Vec<PathBuf>,
    armed: bool,
}

impl TempPathGuard {
    /// Create an armed empty guard; register paths with [`Self::track`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            paths: Vec::new(),
            armed: true,
        }
    }

    /// Create an armed guard tracking a single temporary file or directory.
    #[must_use]
    pub fn single(path: PathBuf) -> Self {
        Self {
            paths: vec![path],
            armed: true,
        }
    }

    /// Register an additional temporary file or directory to clean up on drop.
    pub fn track(&mut self, path: PathBuf) {
        self.paths.push(path);
    }

    /// Disarm the guard so tracked paths are preserved on drop.
    pub const fn disarm(&mut self) {
        self.armed = false;
    }

    /// First tracked path (convenience helper for single-path guards).
    pub fn path(&self) -> Option<&Path> {
        self.paths.first().map(PathBuf::as_path)
    }
}

impl Drop for TempPathGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        for path in self.paths.iter().rev() {
            if let Ok(meta) = std::fs::symlink_metadata(path) {
                if meta.file_type().is_dir() {
                    let _ = std::fs::remove_dir_all(path);
                } else {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }
}

/// Write `contents` to a unique sibling temp file (`O_CREAT | O_EXCL`), apply `mode` on Unix,
/// `sync_all()`, atomically rename over `path`, and best-effort `fsync` the parent directory.
pub fn write_atomic_file(path: &Path, contents: &[u8], mode: u32) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;

    let tmp_path = parent.join(format!(".testlab-tmp-{}", Uuid::new_v4().simple()));
    let mut guard = TempPathGuard::single(tmp_path.clone());

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(mode);
    }
    let mut file = opts.open(&tmp_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    file.write_all(contents)?;
    file.sync_all()?;
    drop(file);

    std::fs::rename(&tmp_path, path)?;
    guard.disarm();
    sync_parent_dir(path);
    Ok(())
}

/// Recursively sum actual host bytes allocated on disk for all regular files inside `dir`.
///
/// Returns `None` if `dir` does not exist or is not a real directory (symlinks are skipped).
pub fn dir_disk_used_bytes(dir: &Path) -> Option<u64> {
    let root_meta = std::fs::symlink_metadata(dir).ok()?;
    if !root_meta.file_type().is_dir() {
        return None;
    }
    let mut total: u64 = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                total = total.saturating_add(file_allocated_bytes(&meta));
            }
        }
    }
    Some(total)
}

/// Actual bytes allocated on disk for a file (`st_blocks * 512` on Unix, logical length elsewhere).
pub fn file_allocated_bytes(meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        meta.blocks().saturating_mul(STAT_BLOCK_BYTES)
    }
    #[cfg(not(unix))]
    {
        meta.len()
    }
}

/// Returns `true` when `name` is a single safe path component without traversal or NUL bytes.
pub fn is_safe_child_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

/// Parse a finite, non-negative `f32` metric value.
pub fn parse_non_negative_f32(raw: &str) -> Option<f32> {
    let v = raw.parse::<f32>().ok()?;
    (v.is_finite() && v >= 0.0).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_disk_space_walks_missing_ancestors_and_handles_relative_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let nested = tmp.path().join("does").join("not").join("exist");
        let space = probe_disk_space(&nested).unwrap();
        assert!(space.total_bytes > 0);
        assert_eq!(space.probed_path, tmp.path());

        let (total_gib, free_gib) = probe_disk_gib(&nested).unwrap();
        assert_eq!(total_gib, space.total_gib());
        assert_eq!(free_gib, space.available_gib());

        // Relative nonexistent single-component path must fall back to "." rather than failing.
        let rel = Path::new("definitely-nonexistent-testlab-statvfs-probe-path");
        let rel_space = probe_disk_space(rel).unwrap();
        assert_eq!(rel_space.probed_path, Path::new("."));
        assert!(rel_space.total_bytes > 0);
        assert!(probe_disk_gib(rel).is_some());

        // Empty path fails with NotFound.
        assert!(probe_disk_space(Path::new("")).is_err());
    }

    #[test]
    fn part_path_for_appends_suffix_without_colliding() {
        assert_eq!(
            part_path_for(Path::new("/tmp/archive.tar")),
            PathBuf::from("/tmp/archive.tar.part")
        );
        assert_eq!(
            part_path_for(Path::new("/tmp/noext")),
            PathBuf::from("/tmp/noext.part")
        );
        assert_eq!(
            part_path_for(Path::new("/tmp/archive.tar.part")),
            PathBuf::from("/tmp/archive.tar.part.part")
        );
    }

    #[test]
    fn sync_and_rename_promotes_and_cleans_up_on_rename_error() {
        let tmp = tempfile::tempdir().unwrap();
        let part = tmp.path().join("item.bin.part");
        let dest = tmp.path().join("item.bin");
        std::fs::write(&part, b"hello").unwrap();

        sync_and_rename(&part, &dest).unwrap();
        assert!(!part.exists());
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello");

        // Renaming onto an existing directory fails and must clean up `part`.
        let dir_dest = tmp.path().join("existing-dir");
        std::fs::create_dir(&dir_dest).unwrap();
        std::fs::write(&part, b"stale").unwrap();
        assert!(sync_and_rename(&part, &dir_dest).is_err());
        assert!(!part.exists(), "failed rename must unlink part file");
    }

    #[tokio::test]
    async fn ensure_private_dir_and_create_private_file_enforce_permissions_and_reject_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let priv_dir = tmp.path().join("private");
        ensure_private_dir(&priv_dir).await.unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::symlink_metadata(&priv_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
        }

        let priv_file = priv_dir.join("secret.tmp");
        let _f = create_private_file(&priv_file).await.unwrap();
        // O_EXCL: creating again must fail.
        assert!(create_private_file(&priv_file).await.is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::symlink_metadata(&priv_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);

            let link = tmp.path().join("symlink-dir");
            std::os::unix::fs::symlink(&priv_dir, &link).unwrap();
            let err = ensure_private_dir(&link).await.unwrap_err();
            assert_eq!(err.code(), "invalid");
        }
    }

    #[test]
    fn open_regular_nofollow_accepts_regular_file_and_rejects_symlinks_and_dirs() {
        use std::io::Read as _;

        let tmp = tempfile::tempdir().unwrap();
        let regular = tmp.path().join("data.bin");
        std::fs::write(&regular, b"payload").unwrap();

        let (mut file, meta) = open_regular_nofollow(&regular).unwrap();
        assert_eq!(meta.len(), 7);
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, b"payload");

        let dir_err = open_regular_nofollow(tmp.path()).unwrap_err();
        assert_eq!(dir_err.code(), "forbidden");

        #[cfg(unix)]
        {
            let link = tmp.path().join("link.bin");
            std::os::unix::fs::symlink(&regular, &link).unwrap();
            let sym_err = open_regular_nofollow(&link).unwrap_err();
            assert_eq!(sym_err.code(), "forbidden");
            assert!(sym_err.to_string().contains("symlink"), "{sym_err}");
        }
    }
}
