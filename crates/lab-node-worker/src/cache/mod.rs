//! Worker-side content-addressed artifact cache, single-flight pull deduplication, dual-client
//! SSRF-hardened downloader, co-located `local_artifact_dir` fast path, and race-free LRU
//! eviction (§6.2, §8.2).

mod download;
mod evict;
mod http;
mod local;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use lab_core::{LabError, LabResult};
use tokio::sync::OwnedMutexGuard;
use tokio_util::sync::CancellationToken;

use crate::client::RpcContext;

pub use evict::{EvictionReport, SingleEvictionResult};
pub use http::{
    ArtifactClientConfig, ArtifactHttpClients, build_control_client, is_loopback_host,
    validate_origin_url,
};
pub(crate) use http::{parse_retry_after, parse_retry_after_value};
pub use local::{
    LocalCloneMethod, clone_local_artifact, copy_sparse, normalize_sha256, sha256_file,
    sha256_file_blocking,
};

use local::{find_local_artifact, is_valid_cached_file, sanitize_extension, touch_file_mtime};

/// Progress and log callback handle for long-running artifact downloads and uploads.
#[derive(Clone, Default)]
pub struct TransferObserver {
    on_progress: Option<Arc<dyn Fn(f32) + Send + Sync>>,
    on_log: Option<Arc<dyn Fn(String) + Send + Sync>>,
}

impl TransferObserver {
    /// Construct a silent no-op observer.
    pub fn noop() -> Self {
        Self::default()
    }

    /// Construct an observer forwarding progress and log lines directly into an [`RpcContext`].
    pub fn from_rpc_ctx(ctx: &RpcContext) -> Self {
        let p_ctx = ctx.clone();
        let l_ctx = ctx.clone();
        Self {
            on_progress: Some(Arc::new(move |p| p_ctx.try_progress(p))),
            on_log: Some(Arc::new(move |m| l_ctx.try_log(m))),
        }
    }

    /// Construct an observer from explicit callbacks.
    pub fn with_callbacks(
        on_progress: impl Fn(f32) + Send + Sync + 'static,
        on_log: impl Fn(String) + Send + Sync + 'static,
    ) -> Self {
        Self {
            on_progress: Some(Arc::new(on_progress)),
            on_log: Some(Arc::new(on_log)),
        }
    }

    /// Return a derived observer that maps `0.0..=1.0` progress into `start..=end`.
    #[must_use]
    pub fn scaled(&self, start: f32, end: f32) -> Self {
        let span = (end - start).max(0.0);
        let on_progress = self.on_progress.clone().map(|inner| {
            Arc::new(move |p: f32| {
                let mapped = start + p.clamp(0.0, 1.0) * span;
                inner(mapped.clamp(0.0, 1.0));
            }) as Arc<dyn Fn(f32) + Send + Sync>
        });
        Self {
            on_progress,
            on_log: self.on_log.clone(),
        }
    }

    /// Emit a normalized progress update (`0.0..=1.0`).
    pub fn progress(&self, value: f32) {
        if let Some(cb) = &self.on_progress {
            cb(value.clamp(0.0, 1.0));
        }
    }

    /// Emit a human-readable transfer milestone log line.
    pub fn log(&self, message: impl Into<String>) {
        if let Some(cb) = &self.on_log {
            cb(message.into());
        }
    }
}

/// Lightweight per-`sha256` single-flight lock table (`HashMap<String, Weak<tokio::sync::Mutex<()>>>`)
/// coordinating concurrent pulls, cache warms, and LRU eviction without leaks or double downloads.
#[derive(Default)]
pub struct SingleFlightLocks {
    inner: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

impl SingleFlightLocks {
    /// Construct an empty [`SingleFlightLocks`] map.
    pub fn new() -> Self {
        Self::default()
    }

    fn get_or_insert(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = lab_node_proto::util::lock_unpoison(&self.inner);
        if let Some(existing) = map.get(key).and_then(Weak::upgrade) {
            return existing;
        }
        // Opportunistically sweep expired weak entries so the table stays bounded.
        if map.len() > 64 {
            map.retain(|_, w| w.strong_count() > 0);
        }
        let mutex = Arc::new(tokio::sync::Mutex::new(()));
        map.insert(key.to_owned(), Arc::downgrade(&mutex));
        mutex
    }

    /// Acquire the exclusive async lock for `key`, waiting for any in-flight holder.
    pub async fn lock(&self, key: &str) -> OwnedMutexGuard<()> {
        let mutex = self.get_or_insert(key);
        mutex.lock_owned().await
    }

