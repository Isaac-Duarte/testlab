//! Unified central artifact storage (`ArtifactStore`, §6.1, §6.4):
//!
//! - **`R2ArtifactStore`** (primary default when `[artifacts] backend = "r2"`): Cloudflare R2 /
//!   S3-compatible object storage on `labd` ONLY via `object_store >= 0.14.2` (`features = ["aws"]`).
//!   Issues short-lived (15-min) presigned `GET` and multipart `UploadPart` `PUT` URLs with fixed
//!   `64 MiB` uniform part sizes (R2 rule `10048`), verifies `HeadObject.size == expected_size`,
//!   and aborts expired multipart uploads via the TTL reaper.
//! - **`LocalFsArtifactStore`** (air-gapped / single-host LAN fallback default): serves artifacts
//!   via `tower-http/fs` `ServeFile` (`200`/`206` `Range`), stages chunks in per-target `.staging/`
//!   directories on the same mount, preserves `/proc/self/mountinfo` removable-mount guards, and
//!   tracks upfront in-flight byte reservations in [`crate::storage::Storage`].

pub mod local_fs;
pub mod r2;
pub mod uploads;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Bytes;
use futures_util::stream::BoxStream;
use lab_core::{CompletedPart, LabError, LabResult};
use time::OffsetDateTime;

use crate::config::{ArtifactBackend, Config};
use crate::db::UploadTargetKind;
use crate::storage::Storage;

pub use local_fs::LocalFsArtifactStore;
pub use r2::R2ArtifactStore;
pub use uploads::{
    CompletedUploadInfo, PendingUploadMeta, ReapReport, UploadGrantRecord, UploadManager,
    reap_expired_uploads, spawn_upload_reaper, startup_sweep_and_restore_reservations,
};

/// Lifetime for short-lived presigned R2/S3 `GET` and `UploadPart` `PUT` URLs (15 minutes, §6.1).
pub const PRESIGNED_URL_TTL: Duration = Duration::from_mins(15);

/// Default TTL for resumable `upload_sessions` rows before the reaper aborts/cleans them (24 hours).
pub const UPLOAD_SESSION_TTL: Duration = Duration::from_hours(24);

/// Interval between periodic upload TTL reaper passes.
pub const UPLOAD_REAPER_INTERVAL: Duration = Duration::from_mins(5);

/// Metadata for a stored object in [`ArtifactStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactMeta {
    pub key: String,
    pub size_bytes: u64,
}

/// How `GET /api/node/artifacts/*` delivers an authorized artifact to a worker node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtifactDownload {
    /// Redirect (`302 Found`) to a short-lived presigned R2/S3 `GET` URL.
    PresignedRedirect {
        url: String,
        expires_at: OffsetDateTime,
    },
    /// Serve directly from controller local filesystem via `tower-http/fs` `ServeFile` (`200`/`206`).
    LocalFile(PathBuf),
}

/// Validate and normalize a 64-character lowercase hex SHA-256 digest.
pub fn normalize_sha256(raw: &str) -> LabResult<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(LabError::invalid(
            format!("Invalid SHA-256 digest {raw:?}"),
            Some("Expected 64 hexadecimal characters."),
        ));
    }
    Ok(trimmed)
}

/// Canonical content-addressed object key for a golden image: `goldens/sha256/<hex>.qcow2`.
pub fn golden_key(sha256: &str) -> LabResult<String> {
    let hex = normalize_sha256(sha256)?;
    Ok(format!("goldens/sha256/{hex}.qcow2"))
}

/// Canonical content-addressed object key for an installer ISO: `library/sha256/<hex>.iso`.
pub fn iso_key(sha256: &str) -> LabResult<String> {
    let hex = normalize_sha256(sha256)?;
    Ok(format!("library/sha256/{hex}.iso"))
}

/// Canonical object key for a cross-node machine archive tar bundle: `archives/<id>.tar`.
pub fn archive_key(id: &str) -> LabResult<String> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        || trimmed.contains("..")
    {
        return Err(LabError::invalid(
            format!("Invalid archive artifact id {id:?}"),
            None,
        ));
    }
    Ok(format!("archives/{trimmed}.tar"))
}

/// Canonical content-addressed object key for a software pack artifact: `packs/sha256/<hex>`.
pub fn pack_key(sha256: &str) -> LabResult<String> {
    let hex = normalize_sha256(sha256)?;
    Ok(format!("packs/sha256/{hex}"))
}

