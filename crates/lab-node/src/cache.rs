//! Worker-side content-addressed artifact cache, single-flight pull deduplication, dual-client
//! SSRF-hardened downloader, co-located `local_artifact_dir` fast path, and race-free LRU
//! eviction (§6.2, §8.2).

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, SystemTime};

use backon::{BackoffBuilder as _, ExponentialBuilder};
use futures_util::StreamExt as _;
use lab_core::{LabError, LabResult};
use reqwest::StatusCode;
use reqwest::header::{AUTHORIZATION, CONTENT_RANGE, LOCATION, RANGE};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::OwnedMutexGuard;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::client::{RpcContext, WelcomeInfo};
use crate::protocol::DEFAULT_ARTIFACT_CHUNK_BYTES;
use crate::ssrf::{SafeDnsResolver, validate_storage_origin, validate_url_syntax};

const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(120);
const HTTP_USER_AGENT: &str = concat!("lab-node/", env!("CARGO_PKG_VERSION"));
const DEFAULT_MAX_RETRIES: usize = 5;
const DEFAULT_RETRY_MIN_DELAY: Duration = Duration::from_millis(250);
const DEFAULT_RETRY_MAX_DELAY: Duration = Duration::from_secs(10);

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

/// Configuration for [`ArtifactHttpClients`]'s dual-client SSRF boundary (§8.2).
#[derive(Clone)]
pub struct ArtifactClientConfig {
    /// Controller HTTP(S) base URL (e.g. `https://testlab.example.com` or `http://127.0.0.1:7610`).
    pub server_url: String,
    /// Persistent node bearer token (`labnode_...`), sent ONLY on `control_client`.
    pub token: Zeroizing<String>,
    /// Optional Cloudflare Access Service Token `(client_id, client_secret)`, sent ONLY on
    /// `control_client`.
    pub cf_service_token: Option<(String, Zeroizing<String>)>,
    /// Optional PEM CA certificate bundle path (`--ca-cert`).
    pub ca_cert: Option<PathBuf>,
    /// Allow plaintext `http://` to non-loopback `server_url` (`--insecure-http`).
    pub insecure_http: bool,
    /// Optional explicit storage origin opt-in (`--allow-storage-origin`) for LAN MinIO/Garage.
    pub allow_storage_origin: Option<String>,
    /// Initial `Welcome.artifact_storage_origin` (updated dynamically on `Welcome`).
    pub welcome_storage_origin: Option<String>,
    /// Maximum retry attempts for transient transfer errors.
    pub max_retries: usize,
    /// Minimum retry backoff delay.
    pub retry_min_delay: Duration,
    /// Maximum retry backoff delay.
    pub retry_max_delay: Duration,
}

impl ArtifactClientConfig {
    /// Build a new [`ArtifactClientConfig`] with production defaults.
    pub fn new(server_url: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            server_url: server_url.into(),
            token: Zeroizing::new(token.into()),
            cf_service_token: None,
            ca_cert: None,
            insecure_http: false,
            allow_storage_origin: None,
            welcome_storage_origin: None,
            max_retries: DEFAULT_MAX_RETRIES,
            retry_min_delay: DEFAULT_RETRY_MIN_DELAY,
            retry_max_delay: DEFAULT_RETRY_MAX_DELAY,
        }
    }
}

/// Dual `reqwest::Client` SSRF boundary (§8.2):
///
/// 1. `control_client`: pinned to `server_url` (HTTPS, loopback HTTP, or `--insecure-http`),
///    sends `Authorization: Bearer labnode_...` (and optional CF Service Token), and uses
///    `redirect::Policy::none()` so `302` presigned redirects never leak bearer credentials.
/// 2. `object_client`: zero auth headers, `redirect::Policy::none()`, HTTPS-only, and ALWAYS
///    wired with [`SafeDnsResolver`]. A separate `local_object_client` (still zero auth headers
///    and `redirect::Policy::none()`) is used **only** for URLs whose `(scheme, host, port)`
///    matches both `Welcome.artifact_storage_origin` and the operator's explicit
///    `--allow-storage-origin` opt-in.
pub struct ArtifactHttpClients {
    server_base: String,
    token: Zeroizing<String>,
    cf_service_token: Option<(String, Zeroizing<String>)>,
    allow_storage_origin: Option<String>,
    welcome_storage_origin: RwLock<Option<String>>,
    artifact_chunk_bytes: AtomicU64,
    control_client: reqwest::Client,
    object_client: reqwest::Client,
    local_object_client: Option<reqwest::Client>,
    max_retries: usize,
    retry_min_delay: Duration,
    retry_max_delay: Duration,
}

impl ArtifactHttpClients {
    /// Construct and validate the dual `control_client` + `object_client` pair.
    pub fn new(cfg: ArtifactClientConfig) -> LabResult<Self> {
        let server_base = validate_control_base_url(&cfg.server_url, cfg.insecure_http)?;
        if let Some(origin) = &cfg.allow_storage_origin {
            validate_origin_url(origin)?;
        }

        let control_client = build_client(cfg.ca_cert.as_deref(), false)?;
        // SafeDnsResolver is ALWAYS wired on `object_client`. Only URLs explicitly matching
        // `--allow-storage-origin` are routed to `local_object_client`.
        let object_client = build_client(cfg.ca_cert.as_deref(), true)?;
        let local_object_client = if cfg.allow_storage_origin.is_some() {
            Some(build_client(cfg.ca_cert.as_deref(), false)?)
        } else {
            None
        };

        Ok(Self {
            server_base,
            token: cfg.token,
            cf_service_token: cfg.cf_service_token,
            allow_storage_origin: cfg.allow_storage_origin,
            welcome_storage_origin: RwLock::new(cfg.welcome_storage_origin),
            artifact_chunk_bytes: AtomicU64::new(DEFAULT_ARTIFACT_CHUNK_BYTES),
            control_client,
            object_client,
            local_object_client,
            max_retries: cfg.max_retries,
            retry_min_delay: cfg.retry_min_delay,
            retry_max_delay: cfg.retry_max_delay,
        })
    }

    /// Apply controller settings delivered in [`WelcomeInfo`] (`artifact_storage_origin` and
    /// `artifact_chunk_bytes`).
    pub fn apply_welcome(&self, welcome: &WelcomeInfo) {
        let mut guard = self
            .welcome_storage_origin
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (*guard).clone_from(&welcome.artifact_storage_origin);
        if welcome.artifact_chunk_bytes > 0 {
            self.artifact_chunk_bytes
                .store(welcome.artifact_chunk_bytes, Ordering::Relaxed);
        }
    }