    /// Try to acquire the lock for `key` without waiting (used by LRU eviction so active pulls
    /// or creates are skipped immediately rather than blocked).
    pub fn try_lock(&self, key: &str) -> Option<OwnedMutexGuard<()>> {
        let mutex = self.get_or_insert(key);
        mutex.try_lock_owned().ok()
    }
}

/// Configuration for [`NodeArtifactCache`].
#[derive(Debug, Clone)]
pub struct ArtifactCacheConfig {
    /// Worker node data directory (`<data_dir>/cache/sha256/` and `<data_dir>/cache/packs/sha256/`).
    pub data_dir: PathBuf,
    /// Optional read-only co-located `LocalFS` artifact directory for fast-path cloning.
    pub local_artifact_dir: Option<PathBuf>,
}

impl ArtifactCacheConfig {
    /// Construct a new [`ArtifactCacheConfig`] rooted at `data_dir`.
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            local_artifact_dir: None,
        }
    }
}

/// Worker-side content-addressed image & pack artifact cache with single-flight deduplication,
/// dual-client SSRF-safe downloads, `local_artifact_dir` fast path, and safe LRU eviction.
pub struct NodeArtifactCache {
    pub(super) cache_dir: PathBuf,
    pub(super) pack_cache_dir: PathBuf,
    local_artifact_dir: Option<PathBuf>,
    pub(super) locks: SingleFlightLocks,
}

impl NodeArtifactCache {
    /// Create a [`NodeArtifactCache`] rooted at `cfg.data_dir`.
    pub fn new(cfg: ArtifactCacheConfig) -> Self {
        let cache_dir = cfg.data_dir.join("cache").join("sha256");
        let pack_cache_dir = cfg.data_dir.join("cache").join("packs").join("sha256");
        Self {
            cache_dir,
            pack_cache_dir,
            local_artifact_dir: cfg.local_artifact_dir,
            locks: SingleFlightLocks::new(),
        }
    }

    /// Directory storing cached golden disks and ISOs (`<data_dir>/cache/sha256/`).
    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    /// Directory storing cached pack artifacts (`<data_dir>/cache/packs/sha256/`).
    pub fn pack_cache_dir(&self) -> &Path {
        &self.pack_cache_dir
    }

    /// Path for a golden/ISO artifact `<data_dir>/cache/sha256/<hex>.<ext>`.
    pub fn artifact_path(&self, sha256: &str, format: &str) -> LabResult<PathBuf> {
        let hex = normalize_sha256(sha256)?;
        let ext = sanitize_extension(format)?;
        Ok(self.cache_dir.join(format!("{hex}.{ext}")))
    }

    /// Path for a pack artifact `<data_dir>/cache/packs/sha256/<hex>`.
    pub fn pack_artifact_path(&self, sha256: &str) -> LabResult<PathBuf> {
        let hex = normalize_sha256(sha256)?;
        Ok(self.pack_cache_dir.join(hex))
    }

    /// Acquire the per-`sha256` single-flight lock (useful for coordinating external VM create
    /// overlay steps with LRU eviction).
    pub async fn lock_sha256(&self, sha256: &str) -> LabResult<OwnedMutexGuard<()>> {
        let hex = normalize_sha256(sha256)?;
        Ok(self.locks.lock(&hex).await)
    }

    /// Ensure golden/ISO artifact `sha256` (`.<format>`) is present in the local cache, pulling
    /// via `local_artifact_dir` fast path or dual-client resumable HTTP on cache miss.
    ///
    /// Concurrent callers for the same `sha256` serialize behind the single-flight lock so the
    /// artifact is downloaded at most once.
    pub async fn ensure_artifact(
        &self,
        clients: &ArtifactHttpClients,
        sha256: &str,
        format: &str,
        expected_size: u64,
        observer: &TransferObserver,
        cancel: &CancellationToken,
    ) -> LabResult<PathBuf> {
        let hex = normalize_sha256(sha256)?;
        let guard = self.locks.lock(&hex).await;
        self.ensure_artifact_with_lock(
            &guard,
            clients,
            &hex,
            format,
            expected_size,
            observer,
            cancel,
        )
        .await
    }