/// Canonical object key for a controller-hosted signed `lab-node` release binary or `.minisig`
/// signature: `node-releases/v<version>/<asset>`.
pub fn node_release_key(version: &str, asset: &str) -> LabResult<String> {
    let key = format!("node-releases/v{version}/{asset}");
    let _ = validate_object_key(&key, false)?;
    Ok(key)
}

/// Streamed object bytes returned by [`ArtifactStore::get_stream`].
pub type ArtifactByteStream = BoxStream<'static, Result<Bytes, std::io::Error>>;

/// Validate an artifact object key (or list prefix when `allow_namespace_root` is `true`),
/// returning the normalized key slice without any trailing slash.
///
/// Rejects empty keys, leading `/`, leading or trailing whitespace, control characters (`\0`,
/// `\n`, `\r`, `< 0x20`, `\x7f`), backslashes (`\`), empty segments (`//`), `.` and `..`
/// segments, and — unless `allow_namespace_root` is `true` — trailing slashes or bare namespace
/// prefixes without a relative object path (such as `"goldens"` or `"goldens/"`).
pub fn validate_object_key(key: &str, allow_namespace_root: bool) -> LabResult<&str> {
    if key.is_empty()
        || key != key.trim()
        || key.starts_with('/')
        || key.contains('\\')
        || key.chars().any(char::is_control)
    {
        return Err(LabError::invalid(
            format!("Invalid artifact object key {key:?}"),
            None,
        ));
    }

    let normalized = if allow_namespace_root {
        key.strip_suffix('/').unwrap_or(key)
    } else {
        if key.ends_with('/') {
            return Err(LabError::invalid(
                format!("Artifact object key {key:?} must not end with '/'"),
                None,
            ));
        }
        key
    };

    if normalized.is_empty() {
        return Err(LabError::invalid(
            format!("Invalid artifact object key {key:?}"),
            None,
        ));
    }

    let mut seg_count = 0usize;
    for seg in normalized.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(LabError::invalid(
                format!("Invalid artifact object key {key:?}"),
                None,
            ));
        }
        seg_count += 1;
    }

    if Path::new(normalized).components().any(|c| {
        matches!(
            c,
            std::path::Component::CurDir
                | std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        )
    }) {
        return Err(LabError::invalid(
            format!("Invalid artifact object key {key:?}"),
            None,
        ));
    }

    if !allow_namespace_root && seg_count < 2 {
        return Err(LabError::invalid(
            format!("Artifact object key {key:?} must include a namespace and relative path"),
            None,
        ));
    }

    Ok(normalized)
}

/// Check whether `key` is a valid R2 image object key under `goldens/` or `library/` (safe
/// against traversal, control characters, empty prefixes, or local filesystem paths).
#[must_use]
pub fn is_valid_r2_image_key(key: &str) -> bool {
    let Ok(normalized) = validate_object_key(key, false) else {
        return false;
    };
    !normalized.chars().any(char::is_whitespace)
        && (normalized.starts_with("library/") || normalized.starts_with("goldens/"))
}

/// Unified central artifact store abstraction (`R2ArtifactStore` primary + `LocalFsArtifactStore`
/// fallback, §6.1).
#[async_trait]
pub trait ArtifactStore: Send + Sync {
    /// Active backend kind (`r2` or `local_fs`).
    fn backend(&self) -> ArtifactBackend;

    /// Exact `<scheme>://<host>[:<port>]` origin advertised in `Welcome.artifact_storage_origin`
    /// (`Some(...)` in R2 mode, `None` in `LocalFS` mode).
    fn storage_origin(&self) -> Option<String>;

    /// Fetch object size/existence metadata (`Ok(None)` if not found).
    async fn head(&self, key: &str) -> LabResult<Option<ArtifactMeta>>;

    /// Delete an object by key (idempotent if already absent).
    async fn delete(&self, key: &str) -> LabResult<()>;

    /// Server-side copy an object from `from` to `to` (used to promote pending R2 uploads ≤ 5 GiB
    /// into canonical content-addressed keys when `sha256` is computed during streaming).
    async fn copy(&self, from: &str, to: &str) -> LabResult<()>;

    /// List objects under `prefix`.
    async fn list(&self, prefix: &str) -> LabResult<Vec<ArtifactMeta>>;

