//! Node-local [`SeedSpec`] ISO generation (§6.3, §8.2).
//!
//! Builds `<vm_dir>/seed.iso` on the worker node from a [`SeedSpec`] received over Protocol v2
//! so plaintext guest passwords never touch `labd`'s disk:
//!
//! - Validates `volume_label` and every relative file path (rejecting empty/oversized paths,
//!   leading/trailing `/`, empty segments, `\`, NUL, `.`/`..`, leading `.` on any segment,
//!   `..` in any segment, excessive depth, unsafe characters, duplicate case-insensitive paths,
//!   file-vs-directory prefix collisions, and case-insensitive directory casing conflicts).
//! - Stages plaintext files inside a `0700` temporary directory next to the destination ISO
//!   (each intermediate subdirectory `0700`, each staged file `0600`).
//! - Delegates ISO authoring to an [`IsoBuilder`] (default [`XorrisoIsoBuilder`] invoking
//!   `xorriso -as mkisofs`), sets `0640` permissions on the generated ISO before atomically
//!   renaming into place, never logs [`SeedSpec`] file contents, and always removes the staging
//!   directory on exit or error.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use lab_core::{LabError, LabResult};
use uuid::Uuid;

use lab_node_proto::protocol::SeedSpec;

/// Actionable hint when `xorriso` is missing on a Linux KVM worker host.
pub const XORRISO_HINT: &str = "Install xorriso on the worker node (Arch: `sudo pacman -S xorriso`, \
    Debian/Ubuntu: `sudo apt install xorriso`, Fedora: `sudo dnf install xorriso`), then try again. \
    `lab-node doctor` checks for it.";

/// Maximum combined payload bytes allowed in a single [`SeedSpec`] (16 MiB).
pub const MAX_SEED_TOTAL_BYTES: usize = 16 * 1024 * 1024;

/// Maximum number of files permitted in a single [`SeedSpec`].
pub const MAX_SEED_FILES: usize = 64;

/// Maximum number of `/`-separated path segments permitted in a single seed file path.
pub const MAX_SEED_PATH_DEPTH: usize = 8;

/// Maximum length of an ISO 9660 volume label.
pub const MAX_VOLUME_LABEL_LEN: usize = 32;

/// Abstraction over the ISO 9660/Joliet/Rock Ridge authoring backend so unit tests can exercise
/// validation, staging, `0640` permissions, and cleanup even without `xorriso` installed.
#[async_trait]
pub trait IsoBuilder: Send + Sync {
    /// Build an ISO image at `out_iso` containing all files under `stage_dir` with volume label
    /// `volume_label`.
    async fn build_iso(
        &self,
        stage_dir: &Path,
        volume_label: &str,
        out_iso: &Path,
    ) -> LabResult<()>;
}

/// Default [`IsoBuilder`] shelling out to `xorriso -as mkisofs`.
#[derive(Debug, Default, Clone, Copy)]
pub struct XorrisoIsoBuilder;

const XORRISO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
const XORRISO_MAX_CAPTURE_BYTES: usize = 64 * 1024;