    /// Ensure golden/ISO artifact `sha256` (`.<format>`) is present in the local cache while the
    /// caller already holds the per-`sha256` single-flight lock from [`Self::lock_sha256`].
    ///
    /// Holding the lock across both `ensure_artifact_with_lock` and downstream VM overlay creation
    /// eliminates lock-drop TOCTOU races with [`Self::evict_lru`] as well as self-deadlocks when
    /// a request references the same SHA-256 multiple times.
    #[expect(
        clippy::too_many_arguments,
        reason = "lock-held cache ensure keeps pre-acquired key guard, client boundary, integrity metadata, observer, and cancellation explicit"
    )]
    pub async fn ensure_artifact_with_lock(
        &self,
        _lock: &OwnedMutexGuard<()>,
        clients: &ArtifactHttpClients,
        sha256: &str,
        format: &str,
        expected_size: u64,
        observer: &TransferObserver,
        cancel: &CancellationToken,
    ) -> LabResult<PathBuf> {
        let hex = normalize_sha256(sha256)?;
        let ext = sanitize_extension(format)?;
        let dest = self.cache_dir.join(format!("{hex}.{ext}"));

        if is_valid_cached_file(&dest) {
            touch_file_mtime(&dest);
            observer.progress(1.0);
            return Ok(dest);
        }

        // Fast path: co-located read-only `local_artifact_dir` (§6.2).
        if let Some(local_dir) = &self.local_artifact_dir
            && let Some(src) = find_local_artifact(local_dir, &hex, &ext)?
        {
            observer.log(format!(
                "Importing artifact {} from local_artifact_dir",
                &hex[..12]
            ));
            let method = self
                .import_local_file_locked(&src, &hex, &dest, cancel)
                .await?;
            tracing::info!(
                sha256 = %hex,
                method = ?method,
                dest = %dest.display(),
                "populated node cache from local_artifact_dir"
            );
            observer.progress(1.0);
            return Ok(dest);
        }

        // Network path: GET /api/node/artifacts/{sha256} (R2 302 presigned GET or LocalFS 200/206).
        observer.log(format!(
            "Downloading artifact {} into node cache",
            &hex[..12]
        ));
        self.download_artifact_to_path(
            clients,
            &format!("/api/node/artifacts/{hex}"),
            &hex,
            expected_size,
            &dest,
            true,
            observer,
            cancel,
        )
        .await
    }

    /// Ensure an immutable software pack artifact `sha256` is cached under
    /// `<data_dir>/cache/packs/sha256/<hex>` using `GET /api/node/artifacts/pack/{sha256}`.
    pub async fn ensure_pack_artifact(
        &self,
        clients: &ArtifactHttpClients,
        sha256: &str,
        expected_size: u64,
        observer: &TransferObserver,
        cancel: &CancellationToken,
    ) -> LabResult<PathBuf> {
        let hex = normalize_sha256(sha256)?;
        let dest = self.pack_cache_dir.join(&hex);
        let lock_key = format!("pack:{hex}");

        let _guard = self.locks.lock(&lock_key).await;

        if is_valid_cached_file(&dest) {
            touch_file_mtime(&dest);
            observer.progress(1.0);
            return Ok(dest);
        }

        observer.log(format!(
            "Downloading pack artifact {} into node cache",
            &hex[..12]
        ));
        self.download_artifact_to_path(
            clients,
            &format!("/api/node/artifacts/pack/{hex}"),
            &hex,
            expected_size,
            &dest,
            true,
            observer,
            cancel,
        )
        .await
    }

    /// Install a freshly flattened local image file into `<data_dir>/cache/sha256/<hex>.<ext>`
    /// (verifying SHA-256 and reflinking/hardlinking/sparse-copying; never symlinking) so the
    /// node's cache is immediately warm after `MakeImage` (§6.5).
    pub async fn install_local_file(
        &self,
        src: &Path,
        sha256: &str,
        format: &str,
        cancel: &CancellationToken,
    ) -> LabResult<(PathBuf, LocalCloneMethod)> {
        let hex = normalize_sha256(sha256)?;
        let ext = sanitize_extension(format)?;
        let dest = self.cache_dir.join(format!("{hex}.{ext}"));

        let _guard = self.locks.lock(&hex).await;
        if is_valid_cached_file(&dest) {
            touch_file_mtime(&dest);
            return Ok((dest, LocalCloneMethod::Hardlink));
        }
        let method = self
            .import_local_file_locked(src, &hex, &dest, cancel)
            .await?;
        Ok((dest, method))
    }

    async fn import_local_file_locked(
        &self,
        src: &Path,
        expected_sha256: &str,
        dest: &Path,
        cancel: &CancellationToken,
    ) -> LabResult<LocalCloneMethod> {
        let src = src.to_path_buf();
        let expected = expected_sha256.to_owned();
        let dest = dest.to_path_buf();
        let cancel = cancel.clone();

        tokio::task::spawn_blocking(move || clone_local_artifact(&src, &expected, &dest, &cancel))
            .await
            .map_err(|e| LabError::backend(format!("local artifact clone panicked: {e}"), None))?
    }
}
