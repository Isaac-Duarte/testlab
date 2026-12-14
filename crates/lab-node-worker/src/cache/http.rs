//! Dual-client SSRF-hardened HTTP configuration ([`ArtifactHttpClients`]) separating
//! authenticated controller requests (`control_client`) from zero-auth object storage
//! requests (`object_client` with [`SafeDnsResolver`]).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use backon::{BackoffBuilder as _, ExponentialBuilder};
use futures_util::StreamExt as _;
use lab_core::{ApiError, LabError, LabResult};
use reqwest::StatusCode;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use lab_node_proto::WelcomeInfo;
pub use lab_node_proto::is_loopback_host;
use lab_node_proto::protocol::DEFAULT_ARTIFACT_CHUNK_BYTES;
use lab_node_proto::util::{read_unpoison, write_unpoison};
use lab_ssrf::{SafeDnsResolver, validate_storage_origin, validate_url_syntax};

const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(120);
const HTTP_USER_AGENT: &str = concat!("lab-node/", env!("CARGO_PKG_VERSION"));
const DEFAULT_MAX_RETRIES: usize = 5;
const DEFAULT_RETRY_MIN_DELAY: Duration = Duration::from_millis(250);
const DEFAULT_RETRY_MAX_DELAY: Duration = Duration::from_secs(10);
/// Upper cap on honored `Retry-After` delays (seconds) to avoid stalling indefinitely on bogus headers.
const MAX_RETRY_AFTER_SECS: u64 = 60;

/// Parse a numeric `Retry-After` header value (RFC 9110 delta-seconds), capped at
/// [`MAX_RETRY_AFTER_SECS`]. Invalid, empty, or negative values return `None`.
pub(crate) fn parse_retry_after_value(raw: &str) -> Option<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let secs = trimmed.parse::<u64>().ok()?;
    Some(Duration::from_secs(secs.min(MAX_RETRY_AFTER_SECS)))
}

/// Extract and parse a numeric `Retry-After` header from an HTTP response's [`reqwest::header::HeaderMap`].
pub(crate) fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_retry_after_value)
}