    /// Current pinned `Welcome.artifact_storage_origin`, if advertised by `labd`.
    pub fn welcome_storage_origin(&self) -> Option<String> {
        self.welcome_storage_origin
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Effective chunk/part size in bytes (defaults to 64 MiB).
    pub fn artifact_chunk_bytes(&self) -> u64 {
        self.artifact_chunk_bytes.load(Ordering::Relaxed)
    }

    /// Controller HTTP(S) base URL without trailing slash.
    pub fn server_base(&self) -> &str {
        &self.server_base
    }

    /// Build a controller request on `control_client` with `Authorization: Bearer ...` and
    /// optional Cloudflare Service Token headers.
    pub fn control_request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let url = format!("{}/{}", self.server_base, path.trim_start_matches('/'));
        let mut req = self
            .control_client
            .request(method, url)
            .header(AUTHORIZATION, format!("Bearer {}", self.token.as_str()));
        if let Some((cid, csec)) = &self.cf_service_token {
            req = req
                .header("CF-Access-Client-Id", cid.as_str())
                .header("CF-Access-Client-Secret", csec.as_str());
        }
        req
    }

    /// Validate a presigned object URL against `Welcome.artifact_storage_origin` (and optional
    /// `--allow-storage-origin`) and return the parsed URL if permitted.
    pub fn validate_object_url(&self, raw_url: &str) -> LabResult<reqwest::Url> {
        self.validate_object_url_with_scope(raw_url)
            .map(|(url, _)| url)
    }

    fn validate_object_url_with_scope(&self, raw_url: &str) -> LabResult<(reqwest::Url, bool)> {
        let welcome_origin = self.welcome_storage_origin().ok_or_else(|| {
            LabError::forbidden(
                "Refusing object-storage URL: controller did not advertise artifact_storage_origin",
                Some("Configure R2/S3 artifact storage on labd or use LocalFS mode."),
            )
        })?;
        let parsed = reqwest::Url::parse(raw_url.trim())
            .map_err(|_| LabError::invalid("Presigned artifact URL is not a valid URL", None))?;

        // Always enforce exact (scheme, host, port) match with Welcome.artifact_storage_origin.
        validate_storage_origin(&parsed, &welcome_origin)?;

        // Check if this exact origin was explicitly allowed via `--allow-storage-origin`
        // (e.g. LAN MinIO/Garage over private IP or HTTP).
        let explicitly_allowed = self
            .allow_storage_origin
            .as_deref()
            .is_some_and(|allowed| validate_storage_origin(&parsed, allowed).is_ok());

        if !explicitly_allowed {
            // Default: strict public HTTPS only (blocks http://, localhost, RFC1918, metadata).
            validate_url_syntax(parsed.as_str(), false)?;
        }

        Ok((parsed, explicitly_allowed))
    }

    /// Build a zero-auth request on `object_client` (always wired with [`SafeDnsResolver`]) or,
    /// ONLY when the URL matches explicit `--allow-storage-origin`, on `local_object_client`.
    pub fn object_request(
        &self,
        method: reqwest::Method,
        raw_url: &str,
    ) -> LabResult<reqwest::RequestBuilder> {
        let (url, explicitly_allowed) = self.validate_object_url_with_scope(raw_url)?;
        let client = if explicitly_allowed {
            self.local_object_client
                .as_ref()
                .unwrap_or(&self.object_client)
        } else {
            &self.object_client
        };
        Ok(client.request(method, url))
    }

    pub(crate) fn retry_backoff(&self) -> backon::ExponentialBackoff {
        ExponentialBuilder::default()
            .with_min_delay(self.retry_min_delay)
            .with_max_delay(self.retry_max_delay)
            .with_max_times(self.max_retries)
            .with_jitter()
            .build()
    }
}

fn build_client(ca_cert: Option<&Path>, use_safe_dns: bool) -> LabResult<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .read_timeout(HTTP_READ_TIMEOUT)
        .user_agent(HTTP_USER_AGENT);

    if use_safe_dns {
        builder = builder.dns_resolver(Arc::new(SafeDnsResolver));
    }

    if let Some(path) = ca_cert {
        let pem = std::fs::read(path).map_err(|e| {
            LabError::invalid(
                format!("Couldn't read CA certificate {}: {e}", path.display()),
                None,
            )
        })?;
        let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|e| {
            LabError::invalid(
                format!("Invalid PEM certificate in {}: {e}", path.display()),
                None,
            )
        })?;
        if certs.is_empty() {
            return Err(LabError::invalid(
                format!("No PEM certificates found in {}", path.display()),
                None,
            ));
        }
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }

    builder
        .build()
        .map_err(|e| LabError::backend(format!("Couldn't initialize HTTP client: {e}"), None))
}

fn validate_control_base_url(raw: &str, insecure_http: bool) -> LabResult<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = reqwest::Url::parse(trimmed).map_err(|_| {
        LabError::invalid(
            format!("Invalid controller server_url {raw:?}"),
            Some("Use an https:// URL (or http://127.0.0.1 for co-located loopback)."),
        )
    })?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(LabError::invalid(
            "Controller server_url must not contain embedded credentials",
            None,
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| LabError::invalid("Controller server_url is missing a host", None))?;
    match parsed.scheme() {
        "https" => {}
        "http" => {
            if !is_loopback_host(host) && !insecure_http {
                return Err(LabError::invalid(
                    format!(
                        "Refusing plaintext http:// controller URL for non-loopback host '{host}'"
                    ),
                    Some("Use https:// or explicitly pass --insecure-http."),
                ));
            }
        }
        other => {
            return Err(LabError::invalid(
                format!("Unsupported controller URL scheme '{other}'"),
                Some("Expected https:// or loopback http://."),
            ));
        }
    }
    Ok(trimmed
        .strip_suffix("/api/node/ws")
        .unwrap_or(trimmed)
        .to_owned())
}