#[async_trait]
impl IsoBuilder for XorrisoIsoBuilder {
    async fn build_iso(
        &self,
        stage_dir: &Path,
        volume_label: &str,
        out_iso: &Path,
    ) -> LabResult<()> {
        let args: [&std::ffi::OsStr; 11] = [
            "-as".as_ref(),
            "mkisofs".as_ref(),
            "-quiet".as_ref(),
            "-J".as_ref(),
            "-joliet-long".as_ref(),
            "-r".as_ref(),
            "-V".as_ref(),
            volume_label.as_ref(),
            "-o".as_ref(),
            out_iso.as_os_str(),
            stage_dir.as_os_str(),
        ];
        let out = lab_node_proto::process::run_bounded_command(
            "xorriso",
            &args,
            None,
            XORRISO_MAX_CAPTURE_BYTES,
            XORRISO_MAX_CAPTURE_BYTES,
            XORRISO_TIMEOUT,
        )
        .await
        .map_err(|e| match e {
            lab_node_proto::process::BoundedCommandError::Spawn(io_err)
                if io_err.kind() == std::io::ErrorKind::NotFound =>
            {
                LabError::backend(
                    "xorriso is not installed on the worker node",
                    Some(XORRISO_HINT),
                )
            }
            lab_node_proto::process::BoundedCommandError::Spawn(io_err) => LabError::backend(
                format!("could not run xorriso: {io_err}"),
                Some(XORRISO_HINT),
            ),
            lab_node_proto::process::BoundedCommandError::Timeout(d) => LabError::backend(
                format!(
                    "xorriso timed out after {}s while building seed disc",
                    d.as_secs()
                ),
                Some("Check free disk space and I/O health in the worker node's data directory."),
            ),
            lab_node_proto::process::BoundedCommandError::Io(io_err) => {
                LabError::backend(format!("xorriso I/O error: {io_err}"), Some(XORRISO_HINT))
            }
        })?;
        if !out.status.success() {
            let _ = tokio::fs::remove_file(out_iso).await;
            return Err(LabError::backend(
                format!(
                    "xorriso failed to write the seed disc: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
                Some("Check free disk space in the worker node's data directory."),
            ));
        }
        Ok(())
    }
}

/// Returns `true` if `xorriso` can be spawned from `PATH`.
pub fn xorriso_available() -> bool {
    std::process::Command::new("xorriso")
        .arg("-version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Validate a [`SeedSpec`]'s volume label, filenames, file count, and total payload size.
pub fn validate_seed_spec(spec: &SeedSpec) -> LabResult<()> {
    let label = spec.volume_label.as_str();
    if label.is_empty()
        || label.len() > MAX_VOLUME_LABEL_LEN
        || !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(LabError::invalid(
            format!("Invalid seed ISO volume label {label:?}"),
            Some("Volume label must be 1-32 ASCII letters, digits, '-', or '_'."),
        ));
    }

    if spec.files.is_empty() {
        return Err(LabError::invalid(
            "SeedSpec must contain at least one file",
            None,
        ));
    }
    if spec.files.len() > MAX_SEED_FILES {
        return Err(LabError::invalid(
            format!("SeedSpec has too many files (max {MAX_SEED_FILES})"),
            None,
        ));
    }

    let mut seen_files_lower = HashSet::with_capacity(spec.files.len());
    let mut seen_dirs: HashMap<String, String> = HashMap::new();
    let mut total_bytes: usize = 0;

    for (name, bytes) in &spec.files {
        validate_seed_filename(name)?;
        let lower = name.to_ascii_lowercase();
        if !seen_files_lower.insert(lower.clone()) {
            return Err(LabError::invalid(
                format!("Duplicate seed filename '{name}' (case-insensitive)"),
                None,
            ));
        }
        if seen_dirs.contains_key(&lower) {
            return Err(LabError::invalid(
                format!("Seed path '{name}' conflicts with directory prefix of another seed file"),
                None,
            ));
        }
        for (slash_idx, _) in name.match_indices('/') {
            let dir_exact = &name[..slash_idx];
            // Safe byte-index slice because `validate_seed_filename` enforces pure ASCII.
            let dir_lower = &lower[..slash_idx];
            if seen_files_lower.contains(dir_lower) {
                return Err(LabError::invalid(
                    format!(
                        "Seed path '{name}' conflicts with file '{dir_exact}' (case-insensitive)"
                    ),
                    None,
                ));
            }
            if let Some(existing) = seen_dirs.get(dir_lower) {
                if existing != dir_exact {
                    return Err(LabError::invalid(
                        format!(
                            "Conflicting directory casing in seed paths: '{existing}' vs '{dir_exact}'"
                        ),
                        None,
                    ));
                }
            } else {
                seen_dirs.insert(dir_lower.to_owned(), dir_exact.to_owned());
            }
        }
        total_bytes = total_bytes.saturating_add(bytes.len());
        if total_bytes > MAX_SEED_TOTAL_BYTES {
            return Err(LabError::invalid(
                format!("SeedSpec payload exceeds limit of {MAX_SEED_TOTAL_BYTES} bytes"),
                None,
            ));
        }
    }

    Ok(())
}

/// Validate a single [`SeedSpec`] relative path: `/`-separated relative path (`1..=255` bytes,
/// at most [`MAX_SEED_PATH_DEPTH`] segments), no leading/trailing `/`, no empty segments (`//`),
/// no `\`, no NUL, no `.` or `..` or leading `.` or `..` in any segment, and only safe ASCII
/// characters (`A-Z`, `a-z`, `0-9`, `.`, `-`, `_`) in each segment.
pub fn validate_seed_filename(name: &str) -> LabResult<()> {
    if name.is_empty() || name.len() > 255 {
        return Err(LabError::invalid(
            format!("Invalid seed filename length: {name:?}"),
            None,
        ));
    }
    if name.starts_with('/') || name.ends_with('/') || name.contains('\\') || name.contains('\0') {
        return Err(LabError::invalid(
            format!("Unsafe seed filename rejected: {name:?}"),
            Some(
                "Seed paths must be relative '/'-separated paths without leading/trailing '/', '\\', or '..'.",
            ),
        ));
    }
    let mut depth = 0usize;
    for seg in name.split('/') {
        depth += 1;
        if depth > MAX_SEED_PATH_DEPTH {
            return Err(LabError::invalid(
                format!("Seed path exceeds maximum depth ({MAX_SEED_PATH_DEPTH}): {name:?}"),
                None,
            ));
        }
        if seg.is_empty() || seg == "." || seg == ".." || seg.starts_with('.') || seg.contains("..")
        {
            return Err(LabError::invalid(
                format!("Unsafe seed filename rejected: {name:?}"),
                Some(
                    "Seed paths must be relative '/'-separated paths without empty segments, leading '.', or '..'.",
                ),
            ));
        }
        if !seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        {
            return Err(LabError::invalid(
                format!("Seed filename contains disallowed characters: {name:?}"),
                Some("Use only ASCII letters, digits, '.', '-', '_', and '/' as path separator."),
            ));
        }
    }
    Ok(())
}

/// Drop guard that ensures temporary seed staging directory and partial ISO are removed even
/// if the task is cancelled or returns early.
struct CleanupGuard {
    stage_dir: PathBuf,
    tmp_iso: PathBuf,
    armed_stage_dir: bool,
    armed_tmp_iso: bool,
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        if self.armed_stage_dir {
            let _ = std::fs::remove_dir_all(&self.stage_dir);
        }
        if self.armed_tmp_iso {
            let _ = std::fs::remove_file(&self.tmp_iso);
        }
    }
}

/// Generate a node-local seed ISO at `dest_iso` from `spec` using [`XorrisoIsoBuilder`].
///
/// Sets `0640` permissions on `dest_iso`, writes temporary files inside a `0700` staging
/// directory, never logs file contents, and cleans up staging files on exit or error.
pub async fn build_seed_iso(spec: &SeedSpec, dest_iso: &Path) -> LabResult<()> {
    build_seed_iso_with(spec, dest_iso, &XorrisoIsoBuilder).await
}

/// Generate a node-local seed ISO at `dest_iso` from `spec` using an injectable [`IsoBuilder`].
pub async fn build_seed_iso_with(
    spec: &SeedSpec,
    dest_iso: &Path,
    builder: &dyn IsoBuilder,
) -> LabResult<()> {
    validate_seed_spec(spec)?;

    let parent = dest_iso
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| LabError::invalid("Seed ISO destination has no parent directory", None))?;
    tokio::fs::create_dir_all(parent).await.map_err(|e| {
        LabError::backend(
            format!("Couldn't create directory {}: {e}", parent.display()),
            None,
        )
    })?;