    /// Resolve how a worker node downloads `key` (`302` presigned GET in R2 mode, `LocalFile` in
    /// `LocalFS` mode).
    async fn download_action(&self, key: &str) -> LabResult<ArtifactDownload>;

    /// Upload/copy a controller-local file into `key`, returning its byte size.
    async fn put_local_file(&self, key: &str, src: &Path) -> LabResult<u64>;

    /// Fetch `key` to a controller-local file at `dest` (atomic `.part` rename), returning byte size.
    async fn get_to_local_file(&self, key: &str, dest: &Path) -> LabResult<u64>;

    /// Stream raw bytes of `key` directly from the backing store (`(size_bytes, stream)`),
    /// returning `Ok(None)` when the object does not exist. Used for controller-proxied worker
    /// release downloads where workers do not follow redirects (`redirect::Policy::none()`).
    async fn get_stream(&self, key: &str) -> LabResult<Option<(u64, ArtifactByteStream)>>;

    /// Start an R2/S3 multipart upload and return the opaque `r2_upload_id`.
    async fn create_multipart(&self, key: &str) -> LabResult<String>;

    /// Presign one `UploadPart` `PUT` URL (`part_number` is 1-based, `1..=10000`).
    async fn presign_upload_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: u32,
        expires_in: Duration,
    ) -> LabResult<String>;

    /// Complete an R2/S3 multipart upload and verify `HeadObject.size == expected_size`.
    async fn complete_multipart(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[CompletedPart],
        expected_size: u64,
    ) -> LabResult<u64>;

    /// Abort an incomplete R2/S3 multipart upload (called by the TTL reaper).
    async fn abort_multipart(&self, key: &str, upload_id: &str) -> LabResult<()>;

    /// Resolve the canonical local filesystem path for `key` (`Some` only in `LocalFS` mode).
    fn local_path(&self, key: &str) -> Option<PathBuf>;

    /// Ensure and return the per-target `.staging/` directory on the same mount as `target_kind`
    /// (`LocalFS` mode only).
    fn staging_dir(&self, target_kind: UploadTargetKind) -> LabResult<PathBuf>;

    /// Atomically rename a verified `LocalFS` `.staging/<id>.part` file to the canonical path for
    /// `key` (optionally setting mode `0444` when `read_only` is `true`).
    async fn promote_staging(
        &self,
        staging_path: &Path,
        key: &str,
        read_only: bool,
    ) -> LabResult<PathBuf>;
}

/// Construct the configured [`ArtifactStore`] backend (`R2ArtifactStore` or `LocalFsArtifactStore`).
pub fn build_artifact_store(
    config: &Config,
    storage: Arc<Storage>,
) -> anyhow::Result<Arc<dyn ArtifactStore>> {
    match config.artifacts.backend {
        ArtifactBackend::LocalFs => Ok(Arc::new(LocalFsArtifactStore::new(
            config.data_dir.clone(),
            storage,
        ))),
        ArtifactBackend::R2 => Ok(Arc::new(R2ArtifactStore::from_config(&config.artifacts)?)),
    }
}