fn validate_origin_url(origin: &str) -> LabResult<()> {
    let parsed = reqwest::Url::parse(origin.trim())
        .map_err(|_| LabError::invalid(format!("Invalid storage origin {origin:?}"), None))?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return Err(LabError::invalid(
            format!(
                "Storage origin must use https:// or http://, got {}",
                parsed.scheme()
            ),
            None,
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(LabError::invalid(
            "Storage origin must not contain embedded credentials",
            None,
        ));
    }
    Ok(())
}

fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if bare.eq_ignore_ascii_case("localhost") {
        return true;
    }
    bare.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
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
        let mut map = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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

/// Summary returned by [`NodeArtifactCache::evict_lru`] and [`NodeArtifactCache::evict_pack_cache_lru`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EvictionReport {
    pub evicted_files: Vec<PathBuf>,
    pub freed_bytes: u64,
    pub skipped_referenced: usize,
    pub skipped_busy: usize,
    pub remaining_bytes: u64,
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
    cache_dir: PathBuf,
    pack_cache_dir: PathBuf,
    local_artifact_dir: Option<PathBuf>,
    locks: SingleFlightLocks,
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
        let ext = sanitize_extension(format)?;
        let dest = self.cache_dir.join(format!("{hex}.{ext}"));

        let _guard = self.locks.lock(&hex).await;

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

    /// Download an artifact from `endpoint_path` on `clients` into `dest_path` using the dual
    /// SSRF-hardened client boundary, `Range` resume via `.part`, `backon` jittered retries,
    /// full-object SHA-256 verification, optional `chmod 0444`, and atomic rename.
    #[allow(clippy::too_many_arguments)]
    pub async fn download_artifact_to_path(
        &self,
        clients: &ArtifactHttpClients,
        endpoint_path: &str,
        expected_sha256: &str,
        expected_size: u64,
        dest_path: &Path,
        chmod_readonly: bool,
        observer: &TransferObserver,
        cancel: &CancellationToken,
    ) -> LabResult<PathBuf> {
        let expected_hex = normalize_sha256(expected_sha256)?;
        let parent = dest_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| LabError::invalid("Download destination has no parent dir", None))?;
        tokio::fs::create_dir_all(parent).await.map_err(|e| {
            LabError::backend(
                format!("Couldn't create cache directory {}: {e}", parent.display()),
                None,
            )
        })?;

        let part_path = part_path_for(dest_path);
        let mut backoff = clients.retry_backoff();

        loop {
            if cancel.is_cancelled() {
                return Err(LabError::backend("Artifact download cancelled", None));
            }

            match download_attempt(
                clients,
                endpoint_path,
                expected_size,
                &part_path,
                observer,
                cancel,
            )
            .await
            {
                Ok(()) => break,
                Err(AttemptError::Fatal(err)) => return Err(err),
                Err(AttemptError::Retryable(reason)) => {
                    let Some(delay) = backoff.next() else {
                        return Err(LabError::backend(
                            format!("Artifact download failed after retries: {reason}"),
                            Some("Check connectivity to the controller and artifact storage."),
                        ));
                    };
                    tracing::warn!(
                        endpoint = endpoint_path,
                        delay_ms = delay.as_millis(),
                        reason = %reason,
                        "transient artifact download failure; retrying with resume"
                    );
                    observer.log(format!("Download interrupted ({reason}); retrying..."));
                    tokio::select! {
                        () = tokio::time::sleep(delay) => {}
                        () = cancel.cancelled() => {
                            return Err(LabError::backend("Artifact download cancelled", None));
                        }
                    }
                }
            }
        }

        // Verify full-file SHA-256 over the completed .part file before promoting into cache.
        let verify_part = part_path.clone();
        let verify_cancel = cancel.clone();
        let (actual_sha256, actual_size) =
            tokio::task::spawn_blocking(move || sha256_file_blocking(&verify_part, &verify_cancel))
                .await
                .map_err(|e| {
                    LabError::backend(format!("SHA-256 verification panicked: {e}"), None)
                })??;

        if expected_size > 0 && actual_size != expected_size {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(LabError::backend(
                format!(
                    "Downloaded artifact size mismatch (expected {expected_size} bytes, got {actual_size})"
                ),
                None,
            ));
        }

        if actual_sha256 != expected_hex {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(LabError::backend(
                format!(
                    "Downloaded artifact SHA-256 mismatch (expected {expected_hex}, got {actual_sha256})"
                ),
                Some("The transfer or stored object was corrupted; partial file was discarded."),
            ));
        }

        if chmod_readonly {
            set_unix_mode(&part_path, 0o444)?;
        }

        let sync_part = part_path.clone();
        let rename_dest = dest_path.to_path_buf();
        tokio::task::spawn_blocking(move || -> LabResult<()> {
            let f = File::open(&sync_part).map_err(|e| {
                LabError::backend(
                    format!("Couldn't open {} to fsync: {e}", sync_part.display()),
                    None,
                )
            })?;
            f.sync_all().map_err(|e| {
                LabError::backend(format!("Couldn't fsync {}: {e}", sync_part.display()), None)
            })?;
            drop(f);
            std::fs::rename(&sync_part, &rename_dest).map_err(|e| {
                LabError::backend(
                    format!(
                        "Couldn't promote {} to {}: {e}",
                        sync_part.display(),
                        rename_dest.display()
                    ),
                    None,
                )
            })
        })
        .await
        .map_err(|e| LabError::backend(format!("cache finalize task panicked: {e}"), None))??;

        observer.progress(1.0);
        Ok(dest_path.to_path_buf())
    }

    /// Race-free LRU eviction over `<data_dir>/cache/sha256/` (§6.2).
    ///
    /// Evicts oldest cache entries until total cached size is `<= max_bytes`, while:
    /// 1. Acquiring the per-`sha256` single-flight lock (non-blocking) so actively pulling or
    ///    creating images are never evicted.
    /// 2. Skipping every entry referenced by `active_backing_paths` or `active_backing_sha256s`
    ///    (populated via `qemu-img info` on KVM hosts).
    pub async fn evict_lru<F>(
        &self,
        max_bytes: u64,
        scan_active_backing: F,
    ) -> LabResult<EvictionReport>
    where
        F: Fn() -> LabResult<(HashSet<PathBuf>, HashSet<String>)> + Send + Sync,
    {
        let mut entries = list_cache_entries(&self.cache_dir)?;
        let mut total: u64 = entries.iter().map(|e| e.size_bytes).sum();
        if total <= max_bytes {
            return Ok(EvictionReport {
                remaining_bytes: total,
                ..EvictionReport::default()
            });
        }

        // Oldest mtime first.
        entries.sort_by_key(|e| e.modified);

        let (initial_paths, initial_shas) = scan_active_backing()?;
        let mut report = EvictionReport::default();

        for entry in entries {
            if total <= max_bytes {
                break;
            }
            let Some(_guard) = self.locks.try_lock(&entry.sha256) else {
                report.skipped_busy += 1;
                continue;
            };

            if is_referenced(&entry, &initial_paths, &initial_shas) {
                report.skipped_referenced += 1;
                continue;
            }

            // Re-scan active backing files under the per-sha256 lock to close any TOCTOU window
            // with a VM create that started right after the initial scan.
            let (fresh_paths, fresh_shas) = scan_active_backing()?;
            if is_referenced(&entry, &fresh_paths, &fresh_shas) {
                report.skipped_referenced += 1;
                continue;
            }

            match tokio::fs::remove_file(&entry.path).await {
                Ok(()) => {
                    total = total.saturating_sub(entry.size_bytes);
                    report.freed_bytes = report.freed_bytes.saturating_add(entry.size_bytes);
                    report.evicted_files.push(entry.path);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    total = total.saturating_sub(entry.size_bytes);
                }
                Err(e) => {
                    tracing::warn!(
                        path = %entry.path.display(),
                        error = %e,
                        "failed to evict cached artifact"
                    );
                }
            }
        }

        report.remaining_bytes = total;
        Ok(report)
    }

    /// Evict oldest entries from `<data_dir>/cache/packs/sha256/` until total size `<= max_bytes`.
    pub async fn evict_pack_cache_lru(&self, max_bytes: u64) -> LabResult<EvictionReport> {
        let mut entries = list_cache_entries(&self.pack_cache_dir)?;
        let mut total: u64 = entries.iter().map(|e| e.size_bytes).sum();
        if total <= max_bytes {
            return Ok(EvictionReport {
                remaining_bytes: total,
                ..EvictionReport::default()
            });
        }
        entries.sort_by_key(|e| e.modified);

        let mut report = EvictionReport::default();
        for entry in entries {
            if total <= max_bytes {
                break;
            }
            let lock_key = format!("pack:{}", entry.sha256);
            let Some(_guard) = self.locks.try_lock(&lock_key) else {
                report.skipped_busy += 1;
                continue;
            };
            match tokio::fs::remove_file(&entry.path).await {
                Ok(()) => {
                    total = total.saturating_sub(entry.size_bytes);
                    report.freed_bytes = report.freed_bytes.saturating_add(entry.size_bytes);
                    report.evicted_files.push(entry.path);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    total = total.saturating_sub(entry.size_bytes);
                }
                Err(e) => {
                    tracing::warn!(
                        path = %entry.path.display(),
                        error = %e,
                        "failed to evict cached pack artifact"
                    );
                }
            }
        }
        report.remaining_bytes = total;
        Ok(report)
    }
}