    let suffix = &Uuid::new_v4().simple().to_string()[..12];
    let stage_dir = parent.join(format!(".seed-stage-{suffix}"));
    let content_dir = stage_dir.join("content");
    // Stage temporary ISO inside the 0700 stage_dir so there is zero world-readable window
    // while `xorriso` writes the ISO before `chmod 0640` + atomic rename to `dest_iso`.
    let tmp_iso = stage_dir.join("seed.iso.part");

    let mut guard = CleanupGuard {
        stage_dir: stage_dir.clone(),
        tmp_iso: tmp_iso.clone(),
        armed_stage_dir: true,
        armed_tmp_iso: true,
    };

    // Create 0700 staging directory and 0700 content directory before writing any plaintext
    // seed material.
    tokio::fs::create_dir(&stage_dir).await.map_err(|e| {
        LabError::backend(
            format!("Couldn't create seed staging dir: {e}"),
            Some("Check permissions and free disk space in the machines directory."),
        )
    })?;
    lab_node_proto::fsutil::set_unix_mode_async(&stage_dir, 0o700).await?;
    tokio::fs::create_dir(&content_dir).await.map_err(|e| {
        LabError::backend(
            format!("Couldn't create seed content dir: {e}"),
            Some("Check permissions and free disk space in the machines directory."),
        )
    })?;
    lab_node_proto::fsutil::set_unix_mode_async(&content_dir, 0o700).await?;