/// Bridges streaming [`lab_node::RpcOptions`] (`RpcProgress`, `RpcLog`, and cooperative
/// `RpcCancel` via [`crate::jobs::JobCtx::cancellation`]) into a [`crate::jobs::JobCtx`].
pub struct JobRpcBridge {
    on_progress: Box<dyn Fn(f32) + Send + Sync>,
    on_log: Box<dyn Fn(&str) + Send + Sync>,
    cancel: tokio_util::sync::CancellationToken,
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl JobRpcBridge {
    /// Start forwarding streaming progress (mapped within `step` of `total_steps`) and log lines
    /// into `ctx`, cancelling the remote RPC via `RpcCancel` whenever `ctx.cancellation()` fires.
    pub fn start(ctx: &crate::jobs::JobCtx, step: usize, total_steps: usize) -> Self {
        let (log_tx, mut log_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let (prog_tx, mut prog_rx) = tokio::sync::watch::channel::<Option<f32>>(None);
        let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
        let ctx_bg = ctx.clone();
        let label = ctx.step_label(step);
        let count = total_steps.max(1) as f32;
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stopped => {
                        while let Ok(line) = log_rx.try_recv() {
                            let _ = ctx_bg.log(line).await;
                        }
                        return;
                    }
                    Some(line) = log_rx.recv() => {
                        let _ = ctx_bg.log(line).await;
                    }
                    Ok(()) = prog_rx.changed() => {
                        let p_opt = *prog_rx.borrow_and_update();
                        if let Some(p) = p_opt {
                            let clamped = p.clamp(0.0, 1.0);
                            let overall = (step as f32 + clamped) / count;
                            let pct = (clamped * 100.0).floor() as u32;
                            let _ = ctx_bg
                                .update_quiet(format!("{label} ({pct}%)"), Some(overall))
                                .await;
                        }
                    }
                }
            }
        });
        Self {
            on_progress: Box::new(move |p| {
                let _ = prog_tx.send(Some(p));
            }),
            on_log: Box::new(move |line| {
                let _ = log_tx.send(line.to_owned());
            }),
            cancel: ctx.cancellation().clone(),
            stop,
            task,
        }
    }

    /// Borrow [`lab_node::RpcOptions`] wired to this bridge.
    #[must_use]
    pub fn options(&self) -> lab_node::RpcOptions<'_> {
        lab_node::RpcOptions {
            on_progress: Some(&*self.on_progress),
            on_log: Some(&*self.on_log),
            cancel: Some(self.cancel.clone()),
        }
    }

    /// Flush remaining log lines and stop the background forwarder task.
    pub async fn finish(self) {
        let _ = self.stop.send(());
        let _ = self.task.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_object_keys_validate_inputs() {
        let sha = "A".repeat(64);
        assert_eq!(
            golden_key(&sha).unwrap(),
            format!("goldens/sha256/{}.qcow2", "a".repeat(64))
        );
        assert_eq!(
            iso_key(&sha).unwrap(),
            format!("library/sha256/{}.iso", "a".repeat(64))
        );
        assert_eq!(
            pack_key(&sha).unwrap(),
            format!("packs/sha256/{}", "a".repeat(64))
        );
        assert_eq!(archive_key("vm-1234").unwrap(), "archives/vm-1234.tar");

        assert!(golden_key("not-a-sha").is_err());
        assert!(iso_key("../escape").is_err());
        assert!(archive_key("../escape").is_err());
        assert!(archive_key("a/b").is_err());
        assert!(pack_key("").is_err());
    }

    #[test]
    fn validate_object_key_and_is_valid_r2_image_key_reject_malformed_inputs() {
        let rejected_objects = [
            "",
            "/",
            "goldens",
            "goldens/",
            "goldens///",
            "library/",
            "../evil",
            "goldens/../evil",
            "goldens/.",
            "goldens/./a",
            "goldens/a//b",
            "goldens/a/",
            "goldens/a\0b",
            "goldens/a\nb",
            "goldens/a\rb",
            "goldens/a\x1bb",
            "goldens/a\tb",
            "goldens/a\\b",
            "/goldens/sha256/abc.qcow2",
            " goldens/sha256/abc.qcow2",
            "goldens/sha256/abc.qcow2 ",
        ];
        for bad in rejected_objects {
            assert!(
                validate_object_key(bad, false).is_err(),
                "expected validate_object_key({bad:?}, false) to fail"
            );
            assert!(
                !is_valid_r2_image_key(bad),
                "expected is_valid_r2_image_key({bad:?}) to be false"
            );
        }

        // Namespace roots are allowed only when `allow_namespace_root` is true.
        for prefix in ["goldens", "goldens/", "goldens/sha256", "goldens/sha256/"] {
            assert!(
                validate_object_key(prefix, true).is_ok(),
                "expected validate_object_key({prefix:?}, true) to succeed"
            );
        }
        for bad_prefix in [
            "",
            "/",
            "goldens///",
            "../evil",
            "goldens/../evil",
            "goldens/a\0b",
            "goldens/a\nb",
            "goldens/a\\b",
        ] {
            assert!(
                validate_object_key(bad_prefix, true).is_err(),
                "expected validate_object_key({bad_prefix:?}, true) to fail"
            );
        }

        // Valid object keys.
        assert_eq!(
            validate_object_key("goldens/sha256/abc.qcow2", false).unwrap(),
            "goldens/sha256/abc.qcow2"
        );
        assert!(is_valid_r2_image_key("goldens/sha256/abc.qcow2"));
        assert!(is_valid_r2_image_key("library/sha256/abc.iso"));
        assert!(!is_valid_r2_image_key("packs/sha256/abc"));
        assert!(!is_valid_r2_image_key("goldens/a b.qcow2"));
    }
}