enum AttemptError {
    Retryable(String),
    Fatal(LabError),
}

async fn download_attempt(
    clients: &ArtifactHttpClients,
    endpoint_path: &str,
    expected_size: u64,
    part_path: &Path,
    observer: &TransferObserver,
    cancel: &CancellationToken,
) -> Result<(), AttemptError> {
    let mut offset = match tokio::fs::metadata(part_path).await {
        Ok(m) if m.is_file() => m.len(),
        _ => 0,
    };
    if expected_size > 0 && offset > expected_size {
        let _ = tokio::fs::remove_file(part_path).await;
        offset = 0;
    }
    if expected_size > 0 && offset == expected_size {
        return Ok(());
    }

    // Step 1: Ask controller via control_client (with Bearer token, redirect::Policy::none()).
    let mut ctrl_req = clients.control_request(reqwest::Method::GET, endpoint_path);
    if offset > 0 {
        ctrl_req = ctrl_req.header(RANGE, format!("bytes={offset}-"));
    }

    let ctrl_resp = tokio::select! {
        res = ctrl_req.send() => res.map_err(|e| AttemptError::Retryable(format!("controller request error: {e}")))?,
        () = cancel.cancelled() => return Err(AttemptError::Fatal(LabError::backend("Artifact download cancelled", None))),
    };

    let status = ctrl_resp.status();
    let data_resp = if matches!(
        status,
        StatusCode::FOUND | StatusCode::SEE_OTHER | StatusCode::TEMPORARY_REDIRECT
    ) {
        // R2 / S3 presigned GET redirect path: validate Location against Welcome.artifact_storage_origin
        // and follow via zero-auth `object_client`.
        let location = ctrl_resp
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| {
                AttemptError::Fatal(LabError::backend(
                    "Controller returned redirect without Location header",
                    None,
                ))
            })?;
        let mut obj_req = clients
            .object_request(reqwest::Method::GET, location)
            .map_err(AttemptError::Fatal)?;
        if offset > 0 {
            obj_req = obj_req.header(RANGE, format!("bytes={offset}-"));
        }
        let resp = tokio::select! {
            res = obj_req.send() => res.map_err(|e| AttemptError::Retryable(format!("object storage request error: {e}")))?,
            () = cancel.cancelled() => return Err(AttemptError::Fatal(LabError::backend("Artifact download cancelled", None))),
        };
        let obj_status = resp.status();
        if obj_status == StatusCode::FORBIDDEN {
            // Presigned URL likely expired mid-resume: retry so the next iteration asks
            // control_client for a fresh 15-min presigned URL.
            return Err(AttemptError::Retryable(
                "presigned object URL returned 403 Forbidden (expired); re-signing".into(),
            ));
        }
        if obj_status.is_redirection() {
            return Err(AttemptError::Fatal(LabError::forbidden(
                format!("Object storage returned unexpected redirect ({obj_status})"),
                None,
            )));
        }
        resp
    } else {
        ctrl_resp
    };

    let data_status = data_resp.status();
    if data_status == StatusCode::RANGE_NOT_SATISFIABLE {
        // Partial file no longer aligns with server object: reset and retry cleanly.
        let _ = tokio::fs::remove_file(part_path).await;
        return Err(AttemptError::Retryable(
            "server returned 416 Range Not Satisfiable; resetting partial download".into(),
        ));
    }
    if data_status == StatusCode::TOO_MANY_REQUESTS || data_status.is_server_error() {
        return Err(AttemptError::Retryable(format!(
            "artifact server returned {data_status}"
        )));
    }
    if data_status != StatusCode::OK && data_status != StatusCode::PARTIAL_CONTENT {
        return Err(AttemptError::Fatal(LabError::backend(
            format!("Artifact download failed with HTTP {data_status}"),
            None,
        )));
    }

    let append = if data_status == StatusCode::PARTIAL_CONTENT && offset > 0 {
        // Sanity check Content-Range starts at our requested offset if present.
        if let Some(cr) = data_resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
        {
            let expected_prefix = format!("bytes {offset}-");
            if !cr.starts_with(&expected_prefix) {
                let _ = tokio::fs::remove_file(part_path).await;
                return Err(AttemptError::Retryable(format!(
                    "unexpected Content-Range '{cr}' for offset {offset}"
                )));
            }
        }
        true
    } else {
        offset = 0;
        false
    };

    let total_expected = if expected_size > 0 {
        Some(expected_size)
    } else {
        data_resp
            .content_length()
            .map(|cl| offset.saturating_add(cl))
    };

    let mut file = if append {
        tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(part_path)
            .await
    } else {
        tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(part_path)
            .await
    }
    .map_err(|e| {
        AttemptError::Fatal(LabError::backend(
            format!("Couldn't open {} for writing: {e}", part_path.display()),
            None,
        ))
    })?;

    let mut written = offset;
    let mut stream = data_resp.bytes_stream();
    let mut last_reported = written;

    while let Some(chunk_res) = tokio::select! {
        item = stream.next() => item,
        () = cancel.cancelled() => {
            let _ = file.flush().await;
            return Err(AttemptError::Fatal(LabError::backend("Artifact download cancelled", None)));
        }
    } {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                let _ = file.flush().await;
                return Err(AttemptError::Retryable(format!("stream read error: {e}")));
            }
        };
        file.write_all(&chunk).await.map_err(|e| {
            AttemptError::Fatal(LabError::backend(
                format!("Failed writing {}: {e}", part_path.display()),
                Some("Check free disk space on the worker node."),
            ))
        })?;
        written = written.saturating_add(chunk.len() as u64);
        if let Some(tot) = total_expected
            && tot > 0
            && (written.saturating_sub(last_reported) >= 256 * 1024 || written >= tot)
        {
            last_reported = written;
            observer.progress((written as f64 / tot as f64) as f32);
        }
    }

    file.flush().await.map_err(|e| {
        AttemptError::Fatal(LabError::backend(
            format!("Failed flushing {}: {e}", part_path.display()),
            None,
        ))
    })?;

    if expected_size > 0 && written < expected_size {
        return Err(AttemptError::Retryable(format!(
            "stream ended early at {written}/{expected_size} bytes"
        )));
    }

    Ok(())
}