    for (name, contents) in &spec.files {
        let mut file_path = content_dir.clone();
        let mut parts = name.split('/').peekable();
        while let Some(part) = parts.next() {
            file_path.push(part);
            if parts.peek().is_some() {
                match tokio::fs::create_dir(&file_path).await {
                    Ok(()) => {
                        lab_node_proto::fsutil::set_unix_mode_async(&file_path, 0o700).await?;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => {
                        return Err(LabError::backend(
                            format!("Couldn't create seed directory for '{name}': {e}"),
                            Some(
                                "Check permissions and free disk space in the machines directory.",
                            ),
                        ));
                    }
                }
            }
        }
        tokio::fs::write(&file_path, contents).await.map_err(|e| {
            LabError::backend(format!("Couldn't stage seed file '{name}': {e}"), None)
        })?;
        lab_node_proto::fsutil::set_unix_mode_async(&file_path, 0o600).await?;
    }

    tracing::debug!(
        volume_label = %spec.volume_label,
        file_count = spec.files.len(),
        dest = %dest_iso.display(),
        "building node-local seed ISO"
    );

    builder
        .build_iso(&content_dir, &spec.volume_label, &tmp_iso)
        .await?;

    // Set restrictive 0640 permissions and fsync BEFORE renaming out of the 0700 staging
    // directory so the ISO is durable and never world-readable on disk at any point.
    lab_node_proto::fsutil::set_unix_mode_async(&tmp_iso, 0o640).await?;
    if let Ok(f) = tokio::fs::File::open(&tmp_iso).await {
        let _ = f.sync_all().await;
    }

    tokio::fs::rename(&tmp_iso, dest_iso).await.map_err(|e| {
        LabError::backend(
            format!("Couldn't finalize seed ISO at {}: {e}", dest_iso.display()),
            None,
        )
    })?;
    guard.armed_tmp_iso = false;

    // Best-effort async removal before guard drop so we don't block the async thread on Drop.
    if tokio::fs::remove_dir_all(&stage_dir).await.is_ok() {
        guard.armed_stage_dir = false;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct FakeIsoBuilder {
        fail: bool,
        observed_stage_mode: Mutex<Option<u32>>,
        observed_out_parent_mode: Mutex<Option<u32>>,
        observed_files: Mutex<Vec<String>>,
        observed_dir_modes: Mutex<Vec<(String, u32)>>,
        observed_file_modes: Mutex<Vec<(String, u32)>>,
    }

    impl FakeIsoBuilder {
        fn ok() -> Self {
            Self {
                fail: false,
                observed_stage_mode: Mutex::new(None),
                observed_out_parent_mode: Mutex::new(None),
                observed_files: Mutex::new(Vec::new()),
                observed_dir_modes: Mutex::new(Vec::new()),
                observed_file_modes: Mutex::new(Vec::new()),
            }
        }

        fn failing() -> Self {
            Self {
                fail: true,
                observed_stage_mode: Mutex::new(None),
                observed_out_parent_mode: Mutex::new(None),
                observed_files: Mutex::new(Vec::new()),
                observed_dir_modes: Mutex::new(Vec::new()),
                observed_file_modes: Mutex::new(Vec::new()),
            }
        }
    }

    fn collect_staged_tree(
        root: &Path,
        dir: &Path,
        files: &mut Vec<String>,
        dir_modes: &mut Vec<(String, u32)>,
        file_modes: &mut Vec<(String, u32)>,
    ) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let meta = std::fs::metadata(&path).unwrap();
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt as _;
                meta.permissions().mode() & 0o777
            };
            #[cfg(not(unix))]
            let mode = 0;

            if meta.is_dir() {
                dir_modes.push((rel, mode));
                collect_staged_tree(root, &path, files, dir_modes, file_modes);
            } else {
                files.push(rel.clone());
                file_modes.push((rel, mode));
            }
        }
    }

    #[async_trait]
    impl IsoBuilder for FakeIsoBuilder {
        async fn build_iso(
            &self,
            stage_dir: &Path,
            volume_label: &str,
            out_iso: &Path,
        ) -> LabResult<()> {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::metadata(stage_dir).unwrap().permissions().mode() & 0o777;
                *self.observed_stage_mode.lock().unwrap() = Some(mode);
                let out_parent_mode = std::fs::metadata(out_iso.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                *self.observed_out_parent_mode.lock().unwrap() = Some(out_parent_mode);
            }
            let mut names = Vec::new();
            let mut dir_modes = Vec::new();
            let mut file_modes = Vec::new();
            collect_staged_tree(
                stage_dir,
                stage_dir,
                &mut names,
                &mut dir_modes,
                &mut file_modes,
            );
            names.sort();
            dir_modes.sort();
            file_modes.sort();
            *self.observed_files.lock().unwrap() = names;
            *self.observed_dir_modes.lock().unwrap() = dir_modes;
            *self.observed_file_modes.lock().unwrap() = file_modes;

            if self.fail {
                return Err(LabError::backend("simulated xorriso failure", None));
            }
            std::fs::write(out_iso, format!("FAKE-ISO:{volume_label}")).unwrap();
            Ok(())
        }
    }

    #[test]
    fn validates_seed_filenames_and_labels() {
        let valid_flat = SeedSpec {
            volume_label: "cidata".into(),
            files: vec![
                ("user-data".into(), b"secret".to_vec()),
                ("meta-data".into(), b"id: 1".to_vec()),
            ],
        };
        assert!(validate_seed_spec(&valid_flat).is_ok());

        let valid_nested = SeedSpec {
            volume_label: "TLSEED".into(),
            files: vec![
                ("autounattend.xml".into(), b"<unattend/>".to_vec()),
                ("testlab/setup.ps1".into(), b"Write-Host ok".to_vec()),
                ("testlab/generalize.xml".into(), b"<unattend/>".to_vec()),
                (
                    "testlab/specialize-bootstrap.ps1".into(),
                    b"exit 0".to_vec(),
                ),
            ],
        };
        assert!(validate_seed_spec(&valid_nested).is_ok());
        assert!(validate_seed_filename("a/b/c/d/e/f/g/h").is_ok());

        for bad_name in [
            "",
            ".",
            "..",
            "../evil",
            "a/../b",
            "a/./b",
            "/abs/file",
            "trailing/",
            "a//b",
            "sub\\file",
            "a/b\\c",
            ".hidden",
            "a/.hidden",
            ".hidden/a",
            "a..b",
            "dir/a..b",
            "a..b/file",
            "has space.txt",
            "bad\0name",
            "semi;colon",
            "a/b/c/d/e/f/g/h/i",
        ] {
            assert!(
                validate_seed_filename(bad_name).is_err(),
                "expected rejection for {bad_name:?}"
            );
        }

        // Case-insensitive duplicates rejected (flat and nested).
        for dup_files in [
            vec![
                ("Autounattend.xml".into(), b"a".to_vec()),
                ("autounattend.xml".into(), b"b".to_vec()),
            ],
            vec![
                ("testlab/setup.ps1".into(), b"a".to_vec()),
                ("testlab/SETUP.PS1".into(), b"b".to_vec()),
            ],
        ] {
            let dup = SeedSpec {
                volume_label: "TLSEED".into(),
                files: dup_files,
            };
            assert!(validate_seed_spec(&dup).is_err());
        }

        // Case-insensitive file-vs-directory prefix collisions rejected in both orders.
        for collision_files in [
            vec![
                ("testlab".into(), b"a".to_vec()),
                ("testlab/setup.ps1".into(), b"b".to_vec()),
            ],
            vec![
                ("testlab/setup.ps1".into(), b"b".to_vec()),
                ("testlab".into(), b"a".to_vec()),
            ],
            vec![
                ("TestLab".into(), b"a".to_vec()),
                ("testlab/setup.ps1".into(), b"b".to_vec()),
            ],
            vec![
                ("testlab/setup.ps1".into(), b"b".to_vec()),
                ("TestLab".into(), b"a".to_vec()),
            ],
            vec![
                ("a/b".into(), b"a".to_vec()),
                ("a/b/c.txt".into(), b"b".to_vec()),
            ],
        ] {
            let spec = SeedSpec {
                volume_label: "TLSEED".into(),
                files: collision_files,
            };
            assert!(
                validate_seed_spec(&spec).is_err(),
                "expected file/dir collision rejection: {spec:?}"
            );
        }

        // Case-insensitive directory casing conflicts rejected.
        for casing_conflict_files in [
            vec![
                ("TestLab/a.ps1".into(), b"a".to_vec()),
                ("testlab/b.ps1".into(), b"b".to_vec()),
            ],
            vec![
                ("a/TestLab/x.ps1".into(), b"a".to_vec()),
                ("a/testlab/y.ps1".into(), b"b".to_vec()),
            ],
        ] {
            let spec = SeedSpec {
                volume_label: "TLSEED".into(),
                files: casing_conflict_files,
            };
            assert!(
                validate_seed_spec(&spec).is_err(),
                "expected directory casing conflict rejection: {spec:?}"
            );
        }

        // Bad volume labels rejected.
        for bad_label in [
            "",
            "has space",
            "../bad",
            "too_long_volume_label_exceeding_32_chars",
        ] {
            let spec = SeedSpec {
                volume_label: bad_label.into(),
                files: vec![("user-data".into(), b"x".to_vec())],
            };
            assert!(validate_seed_spec(&spec).is_err(), "label={bad_label:?}");
        }
    }

    #[tokio::test]
    async fn builds_seed_iso_with_0700_stage_0640_iso_and_cleans_up() {
        let tmp = tempfile::tempdir().unwrap();
        let vm_dir = tmp.path().join("tl-vm-1");
        let dest_iso = vm_dir.join("seed.iso");

        let spec = SeedSpec {
            volume_label: "cidata".into(),
            files: vec![
                ("user-data".into(), b"password: top-secret-value".to_vec()),
                ("meta-data".into(), b"instance-id: 123".to_vec()),
            ],
        };

        let builder = FakeIsoBuilder::ok();
        build_seed_iso_with(&spec, &dest_iso, &builder)
            .await
            .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(*builder.observed_stage_mode.lock().unwrap(), Some(0o700));
            assert_eq!(
                *builder.observed_out_parent_mode.lock().unwrap(),
                Some(0o700)
            );
            assert_eq!(
                *builder.observed_file_modes.lock().unwrap(),
                vec![
                    ("meta-data".to_owned(), 0o600),
                    ("user-data".to_owned(), 0o600),
                ]
            );
            let iso_mode = std::fs::metadata(&dest_iso).unwrap().permissions().mode() & 0o777;
            assert_eq!(iso_mode, 0o640);
        }
        assert_eq!(
            *builder.observed_files.lock().unwrap(),
            vec!["meta-data".to_owned(), "user-data".to_owned()]
        );

        // No leftover staging dirs or .part files.
        let remaining: Vec<String> = std::fs::read_dir(&vm_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(remaining, vec!["seed.iso".to_owned()]);
    }

    #[tokio::test]
    async fn builds_nested_tlseed_iso_with_0700_subdirs_0600_files_and_cleans_up() {
        let tmp = tempfile::tempdir().unwrap();
        let vm_dir = tmp.path().join("tl-win11-golden");
        let dest_iso = vm_dir.join("seed.iso");

        let spec = SeedSpec {
            volume_label: "TLSEED".into(),
            files: vec![
                ("autounattend.xml".into(), b"<unattend/>".to_vec()),
                ("testlab/setup.ps1".into(), b"Write-Host setup".to_vec()),
                ("testlab/generalize.xml".into(), b"<unattend/>".to_vec()),
                (
                    "testlab/specialize-bootstrap.ps1".into(),
                    b"exit 0".to_vec(),
                ),
            ],
        };

        let builder = FakeIsoBuilder::ok();
        build_seed_iso_with(&spec, &dest_iso, &builder)
            .await
            .unwrap();

        assert_eq!(
            *builder.observed_files.lock().unwrap(),
            vec![
                "autounattend.xml".to_owned(),
                "testlab/generalize.xml".to_owned(),
                "testlab/setup.ps1".to_owned(),
                "testlab/specialize-bootstrap.ps1".to_owned(),
            ]
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(*builder.observed_stage_mode.lock().unwrap(), Some(0o700));
            assert_eq!(
                *builder.observed_dir_modes.lock().unwrap(),
                vec![("testlab".to_owned(), 0o700)]
            );
            assert_eq!(
                *builder.observed_file_modes.lock().unwrap(),
                vec![
                    ("autounattend.xml".to_owned(), 0o600),
                    ("testlab/generalize.xml".to_owned(), 0o600),
                    ("testlab/setup.ps1".to_owned(), 0o600),
                    ("testlab/specialize-bootstrap.ps1".to_owned(), 0o600),
                ]
            );
            let iso_mode = std::fs::metadata(&dest_iso).unwrap().permissions().mode() & 0o777;
            assert_eq!(iso_mode, 0o640);
        }

        let remaining: Vec<String> = std::fs::read_dir(&vm_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(remaining, vec!["seed.iso".to_owned()]);
    }

    #[tokio::test]
    async fn cleans_up_staging_dir_on_builder_error() {
        let tmp = tempfile::tempdir().unwrap();
        let vm_dir = tmp.path().join("tl-vm-err");
        let dest_iso = vm_dir.join("seed.iso");

        let spec = SeedSpec {
            volume_label: "cidata".into(),
            files: vec![("user-data".into(), b"super-secret".to_vec())],
        };

        let builder = FakeIsoBuilder::failing();
        let err = build_seed_iso_with(&spec, &dest_iso, &builder)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "backend");
        assert!(!dest_iso.exists());

        let remaining: Vec<String> = std::fs::read_dir(&vm_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(remaining.is_empty(), "leftover files: {remaining:?}");
    }

    #[tokio::test]
    async fn real_xorriso_builds_valid_iso_with_0640_perms_when_installed() {
        if !xorriso_available() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let vm_dir = tmp.path().join("tl-vm-real");
        let dest_iso = vm_dir.join("seed.iso");

        let spec = SeedSpec {
            volume_label: "cidata".into(),
            files: vec![
                (
                    "user-data".into(),
                    b"#cloud-config\nhostname: test\n".to_vec(),
                ),
                ("meta-data".into(), b"instance-id: test-1\n".to_vec()),
            ],
        };

        build_seed_iso(&spec, &dest_iso).await.unwrap();
        let iso_bytes = std::fs::read(&dest_iso).unwrap();
        // ISO 9660 primary volume descriptor magic "CD001" at offset 0x8001.
        assert!(iso_bytes.len() > 0x8006);
        assert_eq!(&iso_bytes[0x8001..0x8006], b"CD001");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&dest_iso).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o640);
        }
    }

    #[tokio::test]
    async fn real_xorriso_builds_nested_tlseed_iso_when_installed() {
        if !xorriso_available() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let vm_dir = tmp.path().join("tl-win11-real");
        let dest_iso = vm_dir.join("seed.iso");

        let spec = SeedSpec {
            volume_label: "TLSEED".into(),
            files: vec![
                ("autounattend.xml".into(), b"<unattend/>".to_vec()),
                ("testlab/setup.ps1".into(), b"Write-Host ok\n".to_vec()),
                ("testlab/generalize.xml".into(), b"<unattend/>".to_vec()),
                (
                    "testlab/specialize-bootstrap.ps1".into(),
                    b"exit 0\n".to_vec(),
                ),
            ],
        };

        build_seed_iso(&spec, &dest_iso).await.unwrap();
        let iso_bytes = std::fs::read(&dest_iso).unwrap();
        assert!(iso_bytes.len() > 0x8048);
        assert_eq!(&iso_bytes[0x8001..0x8006], b"CD001");
        assert!(String::from_utf8_lossy(&iso_bytes[0x8028..0x8048]).starts_with("TLSEED"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&dest_iso).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o640);
        }

        // Verify xorriso wrote every nested path into the ISO.
        let listing = std::process::Command::new("xorriso")
            .args(["-indev"])
            .arg(&dest_iso)
            .args(["-find", "/", "-type", "f"])
            .output()
            .unwrap();
        assert!(listing.status.success(), "{listing:?}");
        let stdout = String::from_utf8_lossy(&listing.stdout);
        for want in [
            "/autounattend.xml",
            "/testlab/setup.ps1",
            "/testlab/generalize.xml",
            "/testlab/specialize-bootstrap.ps1",
        ] {
            assert!(stdout.contains(want), "missing {want} in ISO:\n{stdout}");
        }
    }
}