/// Configuration for [`ArtifactHttpClients`]'s dual-client SSRF boundary (§8.2).
#[derive(Clone)]
pub struct ArtifactClientConfig {
    /// Controller HTTP(S) base URL (e.g. `https://testlab.example.com` or `http://127.0.0.1:7610`).
    pub server_url: String,
    /// Persistent node bearer token (`labnode_...`), sent ONLY on `control_client`.
    pub token: Zeroizing<String>,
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
///    sends `Authorization: Bearer labnode_...`, and uses
///    `redirect::Policy::none()` so `302` presigned redirects never leak bearer credentials.
/// 2. `object_client`: zero auth headers, `redirect::Policy::none()`, HTTPS-only, and ALWAYS
///    wired with [`SafeDnsResolver`]. A separate `local_object_client` (still zero auth headers
///    and `redirect::Policy::none()`) is used **only** for URLs whose `(scheme, host, port)`
///    matches both `Welcome.artifact_storage_origin` and the operator's explicit
///    `--allow-storage-origin` opt-in.
pub struct ArtifactHttpClients {
    server_base: String,
    token: Zeroizing<String>,
    allow_storage_origin: Option<String>,
    welcome_storage_origin: RwLock<Option<String>>,
    artifact_chunk_bytes: AtomicU64,
    control_client: reqwest::Client,
    pub(super) object_client: reqwest::Client,
    local_object_client: Option<reqwest::Client>,
    max_retries: usize,
    retry_min_delay: Duration,
    retry_max_delay: Duration,
}

impl ArtifactHttpClients {
    /// Construct and validate the dual `control_client` + `object_client` pair.
    pub fn new(cfg: ArtifactClientConfig) -> LabResult<Self> {
        let server_base = validate_control_base_url(&cfg.server_url, cfg.insecure_http)?;
        let allow_storage_origin = cfg
            .allow_storage_origin
            .as_deref()
            .map(validate_origin_url)
            .transpose()?;

        let control_client = build_client(cfg.ca_cert.as_deref(), false, None)?;
        // SafeDnsResolver is ALWAYS wired on `object_client`. Only URLs explicitly matching
        // `--allow-storage-origin` are routed to `local_object_client`.
        let object_client = build_client(cfg.ca_cert.as_deref(), true, None)?;
        let local_object_client = if allow_storage_origin.is_some() {
            Some(build_client(cfg.ca_cert.as_deref(), false, None)?)
        } else {
            None
        };

        Ok(Self {
            server_base,
            token: cfg.token,
            allow_storage_origin,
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
        let mut guard = write_unpoison(&self.welcome_storage_origin);
        (*guard).clone_from(&welcome.artifact_storage_origin);
        if welcome.artifact_chunk_bytes > 0 {
            self.artifact_chunk_bytes
                .store(welcome.artifact_chunk_bytes, Ordering::Relaxed);
        }
    }

    /// Current pinned `Welcome.artifact_storage_origin`, if advertised by `labd`.
    pub fn welcome_storage_origin(&self) -> Option<String> {
        read_unpoison(&self.welcome_storage_origin).clone()
    }

    /// Effective chunk/part size in bytes (defaults to 64 MiB).
    pub fn artifact_chunk_bytes(&self) -> u64 {
        self.artifact_chunk_bytes.load(Ordering::Relaxed)
    }

    /// Controller HTTP(S) base URL without trailing slash.
    pub fn server_base(&self) -> &str {
        &self.server_base
    }

    /// Build a controller request on `control_client` with `Authorization: Bearer ...`
    /// (marked sensitive so it is never logged).
    pub fn control_request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let url = format!("{}/{}", self.server_base, path.trim_start_matches('/'));
        let bearer = Zeroizing::new(format!("Bearer {}", self.token.as_str()));
        let mut req = self.control_client.request(method, url);
        if let Ok(mut val) = HeaderValue::from_str(&bearer) {
            val.set_sensitive(true);
            req = req.header(AUTHORIZATION, val);
        } else {
            req = req.header(AUTHORIZATION, bearer.as_str());
        }
        req
    }

    /// Validate a presigned object URL against `Welcome.artifact_storage_origin` (and optional
    /// `--allow-storage-origin`) and return the parsed URL if permitted.
    pub fn validate_object_url(&self, raw_url: &str) -> LabResult<reqwest::Url> {
        self.validate_object_url_with_scope(raw_url)
            .map(|(url, _)| url)
    }

    pub(super) fn validate_object_url_with_scope(
        &self,
        raw_url: &str,
    ) -> LabResult<(reqwest::Url, bool)> {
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

/// Build a controller HTTP client (`redirect::Policy::none()`, explicit connect/read/request
/// timeouts, optional `--ca-cert` PEM bundle) so `Authorization: Bearer ...` never leaks on
/// `302` redirects.
pub fn build_control_client(
    ca_cert: Option<&Path>,
    request_timeout: Option<Duration>,
) -> LabResult<reqwest::Client> {
    build_client(ca_cert, false, request_timeout)
}

/// Attach optional custom PEM root CA certificates from `ca_cert` and finalize a `reqwest::Client`.
pub fn build_client_with_ca(
    mut builder: reqwest::ClientBuilder,
    ca_cert: Option<&Path>,
) -> LabResult<reqwest::Client> {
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

/// Return the effective retry delay respecting an optional `Retry-After` lower bound.
pub fn effective_retry_delay(backoff_delay: Duration, retry_after: Option<Duration>) -> Duration {
    retry_after.map_or(backoff_delay, |ra| backoff_delay.max(ra))
}

/// Sleep for `delay` unless `cancel` triggers first.
pub async fn sleep_cancellable(
    delay: Duration,
    cancel: &CancellationToken,
    cancel_msg: &str,
) -> LabResult<()> {
    tokio::select! {
        () = tokio::time::sleep(delay) => Ok(()),
        () = cancel.cancelled() => Err(LabError::backend(cancel_msg, None)),
    }
}

/// Stream an HTTP response body up to `max_bytes`, failing if the cap is exceeded or cancelled.
pub async fn read_bounded_body(
    resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
    cancel: &CancellationToken,
) -> LabResult<Vec<u8>> {
    if let Some(cl) = resp.content_length()
        && cl > max_bytes as u64
    {
        return Err(LabError::invalid(
            format!("{label} exceeds maximum allowed size ({max_bytes} bytes)"),
            None,
        ));
    }
    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    loop {
        let next = tokio::select! {
            () = cancel.cancelled() => return Err(LabError::backend(format!("{label} download cancelled"), None)),
            item = stream.next() => item,
        };
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.map_err(|e| {
            LabError::backend(format!("failed streaming {label} response body: {e}"), None)
        })?;
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(LabError::invalid(
                format!("{label} exceeds maximum allowed size ({max_bytes} bytes)"),
                None,
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Best-effort read up to `max_bytes` of an HTTP error response body as lossy UTF-8.
pub async fn read_bounded_error_body(
    mut resp: reqwest::Response,
    max_bytes: usize,
    cancel: &CancellationToken,
) -> String {
    let mut out = Vec::new();
    loop {
        let next = tokio::select! {
            chunk = resp.chunk() => chunk,
            () = cancel.cancelled() => break,
        };
        match next {
            Ok(Some(bytes)) => {
                let room = max_bytes.saturating_sub(out.len());
                if room == 0 {
                    break;
                }
                out.extend_from_slice(&bytes[..bytes.len().min(room)]);
                if out.len() >= max_bytes {
                    break;
                }
            }
            Ok(None) | Err(_) => break,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Format a non-2xx controller response into a clean [`LabError`], parsing structured
/// [`ApiError`] JSON when present so raw JSON never leaks into user-facing UI errors.
pub fn format_controller_error(action: &str, status: StatusCode, body: &str) -> LabError {
    const MAX_SNIPPET: usize = 256;
    let trimmed = body.trim();
    if let Ok(api) = serde_json::from_str::<ApiError>(trimmed) {
        let message = api.message.trim();
        if !message.is_empty() {
            let hint = api.hint.as_deref().map(str::trim).filter(|h| !h.is_empty());
            return LabError::backend(format!("{action} ({status}): {message}"), hint);
        }
    }
    if trimmed.is_empty() {
        return LabError::backend(format!("{action} ({status})"), None);
    }
    let collapsed: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    let snippet = if collapsed.len() <= MAX_SNIPPET {
        collapsed
    } else {
        let mut end = MAX_SNIPPET;
        while end > 0 && !collapsed.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &collapsed[..end])
    };
    LabError::backend(format!("{action} ({status}): {snippet}"), None)
}

fn build_client(
    ca_cert: Option<&Path>,
    use_safe_dns: bool,
    request_timeout: Option<Duration>,
) -> LabResult<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .read_timeout(HTTP_READ_TIMEOUT)
        .user_agent(HTTP_USER_AGENT);

    if let Some(timeout) = request_timeout {
        builder = builder.timeout(timeout);
    }

    if use_safe_dns {
        builder = builder.dns_resolver(Arc::new(SafeDnsResolver)).no_proxy();
    }

    build_client_with_ca(builder, ca_cert)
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

/// Validate and normalize an explicit storage origin (`https://host[:port]` or
/// `http://host[:port]` with no embedded credentials, path, query, or fragment).
pub fn validate_origin_url(origin: &str) -> LabResult<String> {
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
    if parsed.host_str().is_none() {
        return Err(LabError::invalid(
            format!("Storage origin {origin:?} is missing a host"),
            None,
        ));
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || (parsed.path() != "/" && !parsed.path().is_empty())
    {
        return Err(LabError::invalid(
            "Storage origin must be a bare scheme://host[:port] without credentials, path, or query",
            None,
        ));
    }
    Ok(parsed.as_str().trim_end_matches('/').to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_and_origin_validation_normalize_and_reject_unsafe_inputs() {
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("::1"));
        assert!(is_loopback_host("[::1]"));
        assert!(is_loopback_host("LOCALHOST"));
        assert!(!is_loopback_host("10.0.0.1"));
        assert!(!is_loopback_host("example.com"));

        assert_eq!(
            validate_origin_url("HTTPS://Storage.Example:8443/").unwrap(),
            "https://storage.example:8443"
        );
        assert!(validate_origin_url("https://storage.example/bucket").is_err());
        assert!(validate_origin_url("https://storage.example?foo=bar").is_err());
        assert!(validate_origin_url("https://user:pass@storage.example").is_err());
        assert!(validate_origin_url("ftp://storage.example").is_err());
    }

    #[test]
    fn control_request_marks_auth_header_sensitive() {
        let cfg = ArtifactClientConfig::new("http://127.0.0.1:7610", "labnode_secret_token");
        let clients = ArtifactHttpClients::new(cfg).unwrap();
        let req = clients
            .control_request(reqwest::Method::GET, "/api/health")
            .build()
            .unwrap();
        assert!(
            req.headers()
                .get(AUTHORIZATION)
                .is_some_and(HeaderValue::is_sensitive)
        );
    }

    #[test]
    fn parse_retry_after_handles_valid_capped_and_invalid_values() {
        assert_eq!(parse_retry_after_value("0"), Some(Duration::from_secs(0)));
        assert_eq!(parse_retry_after_value("3"), Some(Duration::from_secs(3)));
        assert_eq!(
            parse_retry_after_value("  15  "),
            Some(Duration::from_secs(15))
        );
        assert_eq!(parse_retry_after_value("60"), Some(Duration::from_secs(60)));
        assert_eq!(
            parse_retry_after_value("9999"),
            Some(Duration::from_secs(MAX_RETRY_AFTER_SECS))
        );
        assert_eq!(parse_retry_after_value(""), None);
        assert_eq!(parse_retry_after_value("   "), None);
        assert_eq!(parse_retry_after_value("-3"), None);
        assert_eq!(parse_retry_after_value("+3"), None);
        assert_eq!(parse_retry_after_value("3.5"), None);
        assert_eq!(
            parse_retry_after_value("Wed, 21 Oct 2026 07:28:00 GMT"),
            None
        );

        let mut headers = reqwest::header::HeaderMap::new();
        assert_eq!(parse_retry_after(&headers), None);
        headers.insert(reqwest::header::RETRY_AFTER, HeaderValue::from_static("4"));
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(4)));
    }
}