/// Locate a candidate file for `sha256` inside `local_artifact_dir`, strictly rejecting symlinks.
fn find_local_artifact(local_dir: &Path, sha256: &str, ext: &str) -> LabResult<Option<PathBuf>> {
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

/// Verify SHA-256 of `src` and clone it into `dest` via `rustix::fs::ioctl_ficlone` ->
/// same-UID same-mount read-only hardlink -> hole-preserving [`copy_sparse`].
///
/// Strictly rejects symlink sources and never creates symlinks in the cache.
pub fn clone_local_artifact(
    src: &Path,
    expected_sha256: &str,
    dest: &Path,
    cancel: &CancellationToken,
) -> LabResult<LocalCloneMethod> {
    let expected = normalize_sha256(expected_sha256)?;
    let src_meta = std::fs::symlink_metadata(src)
        .map_err(|e| LabError::backend(format!("Couldn't stat {}: {e}", src.display()), None))?;
    if src_meta.file_type().is_symlink() {
        return Err(LabError::invalid(
            format!("Refusing symlink source {}", src.display()),
            Some("Symlinks are strictly forbidden in local_artifact_dir and node caches."),
        ));
    }
    if !src_meta.file_type().is_file() {
        return Err(LabError::invalid(
            format!("Local artifact {} is not a regular file", src.display()),
            None,
        ));
    }

    let (actual_sha, _) = sha256_file_blocking(src, cancel)?;
    if actual_sha != expected {
        return Err(LabError::invalid(
            format!(
                "Local artifact {} SHA-256 mismatch (expected {expected}, got {actual_sha})",
                src.display()
            ),
            None,
        ));
    }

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

    // 1. Preferred on Linux btrfs/XFS: safe rustix::fs::ioctl_ficlone (zero unsafe).
    #[cfg(target_os = "linux")]
    {
        if try_ficlone(src, &part_path)? {
            set_unix_mode(&part_path, 0o444)?;
            sync_and_rename(&part_path, dest)?;
            return Ok(LocalCloneMethod::Reflink);
        }
    }

    // 2. Same-UID + same-mount read-only hardlink (safe under Linux fs.protected_hardlinks=1).
    #[cfg(unix)]
    {
        if can_safe_hardlink(&src_meta, parent) && std::fs::hard_link(src, &part_path).is_ok() {
            if std::fs::rename(&part_path, dest).is_ok() {
                return Ok(LocalCloneMethod::Hardlink);
            }
            let _ = std::fs::remove_file(&part_path);
        }
    }

    // 3. Fallback: sparse SEEK_DATA/SEEK_HOLE copy (preserves sparse holes on ext4 / cross-mount).
    if let Err(e) = copy_sparse(src, &part_path, cancel) {
        let _ = std::fs::remove_file(&part_path);
        return Err(e);
    }
    set_unix_mode(&part_path, 0o444)?;
    sync_and_rename(&part_path, dest)?;
    Ok(LocalCloneMethod::SparseCopy)
}

#[cfg(target_os = "linux")]
fn try_ficlone(src: &Path, dest: &Path) -> LabResult<bool> {
    let src_file = File::open(src)
        .map_err(|e| LabError::backend(format!("Couldn't open {}: {e}", src.display()), None))?;
    let dest_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(dest)
        .map_err(|e| LabError::backend(format!("Couldn't create {}: {e}", dest.display()), None))?;

    match rustix::fs::ioctl_ficlone(&dest_file, &src_file) {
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
/// Strictly rejects symlink sources.
pub fn copy_sparse(src: &Path, dest: &Path, cancel: &CancellationToken) -> LabResult<u64> {
    let meta = std::fs::symlink_metadata(src)
        .map_err(|e| LabError::backend(format!("Couldn't stat {}: {e}", src.display()), None))?;
    if meta.file_type().is_symlink() {
        return Err(LabError::invalid(
            format!("Refusing to copy symlink {}", src.display()),
            None,
        ));
    }
    let total_len = meta.len();

    let mut src_file = File::open(src)
        .map_err(|e| LabError::backend(format!("Couldn't open {}: {e}", src.display()), None))?;
    let mut dest_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(dest)
        .map_err(|e| LabError::backend(format!("Couldn't create {}: {e}", dest.display()), None))?;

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
            let data_start = match rustix::fs::seek(&src_file, rustix::fs::SeekFrom::Data(offset)) {
                Ok(pos) => pos,
                Err(rustix::io::Errno::NXIO) => {
                    // Remainder of the file is a trailing sparse hole.
                    break;
                }
                Err(_) => {
                    // Filesystem doesn't support SEEK_DATA: fall back to chunked zero-skipping copy.
                    return copy_zero_skipping(
                        &mut src_file,
                        &mut dest_file,
                        offset,
                        total_len,
                        cancel,
                    );
                }
            };
            if data_start >= total_len {
                break;
            }
            let hole_start =
                match rustix::fs::seek(&src_file, rustix::fs::SeekFrom::Hole(data_start)) {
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
                    break;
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
        copy_zero_skipping(&mut src_file, &mut dest_file, 0, total_len, cancel)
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
            break;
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

fn part_path_for(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_os_string();
    s.push(".part");
    PathBuf::from(s)
}

fn is_valid_cached_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

fn touch_file_mtime(path: &Path) {
    let _ = File::open(path).and_then(|f| f.set_modified(SystemTime::now()));
}

#[cfg(unix)]
fn set_unix_mode(path: &Path, mode: u32) -> LabResult<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(|e| {
        LabError::backend(
            format!("Couldn't set mode {mode:04o} on {}: {e}", path.display()),
            None,
        )
    })
}

#[cfg(not(unix))]
fn set_unix_mode(_path: &Path, _mode: u32) -> LabResult<()> {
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

fn sanitize_extension(raw: &str) -> LabResult<String> {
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

struct CacheEntry {
    path: PathBuf,
    sha256: String,
    size_bytes: u64,
    modified: SystemTime,
}

fn list_cache_entries(dir: &Path) -> LabResult<Vec<CacheEntry>> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(LabError::backend(
                format!("Couldn't read cache dir {}: {e}", dir.display()),
                None,
            ));
        }
    };
    let mut out = Vec::new();
    for item in rd.flatten() {
        let Ok(meta) = std::fs::symlink_metadata(item.path()) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let path = item.path();
        if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("part" | "tmp")
        ) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(sha256) = normalize_sha256(stem) else {
            continue;
        };
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        out.push(CacheEntry {
            path,
            sha256,
            size_bytes: meta.len(),
            modified,
        });
    }
    Ok(out)
}

fn is_referenced(
    entry: &CacheEntry,
    active_paths: &HashSet<PathBuf>,
    active_shas: &HashSet<String>,
) -> bool {
    if active_shas.contains(&entry.sha256) || active_paths.contains(&entry.path) {
        return true;
    }
    entry
        .path
        .canonicalize()
        .is_ok_and(|c| active_paths.contains(&c))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use axum::Router;
    use axum::extract::{Path as AxumPath, State};
    use axum::http::{HeaderMap, StatusCode as AxumStatus, header};
    use axum::response::{IntoResponse, Response};
    use axum::routing::get;
    use tokio::net::TcpListener;

    use super::*;

    async fn spawn_router(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }

    #[derive(Clone)]
    struct MockR2State {
        payload: Arc<Vec<u8>>,
        expected_sha: String,
        r2_base: String,
        control_hits: Arc<AtomicUsize>,
        object_hits: Arc<AtomicUsize>,
        saw_auth_on_object: Arc<AtomicUsize>,
        fail_first_with_403: Arc<AtomicUsize>,
        truncate_first_bytes: Arc<AtomicUsize>,
    }

    async fn ctrl_redirect_handler(
        State(st): State<MockR2State>,
        AxumPath(sha): AxumPath<String>,
        headers: HeaderMap,
    ) -> Response {
        assert_eq!(
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer labnode_test_secret"),
            "control_client must send Bearer token"
        );
        assert_eq!(sha, st.expected_sha);
        let hit = st.control_hits.fetch_add(1, Ordering::SeqCst);
        let loc = format!("{}/bucket/goldens/{sha}?sig=v{hit}", st.r2_base);
        (AxumStatus::FOUND, [(header::LOCATION, loc)]).into_response()
    }

    async fn r2_object_handler(State(st): State<MockR2State>, headers: HeaderMap) -> Response {
        if headers.contains_key(header::AUTHORIZATION)
            || headers.contains_key("CF-Access-Client-Id")
        {
            st.saw_auth_on_object.fetch_add(1, Ordering::SeqCst);
        }
        let hit = st.object_hits.fetch_add(1, Ordering::SeqCst);

        // Parse optional Range: bytes=<start>-
        let start: usize = headers
            .get(header::RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|r| r.strip_prefix("bytes="))
            .and_then(|r| r.strip_suffix('-'))
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);

        // Simulate presigned URL expiry (403) on second attempt to verify re-sign + Range resume!
        if st.fail_first_with_403.load(Ordering::SeqCst) > 0 && hit == 1 {
            st.fail_first_with_403.store(0, Ordering::SeqCst);
            return AxumStatus::FORBIDDEN.into_response();
        }

        let total = st.payload.len();
        let mut slice = st.payload[start..].to_vec();

        // Simulate mid-transfer truncation on first attempt!
        let trunc = st.truncate_first_bytes.swap(0, Ordering::SeqCst);
        if trunc > 0 && start == 0 {
            slice.truncate(trunc);
        }

        if start > 0 {
            let end = start + slice.len() - 1;
            let cr = format!("bytes {start}-{end}/{total}");
            (
                AxumStatus::PARTIAL_CONTENT,
                [(header::CONTENT_RANGE, cr)],
                slice,
            )
                .into_response()
        } else {
            (AxumStatus::OK, slice).into_response()
        }
    }

    #[tokio::test]
    async fn r2_302_presigned_range_resume_no_bearer_leak_and_single_flight() {
        let payload = vec![0x5Au8; 64 * 1024];
        let sha = hex::encode(Sha256::digest(&payload));

        // Separate mock object-storage server (different port = different origin).
        let r2_hits = Arc::new(AtomicUsize::new(0));
        let saw_auth = Arc::new(AtomicUsize::new(0));
        let fail_403 = Arc::new(AtomicUsize::new(1));
        let trunc_first = Arc::new(AtomicUsize::new(20 * 1024));

        // Bind object server first so we know its origin URL.
        let r2_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let r2_addr = r2_listener.local_addr().unwrap();
        let r2_origin = format!("http://{r2_addr}");

        let st = MockR2State {
            payload: Arc::new(payload.clone()),
            expected_sha: sha.clone(),
            r2_base: r2_origin.clone(),
            control_hits: Arc::new(AtomicUsize::new(0)),
            object_hits: r2_hits.clone(),
            saw_auth_on_object: saw_auth.clone(),
            fail_first_with_403: fail_403,
            truncate_first_bytes: trunc_first,
        };

        let r2_app = Router::new()
            .route("/bucket/goldens/{sha}", get(r2_object_handler))
            .with_state(st.clone());
        tokio::spawn(async move {
            axum::serve(r2_listener, r2_app).await.unwrap();
        });

        let ctrl_app = Router::new()
            .route("/api/node/artifacts/{sha}", get(ctrl_redirect_handler))
            .with_state(st.clone());
        let ctrl_base = spawn_router(ctrl_app).await;

        let mut client_cfg = ArtifactClientConfig::new(&ctrl_base, "labnode_test_secret");
        client_cfg.cf_service_token = Some(("cid".into(), Zeroizing::new("csec".into())));
        client_cfg.welcome_storage_origin = Some(r2_origin.clone());
        client_cfg.allow_storage_origin = Some(r2_origin);
        client_cfg.retry_min_delay = Duration::from_millis(5);
        client_cfg.retry_max_delay = Duration::from_millis(20);
        let clients = Arc::new(ArtifactHttpClients::new(client_cfg).unwrap());

        let tmp = tempfile::tempdir().unwrap();
        let cache = Arc::new(NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path())));
        let cancel = CancellationToken::new();

        // Fire 4 concurrent pulls for the SAME sha256 -> single-flight deduplication!
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let c = cache.clone();
            let cl = clients.clone();
            let s = sha.clone();
            let tok = cancel.clone();
            let len = payload.len() as u64;
            tasks.push(tokio::spawn(async move {
                c.ensure_artifact(&cl, &s, "qcow2", len, &TransferObserver::noop(), &tok)
                    .await
            }));
        }

        let mut paths = Vec::new();
        for t in tasks {
            paths.push(t.await.unwrap().unwrap());
        }
        for p in &paths {
            assert_eq!(p, &paths[0]);
            assert_eq!(std::fs::read(p).unwrap(), payload);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o444);
            }
        }

        // Zero bearer or CF auth headers ever reached object storage!
        assert_eq!(saw_auth.load(Ordering::SeqCst), 0);
        // Attempt 1: truncated at 20 KiB; Attempt 2: 403 expired; Attempt 3: 206 resume completes.
        // Only ONE caller ran this sequence (3 hits total, NOT 4 * 3 = 12)!
        assert_eq!(st.control_hits.load(Ordering::SeqCst), 3);
        assert_eq!(r2_hits.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn r2_origin_pin_rejects_mismatched_redirect() {
        let payload = b"secret-bytes".to_vec();
        let sha = hex::encode(Sha256::digest(&payload));

        let ctrl_app = Router::new().route(
            "/api/node/artifacts/{sha}",
            get(|| async {
                (
                    AxumStatus::FOUND,
                    [(header::LOCATION, "https://evil.example.com/bucket/obj")],
                )
            }),
        );
        let ctrl_base = spawn_router(ctrl_app).await;

        let mut client_cfg = ArtifactClientConfig::new(&ctrl_base, "labnode_test_secret");
        client_cfg.welcome_storage_origin = Some("https://acct.r2.cloudflarestorage.com".into());
        let clients = ArtifactHttpClients::new(client_cfg).unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let cache = NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path()));
        let err = cache
            .ensure_artifact(
                &clients,
                &sha,
                "qcow2",
                payload.len() as u64,
                &TransferObserver::noop(),
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), "forbidden");
    }

    #[tokio::test]
    async fn localfs_206_range_resume_works_directly_on_control_client() {
        let payload: Vec<u8> = (0..40_000).map(|i| (i % 251) as u8).collect();
        let sha = hex::encode(Sha256::digest(&payload));
        let hits = Arc::new(AtomicUsize::new(0));

        let p_clone = Arc::new(payload.clone());
        let h_clone = hits.clone();
        let ctrl_app = Router::new().route(
            "/api/node/artifacts/{sha}",
            get(move |headers: HeaderMap| {
                let p = p_clone.clone();
                let h = h_clone.clone();
                async move {
                    let n = h.fetch_add(1, Ordering::SeqCst);
                    let start: usize = headers
                        .get(header::RANGE)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|r| r.strip_prefix("bytes="))
                        .and_then(|r| r.strip_suffix('-'))
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    if n == 0 {
                        // First request truncates halfway through.
                        (AxumStatus::OK, p[..16_000].to_vec()).into_response()
                    } else {
                        assert_eq!(start, 16_000);
                        let end = p.len() - 1;
                        let cr = format!("bytes {start}-{end}/{}", p.len());
                        (
                            AxumStatus::PARTIAL_CONTENT,
                            [(header::CONTENT_RANGE, cr)],
                            p[start..].to_vec(),
                        )
                            .into_response()
                    }
                }
            }),
        );
        let ctrl_base = spawn_router(ctrl_app).await;

        let mut client_cfg = ArtifactClientConfig::new(&ctrl_base, "labnode_localfs_token");
        client_cfg.retry_min_delay = Duration::from_millis(5);
        client_cfg.retry_max_delay = Duration::from_millis(10);
        let clients = ArtifactHttpClients::new(client_cfg).unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let cache = NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path()));
        let path = cache
            .ensure_artifact(
                &clients,
                &sha,
                "iso",
                payload.len() as u64,
                &TransferObserver::noop(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), payload);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn local_artifact_dir_sparse_copy_and_symlink_refusal() {
        let tmp = tempfile::tempdir().unwrap();
        let local_dir = tmp.path().join("local-goldens");
        std::fs::create_dir_all(&local_dir).unwrap();

        // Create a sparse file: 4 KiB data, 1 MiB hole, 4 KiB data.
        let mut sparse_data = vec![0u8; 4096 + 1024 * 1024 + 4096];
        sparse_data[..4096].fill(0xAA);
        sparse_data[4096 + 1024 * 1024..].fill(0xBB);
        let sha = hex::encode(Sha256::digest(&sparse_data));

        let src_path = local_dir.join(format!("{sha}.qcow2"));
        {
            use std::io::Seek as _;
            let mut f = File::create(&src_path).unwrap();
            f.write_all(&[0xAA; 4096]).unwrap();
            f.seek(io::SeekFrom::Start(4096 + 1024 * 1024)).unwrap();
            f.write_all(&[0xBB; 4096]).unwrap();
        }
        // Keep src writable (0644) so hardlink is bypassed and we exercise copy_sparse or reflink.
        let mut cfg = ArtifactCacheConfig::new(tmp.path().join("node-data"));
        cfg.local_artifact_dir = Some(local_dir.clone());
        let cache = NodeArtifactCache::new(cfg);

        // Dummy clients (never contacted on local_artifact_dir fast path).
        let clients =
            ArtifactHttpClients::new(ArtifactClientConfig::new("http://127.0.0.1:9", "tok"))
                .unwrap();

        let cached = cache
            .ensure_artifact(
                &clients,
                &sha,
                "qcow2",
                sparse_data.len() as u64,
                &TransferObserver::noop(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(
            !std::fs::symlink_metadata(&cached)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&cached).unwrap(), sparse_data);

        // Symlink inside local_artifact_dir must be strictly refused.
        #[cfg(unix)]
        {
            let target = tmp.path().join("outside.qcow2");
            std::fs::write(&target, b"symlink-target").unwrap();
            let sym_sha = hex::encode(Sha256::digest(b"symlink-target"));
            let sym_path = local_dir.join(format!("{sym_sha}.qcow2"));
            std::os::unix::fs::symlink(&target, &sym_path).unwrap();

            let err = cache
                .ensure_artifact(
                    &clients,
                    &sym_sha,
                    "qcow2",
                    14,
                    &TransferObserver::noop(),
                    &CancellationToken::new(),
                )
                .await
                .unwrap_err();
            assert_eq!(err.code(), "invalid");
            assert!(err.to_string().contains("symlink"), "{err}");
        }
    }

    #[tokio::test]
    async fn safe_lru_eviction_skips_referenced_backing_files_and_busy_locks() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path()));
        std::fs::create_dir_all(cache.cache_dir()).unwrap();

        let sha_ref = "1".repeat(64);
        let sha_busy = "2".repeat(64);
        let sha_old = "3".repeat(64);
        let sha_new = "4".repeat(64);

        let p_ref = cache.artifact_path(&sha_ref, "qcow2").unwrap();
        let p_busy = cache.artifact_path(&sha_busy, "qcow2").unwrap();
        let p_old = cache.artifact_path(&sha_old, "qcow2").unwrap();
        let p_new = cache.artifact_path(&sha_new, "qcow2").unwrap();

        let base_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for (idx, p) in [&p_ref, &p_busy, &p_old, &p_new].iter().enumerate() {
            let mut f = File::create(p).unwrap();
            f.write_all(&vec![idx as u8; 1024]).unwrap();
            f.set_modified(base_time + Duration::from_secs(idx as u64 * 100))
                .unwrap();
        }

        // Hold single-flight lock on sha_busy.
        let _busy_guard = cache.lock_sha256(&sha_busy).await.unwrap();

        let ref_path = p_ref.clone();
        let report = cache
            .evict_lru(3072, move || {
                let mut paths = HashSet::new();
                paths.insert(ref_path.clone());
                Ok((paths, HashSet::new()))
            })
            .await
            .unwrap();

        // p_ref is oldest but referenced -> skipped; p_busy is second oldest but locked -> skipped;
        // p_old is evicted bringing total from 4096 -> 3072 (<= 3072); p_new kept!
        assert_eq!(report.skipped_referenced, 1);
        assert_eq!(report.skipped_busy, 1);
        assert_eq!(report.evicted_files, vec![p_old.clone()]);
        assert_eq!(report.freed_bytes, 1024);
        assert_eq!(report.remaining_bytes, 3072);
        assert!(p_ref.exists());
        assert!(p_busy.exists());
        assert!(!p_old.exists());
        assert!(p_new.exists());
    }

    #[tokio::test]
    async fn pack_artifact_cache_pull_and_lru_eviction() {
        let p1 = b"pack-installer-v1".to_vec();
        let sha1 = hex::encode(Sha256::digest(&p1));
        let p2 = b"pack-installer-v2".to_vec();
        let sha2 = hex::encode(Sha256::digest(&p2));

        let map = Arc::new(HashMap::from([
            (sha1.clone(), p1.clone()),
            (sha2.clone(), p2.clone()),
        ]));
        let app = Router::new().route(
            "/api/node/artifacts/pack/{sha}",
            get(move |AxumPath(sha): AxumPath<String>| {
                let m = map.clone();
                async move {
                    match m.get(&sha) {
                        Some(bytes) => (AxumStatus::OK, bytes.clone()).into_response(),
                        None => AxumStatus::NOT_FOUND.into_response(),
                    }
                }
            }),
        );
        let base = spawn_router(app).await;
        let clients =
            ArtifactHttpClients::new(ArtifactClientConfig::new(&base, "labnode_pack_tok")).unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let cache = NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path()));
        let cancel = CancellationToken::new();

        let f1 = cache
            .ensure_pack_artifact(
                &clients,
                &sha1,
                p1.len() as u64,
                &TransferObserver::noop(),
                &cancel,
            )
            .await
            .unwrap();
        let f2 = cache
            .ensure_pack_artifact(
                &clients,
                &sha2,
                p2.len() as u64,
                &TransferObserver::noop(),
                &cancel,
            )
            .await
            .unwrap();

        // Make f1 older than f2 so LRU evicts f1 first.
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        File::open(&f1).unwrap().set_modified(t0).unwrap();
        File::open(&f2)
            .unwrap()
            .set_modified(t0 + Duration::from_secs(60))
            .unwrap();

        let rep = cache.evict_pack_cache_lru(p2.len() as u64).await.unwrap();
        assert_eq!(rep.evicted_files, vec![f1.clone()]);
        assert!(!f1.exists());
        assert!(f2.exists());
    }

    #[tokio::test]
    async fn sha256_mismatch_discards_part_and_fails() {
        let app = Router::new().route(
            "/api/node/artifacts/{sha}",
            get(|| async { (AxumStatus::OK, b"corrupted-payload".to_vec()) }),
        );
        let base = spawn_router(app).await;
        let clients =
            ArtifactHttpClients::new(ArtifactClientConfig::new(&base, "labnode_tok")).unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let cache = NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path()));
        let want_sha = hex::encode(Sha256::digest(b"expected-payload"));

        let err = cache
            .ensure_artifact(
                &clients,
                &want_sha,
                "qcow2",
                17,
                &TransferObserver::noop(),
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("SHA-256 mismatch"), "{err}");
        assert!(!cache.artifact_path(&want_sha, "qcow2").unwrap().exists());
        assert!(
            !part_path_for(&cache.artifact_path(&want_sha, "qcow2").unwrap()).exists(),
            "corrupted .part must be removed"
        );
    }

    #[test]
    fn dual_client_ssrf_rejects_private_origin_without_opt_in_and_insecure_control() {
        // Non-loopback http:// controller rejected without --insecure-http.
        assert!(
            ArtifactHttpClients::new(ArtifactClientConfig::new("http://192.168.1.10:7610", "tok"))
                .is_err()
        );

        // Even if controller advertises metadata/private storage origin, object_client refuses
        // unless --allow-storage-origin explicitly opted in!
        let mut cfg = ArtifactClientConfig::new("https://lab.example.com", "tok");
        cfg.welcome_storage_origin = Some("https://169.254.169.254".into());
        let clients = ArtifactHttpClients::new(cfg).unwrap();
        assert!(
            clients
                .validate_object_url("https://169.254.169.254/latest/meta-data/")
                .is_err()
        );

        // Non-HTTPS storage origin also refused without opt-in.
        let mut cfg2 = ArtifactClientConfig::new("https://lab.example.com", "tok");
        cfg2.welcome_storage_origin = Some("http://acct.r2.cloudflarestorage.com".into());
        let clients2 = ArtifactHttpClients::new(cfg2).unwrap();
        assert!(
            clients2
                .validate_object_url("http://acct.r2.cloudflarestorage.com/bucket/key")
                .is_err()
        );
    }

    #[tokio::test]
    async fn safe_dns_resolver_remains_active_for_non_matching_origins_when_allow_origin_set() {
        // Operator opts into a specific LAN MinIO origin, while controller advertises a different
        // HTTPS hostname (which could attempt DNS rebinding to loopback/RFC1918/metadata).
        let mut cfg = ArtifactClientConfig::new("https://lab.example.com", "tok");
        cfg.allow_storage_origin = Some("http://10.0.0.5:9000".into());
        cfg.welcome_storage_origin = Some("https://acct.r2.cloudflarestorage.com".into());
        let clients = ArtifactHttpClients::new(cfg).unwrap();

        // Non-matching public HTTPS URL is NOT flagged as explicitly_allowed, so object_request
        // routes through `object_client` (which ALWAYS carries SafeDnsResolver).
        let (_, explicitly_allowed) = clients
            .validate_object_url_with_scope("https://acct.r2.cloudflarestorage.com/bucket/obj")
            .unwrap();
        assert!(!explicitly_allowed);

        // Even with allow_storage_origin set, a different private origin advertised by Welcome
        // is still rejected outright!
        clients.apply_welcome(&WelcomeInfo {
            labd_instance_id: "inst".into(),
            effective_max_vms: None,
            memory_reserve_mib: 0,
            artifact_chunk_bytes: DEFAULT_ARTIFACT_CHUNK_BYTES,
            artifact_storage_origin: Some("https://169.254.169.254".into()),
        });
        assert!(
            clients
                .validate_object_url("https://169.254.169.254/latest/meta-data/")
                .is_err()
        );

        // Verify `object_client` itself enforces SafeDnsResolver (blocks 127.0.0.1 at DNS layer
        // even if a request were sent directly to a local listener).
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let err = clients
            .object_client
            .get(format!("http://localhost:{port}/probe"))
            .send()
            .await
            .unwrap_err();
        assert!(
            err.is_connect() || err.to_string().contains("blocked"),
            "{err}"
        );
    }
}
