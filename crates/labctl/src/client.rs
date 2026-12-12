//! Thin HTTP client for `labd`'s JSON API (`/api/*`).
//!
//! Every non-2xx response is decoded into [`ClientError::Api`] carrying `labd`'s [`ApiError`]
//! message and hint verbatim, while transport failures become [`ClientError::Unreachable`].

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use lab_core::{
    ApiError, CatalogResponse, ClipboardRequest, ClipboardResponse, CloneMachineRequest,
    ConsoleRecording, CreateJoinTokenRequest, CreateJoinTokenResponse, CreateMachineRequest,
    CreateMachineResponse, DrainNodeVmsRequest, DrainNodeVmsResponse, GuestExecRequest,
    GuestExecResponse, GuestPullFileRequest, GuestPullFileResponse, GuestPushFileRequest,
    HostCapacity, Image, InstallPackRequest, Job, JobLogLine, Machine, MachineLogin,
    MachinePackDetail, MakeImageRequest, MakeImageResponse, MouseRequest, MouseResponse,
    NetworkCondition, NetworkOptions, NodeInfo, NodeJoinTokenInfo, OsFamily, PackArtifactInfo,
    PackProfile, PackSyncResponse, ResizeMachineRequest, RunPackActionRequest, RunRunbookRequest,
    RunbookRunResult, RunbookScript, ScreenshotFormat, SendKeysRequest, SendKeysResponse, Snapshot,
    SoftwarePack, SoftwarePackSummary, StartUploadRequest, UiTreeRequest, UiTreeResponse,
    UnlockGuestResponse, UpdateMachineRequest, UpdateNodeRequest, UploadPurpose, User,
    WaitGuestRequest, WaitGuestResponse, WarmCacheRequest, WarmCacheResponse,
};
pub use lab_mcp::error::{ClientError, ClientResult};
pub use lab_mcp::helpers::{encode_segment, is_finished, resolve_image, resolve_machine};
use lab_mcp::{ApiTransport, BinaryResponse, HttpMethod};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;

pub const DEFAULT_URL: &str = "http://127.0.0.1:7610";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Optional authentication and TLS settings used by [`Client`] on every request.
#[derive(Debug, Clone, Default)]
pub struct ClientAuth {
    /// Bearer API token (`Authorization: Bearer <token>`).
    pub token: Option<String>,
    /// Cloudflare Access Service Token Client ID (`CF-Access-Client-Id`).
    pub cf_client_id: Option<String>,
    /// Cloudflare Access Service Token Client Secret (`CF-Access-Client-Secret`).
    pub cf_client_secret: Option<String>,
    /// Optional path to an extra PEM CA bundle (merged with OS native roots via `rustls-platform-verifier`).
    pub ca_cert: Option<PathBuf>,
}

/// Collect optional extra CA PEM bundle paths from config and standard corporate TLS env vars
/// (`LABCTL_CA_CERT`, `SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS`).
fn extra_ca_paths(explicit: Option<&PathBuf>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut push = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !paths.contains(&p) {
            paths.push(p);
        }
    };
    if let Some(p) = explicit {
        push(p.clone());
    }
    for var in ["LABCTL_CA_CERT", "SSL_CERT_FILE", "NODE_EXTRA_CA_CERTS"] {
        if let Some(val) = std::env::var_os(var)
            && !val.is_empty()
        {
            push(PathBuf::from(val));
        }
    }
    paths
}

pub(crate) fn load_extra_ca_certs(
    explicit: Option<&PathBuf>,
) -> ClientResult<Vec<reqwest::Certificate>> {
    let mut certs = Vec::new();
    for path in extra_ca_paths(explicit) {
        let pem = std::fs::read(&path).map_err(|e| {
            ClientError::local(
                format!("can't read CA certificate bundle {}: {e}", path.display()),
                Some("Check LABCTL_CA_CERT, SSL_CERT_FILE, NODE_EXTRA_CA_CERTS, or ca_cert in ~/.config/labctl/config.toml."),
            )
        })?;
        let parsed = reqwest::Certificate::from_pem_bundle(&pem).map_err(|e| {
            ClientError::local(
                format!("invalid PEM CA certificate bundle {}: {e}", path.display()),
                Some("Provide one or more PEM-encoded X.509 certificates (-----BEGIN CERTIFICATE-----)."),
            )
        })?;
        if parsed.is_empty() {
            return Err(ClientError::local(
                format!(
                    "invalid PEM CA certificate bundle {}: no PEM certificates found",
                    path.display()
                ),
                Some(
                    "Provide one or more PEM-encoded X.509 certificates (-----BEGIN CERTIFICATE-----).",
                ),
            ));
        }
        certs.extend(parsed);
    }
    Ok(certs)
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base: String,
    auth: ClientAuth,
}

impl Client {
    pub fn new(base_url: &str) -> ClientResult<Self> {
        Self::with_auth(base_url, ClientAuth::default())
    }

    /// Construct an HTTP client using `rustls` with OS native root certificates
    /// (`rustls-platform-verifier`), merged with any extra PEM CA bundles configured via
    /// `auth.ca_cert`, `LABCTL_CA_CERT`, `SSL_CERT_FILE`, or `NODE_EXTRA_CA_CERTS`.
    pub fn with_auth(base_url: &str, auth: ClientAuth) -> ClientResult<Self> {
        let extra_certs = load_extra_ca_certs(auth.ca_cert.as_ref())?;
        let mut builder = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("labctl/", env!("CARGO_PKG_VERSION")));
        if !extra_certs.is_empty() {
            builder = builder.tls_certs_merge(extra_certs);
        }
        let http = builder
            .build()
            .map_err(|e| ClientError::local(format!("can't set up HTTP: {e}"), None))?;
        Ok(Self {
            http,
            base: base_url.trim_end_matches('/').to_owned(),
            auth,
        })
    }

    fn apply_auth(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(tok) = self.auth.token.as_deref().filter(|s| !s.is_empty()) {
            req = req.header(reqwest::header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        if let Some(id) = self.auth.cf_client_id.as_deref().filter(|s| !s.is_empty()) {
            req = req.header("CF-Access-Client-Id", id);
        }
        if let Some(secret) = self
            .auth
            .cf_client_secret
            .as_deref()
            .filter(|s| !s.is_empty())
        {
            req = req.header("CF-Access-Client-Secret", secret);
        }
        req
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// Build a raw authenticated request to a `labd` API path (used by resumable chunked uploads).
    pub(crate) fn raw_request(
        &self,
        method: reqwest::Method,
        path: &str,
    ) -> reqwest::RequestBuilder {
        let url = format!("{}{path}", self.base);
        self.apply_auth(self.http.request(method, &url))
    }

    /// Build a zero-auth HTTP client (`redirect::Policy::none()`, no `Authorization` or
    /// `CF-Access-*` headers) for direct `PUT` requests to presigned object-storage URLs.
    pub(crate) fn object_http_client(&self) -> ClientResult<reqwest::Client> {
        let extra_certs = load_extra_ca_certs(self.auth.ca_cert.as_ref())?;
        let mut builder = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("labctl/", env!("CARGO_PKG_VERSION")));
        if !extra_certs.is_empty() {
            builder = builder.tls_certs_merge(extra_certs);
        }
        builder.build().map_err(|e| {
            ClientError::local(
                format!("can't set up object storage HTTP client: {e}"),
                None,
            )
        })
    }

    /// Send a request and return the raw JSON body (or `Null` for an empty 2xx body).
    pub async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> ClientResult<Value> {
        self.request_with_timeout(method, path, body, None).await
    }

    async fn request_with_timeout(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        timeout: Option<Duration>,
    ) -> ClientResult<Value> {
        let url = format!("{}{path}", self.base);
        let mut req = self.apply_auth(self.http.request(method, &url));
        if let Some(t) = timeout {
            req = req.timeout(t);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.map_err(|e| ClientError::Unreachable {
            url: self.base.clone(),
            detail: if e.is_connect() {
                "connection refused".into()
            } else if e.is_timeout() {
                "timed out".into()
            } else {
                e.to_string()
            },
        })?;
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(|e| ClientError::Unreachable {
            url: self.base.clone(),
            detail: format!("reading the response failed: {e}"),
        })?;
        if !status.is_success() {
            let error = serde_json::from_slice::<ApiError>(&bytes).unwrap_or_else(|_| ApiError {
                code: format!("http_{}", status.as_u16()),
                message: format!("labd answered HTTP {status} without an error body"),
                hint: Some("Check that --url points at labd (not another service).".into()),
                field: None,
            });
            return Err(ClientError::Api {
                status: status.as_u16(),
                error,
            });
        }
        if bytes.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&bytes).map_err(|e| {
            ClientError::local(
                format!("labd sent a response labctl doesn't understand: {e}"),
                Some("labctl and labd may be different versions."),
            )
        })
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> ClientResult<(T, Value)> {
        self.call_with_timeout(method, path, body, None).await
    }

    async fn call_with_timeout<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        timeout: Option<Duration>,
    ) -> ClientResult<(T, Value)> {
        let raw = self
            .request_with_timeout(method, path, body, timeout)
            .await?;
        let typed = serde_json::from_value(raw.clone()).map_err(|e| {
            ClientError::local(
                format!("labd sent a response labctl doesn't understand: {e}"),
                Some("labctl and labd may be different versions."),
            )
        })?;
        Ok((typed, raw))
    }

    /// GET returning both the typed value and the raw JSON (for `--json`).
    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> ClientResult<(T, Value)> {
        self.call(reqwest::Method::GET, path, None).await
    }

    pub async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        body: Option<Value>,
    ) -> ClientResult<(T, Value)> {
        self.call(reqwest::Method::POST, path, body).await
    }

    /// `POST` with an explicit per-request timeout (e.g., long-running upload `/complete`).
    pub(crate) async fn post_with_timeout<T: DeserializeOwned>(
        &self,
        path: &str,
        body: Option<Value>,
        timeout: Duration,
    ) -> ClientResult<(T, Value)> {
        self.call_with_timeout(reqwest::Method::POST, path, body, Some(timeout))
            .await
    }

    pub async fn put<T: DeserializeOwned>(
        &self,
        path: &str,
        body: Value,
    ) -> ClientResult<(T, Value)> {
        self.call(reqwest::Method::PUT, path, Some(body)).await
    }

    pub async fn patch<T: DeserializeOwned>(
        &self,
        path: &str,
        body: Value,
    ) -> ClientResult<(T, Value)> {
        self.call(reqwest::Method::PATCH, path, Some(body)).await
    }

    pub async fn delete<T: DeserializeOwned>(
        &self,
        path: &str,
        body: Option<Value>,
    ) -> ClientResult<(T, Value)> {
        self.call(reqwest::Method::DELETE, path, body).await
    }

    pub async fn catalog(&self) -> ClientResult<(CatalogResponse, Value)> {
        self.get("/api/catalog").await
    }

    pub async fn images(&self) -> ClientResult<(Vec<Image>, Value)> {
        self.get("/api/images").await
    }

    pub async fn register_image(&self, catalog_id: &str, path: &str) -> ClientResult<(Job, Value)> {
        let body = json!({ "catalog_id": catalog_id, "path": path });
        self.post("/api/images/register", Some(body)).await
    }

    /// Upload a local ISO file into `labd`'s image library using the 64 MiB resumable upload API
    /// (`/api/images/uploads/*`, supporting both R2 `presigned_multipart` and `LocalFS` `chunked`).
    pub async fn upload_iso_file(
        &self,
        catalog_id: &str,
        file_path: &Path,
    ) -> ClientResult<(Image, Value)> {
        let req = StartUploadRequest {
            purpose: UploadPurpose::Iso,
            size_bytes: 0,
            sha256: None,
            grant_id: None,
            catalog_id: Some(catalog_id.to_owned()),
            pack_id: None,
            profile_id: None,
            os: None,
            file_name: None,
        };
        crate::upload::upload_resumable(self, "/api/images/uploads", file_path, req).await
    }

    pub async fn download_image(&self, catalog_id: &str) -> ClientResult<(Job, Value)> {
        self.post(
            "/api/images/download",
            Some(json!({ "catalog_id": catalog_id })),
        )
        .await
    }

    pub async fn build_image(
        &self,
        catalog_id: &str,
        keep_vm_on_failure: bool,
    ) -> ClientResult<(Job, Value)> {
        let body = json!({ "catalog_id": catalog_id, "keep_vm_on_failure": keep_vm_on_failure });
        self.post("/api/images/build", Some(body)).await
    }

    /// A build job's log (plain text).
    pub async fn build_log(&self, job: Uuid) -> ClientResult<String> {
        let bytes = self.download(&format!("/api/images/logs/{job}")).await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub async fn packs(&self) -> ClientResult<(Vec<SoftwarePackSummary>, Value)> {
        self.get("/api/packs").await
    }

    pub async fn pack(&self, id: Uuid) -> ClientResult<(SoftwarePack, Value)> {
        self.get(&format!("/api/packs/{id}")).await
    }

    pub async fn import_pack_toml(&self, toml: &str) -> ClientResult<(SoftwarePack, Value)> {
        let url = format!("{}/api/packs/import", self.base);
        let req = self
            .apply_auth(self.http.post(&url))
            .header(reqwest::header::CONTENT_TYPE, "application/toml")
            .body(toml.to_owned());
        let resp = req.send().await.map_err(|e| ClientError::Unreachable {
            url: self.base.clone(),
            detail: e.to_string(),
        })?;
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(|e| ClientError::Unreachable {
            url: self.base.clone(),
            detail: format!("reading response failed: {e}"),
        })?;
        if !status.is_success() {
            let error = serde_json::from_slice::<ApiError>(&bytes).unwrap_or_else(|_| ApiError {
                code: format!("http_{}", status.as_u16()),
                message: format!("labd answered HTTP {status}"),
                hint: None,
                field: None,
            });
            return Err(ClientError::Api {
                status: status.as_u16(),
                error,
            });
        }
        let raw: Value = serde_json::from_slice(&bytes)
            .map_err(|e| ClientError::local(format!("labd returned invalid JSON: {e}"), None))?;
        let pack: SoftwarePack = serde_json::from_value(raw.clone()).map_err(|e| {
            ClientError::local(format!("labd returned an unexpected shape: {e}"), None)
        })?;
        Ok((pack, raw))
    }

    pub async fn export_pack_toml(&self, id: Uuid) -> ClientResult<String> {
        let bytes = self.download(&format!("/api/packs/{id}/export")).await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub async fn sync_packs(&self) -> ClientResult<(PackSyncResponse, Value)> {
        self.post("/api/packs/sync", None).await
    }

    /// Upload a local software pack installer artifact (up to 2 GiB, optional `profile_id`) using
    /// the 64 MiB resumable upload API (`/api/packs/uploads/*`).
    pub async fn upload_pack_artifact_file(
        &self,
        pack_id: Uuid,
        profile_id: Option<Uuid>,
        os: OsFamily,
        file_path: &Path,
    ) -> ClientResult<(PackArtifactInfo, Value)> {
        let req = StartUploadRequest {
            purpose: UploadPurpose::PackArtifact,
            size_bytes: 0,
            sha256: None,
            grant_id: None,
            catalog_id: None,
            pack_id: Some(pack_id),
            profile_id,
            os: Some(os),
            file_name: None,
        };
        crate::upload::upload_resumable(self, "/api/packs/uploads", file_path, req).await
    }

    pub async fn pack_profiles(
        &self,
        pack_id: Option<Uuid>,
    ) -> ClientResult<(Vec<PackProfile>, Value)> {
        let path = match pack_id {
            Some(pid) => format!("/api/pack-profiles?pack_id={pid}"),
            None => "/api/pack-profiles".to_owned(),
        };
        self.get(&path).await
    }

    pub async fn pack_profile(&self, id: Uuid) -> ClientResult<(PackProfile, Value)> {
        self.get(&format!("/api/pack-profiles/{id}")).await
    }

    pub async fn machine_packs(
        &self,
        machine: Uuid,
    ) -> ClientResult<(Vec<MachinePackDetail>, Value)> {
        self.get(&format!("/api/machines/{machine}/packs")).await
    }

    pub async fn install_pack(
        &self,
        machine: Uuid,
        pack_id: Uuid,
        req: &InstallPackRequest,
    ) -> ClientResult<(Job, Value)> {
        let body = serde_json::to_value(req).map_err(|e| {
            ClientError::local(format!("couldn't encode install request: {e}"), None)
        })?;
        self.post(
            &format!("/api/machines/{machine}/packs/{pack_id}/install"),
            Some(body),
        )
        .await
    }

    pub async fn uninstall_pack(&self, machine: Uuid, pack_id: Uuid) -> ClientResult<(Job, Value)> {
        self.post(
            &format!("/api/machines/{machine}/packs/{pack_id}/uninstall"),
            None,
        )
        .await
    }

    pub async fn check_pack_health(
        &self,
        machine: Uuid,
        pack_id: Uuid,
    ) -> ClientResult<(Job, Value)> {
        self.post(
            &format!("/api/machines/{machine}/packs/{pack_id}/check"),
            None,
        )
        .await
    }

    pub async fn collect_pack_logs(
        &self,
        machine: Uuid,
        pack_id: Uuid,
    ) -> ClientResult<(Job, Value)> {
        self.post(
            &format!("/api/machines/{machine}/packs/{pack_id}/logs"),
            None,
        )
        .await
    }

    pub async fn run_pack_action(
        &self,
        machine: Uuid,
        pack_id: Uuid,
        action_slug: &str,
        req: &RunPackActionRequest,
    ) -> ClientResult<(Job, Value)> {
        let body = serde_json::to_value(req).map_err(|e| {
            ClientError::local(format!("couldn't encode action request: {e}"), None)
        })?;
        let seg = encode_segment(action_slug);
        self.post(
            &format!("/api/machines/{machine}/packs/{pack_id}/actions/{seg}"),
            Some(body),
        )
        .await
    }

    pub async fn runbooks(&self) -> ClientResult<(Vec<RunbookScript>, Value)> {
        self.get("/api/runbooks").await
    }

    pub async fn run_runbook(
        &self,
        machine: Uuid,
        slug: &str,
        req: &RunRunbookRequest,
    ) -> ClientResult<(Job, Value)> {
        let body = serde_json::to_value(req).map_err(|e| {
            ClientError::local(format!("couldn't encode runbook request: {e}"), None)
        })?;
        let seg = encode_segment(slug);
        self.post(
            &format!("/api/machines/{machine}/runbooks/{seg}/run"),
            Some(body),
        )
        .await
    }

    pub async fn runbook_result(
        &self,
        machine: Uuid,
        job: Uuid,
    ) -> ClientResult<(RunbookRunResult, Value)> {
        self.get(&format!("/api/machines/{machine}/runbooks/runs/{job}"))
            .await
    }

    pub async fn runbook_bundle_zip(&self, machine: Uuid, job: Uuid) -> ClientResult<Vec<u8>> {
        self.download_with_timeout(
            &format!("/api/machines/{machine}/runbooks/bundles/{job}"),
            Some(Duration::from_secs(120)),
        )
        .await
    }

    /// GET a binary body (e.g. a logs zip) under the API.
    pub async fn download(&self, path: &str) -> ClientResult<Vec<u8>> {
        self.download_with_timeout(path, None).await
    }

    async fn download_with_timeout(
        &self,
        path: &str,
        timeout: Option<Duration>,
    ) -> ClientResult<Vec<u8>> {
        self.download_with_headers(path, timeout)
            .await
            .map(|r| r.bytes)
    }

    async fn download_with_headers(
        &self,
        path: &str,
        timeout: Option<Duration>,
    ) -> ClientResult<BinaryResponse> {
        let url = format!("{}{path}", self.base);
        let mut req = self.apply_auth(self.http.get(&url));
        if let Some(t) = timeout {
            req = req.timeout(t);
        }
        let resp = req.send().await.map_err(|e| ClientError::Unreachable {
            url: self.base.clone(),
            detail: e.to_string(),
        })?;
        let status = resp.status();
        let headers = resp
            .headers()
            .iter()
            .filter_map(|(k, v)| {
                v.to_str()
                    .ok()
                    .map(|val| (k.as_str().to_ascii_lowercase(), val.to_owned()))
            })
            .collect();
        let bytes = resp.bytes().await.map_err(|e| ClientError::Unreachable {
            url: self.base.clone(),
            detail: format!("reading the download failed: {e}"),
        })?;
        if !status.is_success() {
            let error = serde_json::from_slice::<ApiError>(&bytes).unwrap_or_else(|_| ApiError {
                code: format!("http_{}", status.as_u16()),
                message: format!("labd answered HTTP {status}"),
                hint: None,
                field: None,
            });
            return Err(ClientError::Api {
                status: status.as_u16(),
                error,
            });
        }
        Ok(BinaryResponse {
            bytes: bytes.to_vec(),
            headers,
        })
    }

    /// Download a machine's collected software pack logs zip (`GET /api/machines/{id}/packs/{pack_id}/logs/{job_id}`).
    pub async fn pack_logs_zip(
        &self,
        machine: Uuid,
        pack_id: Uuid,
        job: Uuid,
    ) -> ClientResult<Vec<u8>> {
        self.download_with_timeout(
            &format!("/api/machines/{machine}/packs/{pack_id}/logs/{job}"),
            Some(Duration::from_secs(120)),
        )
        .await
    }

    pub async fn login(&self, machine: Uuid) -> ClientResult<(MachineLogin, Value)> {
        self.get(&format!("/api/machines/{machine}/login")).await
    }

    pub async fn me(&self) -> ClientResult<(User, Value)> {
        self.get("/api/me").await
    }

    pub async fn machines(&self, all: bool) -> ClientResult<(Vec<Machine>, Value)> {
        self.machines_filtered(all, None).await
    }

    pub async fn machines_filtered(
        &self,
        all: bool,
        node_id: Option<&str>,
    ) -> ClientResult<(Vec<Machine>, Value)> {
        let mut params = Vec::new();
        if all {
            params.push("all=true".to_owned());
        }
        if let Some(node) = node_id.filter(|s| !s.is_empty()) {
            params.push(format!("node_id={}", encode_segment(node)));
        }
        let path = if params.is_empty() {
            "/api/machines".to_owned()
        } else {
            format!("/api/machines?{}", params.join("&"))
        };
        self.get(&path).await
    }

    pub async fn machine(&self, id: Uuid) -> ClientResult<(Machine, Value)> {
        self.get(&format!("/api/machines/{id}")).await
    }

    pub async fn create_machine(
        &self,
        req: &CreateMachineRequest,
    ) -> ClientResult<(CreateMachineResponse, Value)> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.post("/api/machines", Some(body)).await
    }

    pub async fn update_machine(
        &self,
        id: Uuid,
        req: &UpdateMachineRequest,
    ) -> ClientResult<(Machine, Value)> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.patch(&format!("/api/machines/{id}"), body).await
    }

    pub async fn delete_machine(&self, id: Uuid, confirm_name: &str) -> ClientResult<(Job, Value)> {
        self.delete(
            &format!("/api/machines/{id}"),
            Some(json!({ "confirm_name": confirm_name })),
        )
        .await
    }

    pub async fn make_image(
        &self,
        id: Uuid,
        req: &MakeImageRequest,
    ) -> ClientResult<(MakeImageResponse, Value)> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.post(&format!("/api/machines/{id}/make-image"), Some(body))
            .await
    }

    pub async fn network_options(&self) -> ClientResult<(NetworkOptions, Value)> {
        self.get("/api/network-conditions").await
    }

    pub async fn set_network(
        &self,
        id: Uuid,
        cond: &NetworkCondition,
    ) -> ClientResult<(Machine, Value)> {
        let body = serde_json::to_value(cond)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.put(&format!("/api/machines/{id}/network"), body).await
    }

    pub async fn snapshots(&self, id: Uuid) -> ClientResult<(Vec<Snapshot>, Value)> {
        self.get(&format!("/api/machines/{id}/snapshots")).await
    }

    pub async fn recordings(&self, id: Uuid) -> ClientResult<(Vec<ConsoleRecording>, Value)> {
        self.get(&format!("/api/machines/{id}/recordings")).await
    }

    pub async fn start(&self, id: Uuid) -> ClientResult<(Job, Value)> {
        self.post(&format!("/api/machines/{id}/start"), None).await
    }

    pub async fn stop(&self, id: Uuid, force: bool) -> ClientResult<(Job, Value)> {
        self.post(
            &format!("/api/machines/{id}/stop"),
            Some(json!({ "force": force })),
        )
        .await
    }

    pub async fn hibernate(&self, id: Uuid) -> ClientResult<(Job, Value)> {
        self.post(&format!("/api/machines/{id}/hibernate"), None)
            .await
    }

    pub async fn reboot(&self, id: Uuid) -> ClientResult<(Job, Value)> {
        self.post(&format!("/api/machines/{id}/reboot"), None).await
    }

    pub async fn resize_machine(
        &self,
        id: Uuid,
        req: &ResizeMachineRequest,
    ) -> ClientResult<(Job, Value)> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.post(&format!("/api/machines/{id}/resize"), Some(body))
            .await
    }

    pub async fn clone_machine(
        &self,
        id: Uuid,
        req: &CloneMachineRequest,
    ) -> ClientResult<(CreateMachineResponse, Value)> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.post(&format!("/api/machines/{id}/clone"), Some(body))
            .await
    }

    pub async fn snapshot(
        &self,
        id: Uuid,
        name: &str,
        description: &str,
    ) -> ClientResult<(Job, Value)> {
        self.post(
            &format!("/api/machines/{id}/snapshots"),
            Some(json!({ "name": name, "description": description })),
        )
        .await
    }

    pub async fn revert(&self, id: Uuid, name: &str) -> ClientResult<(Job, Value)> {
        self.post(
            &format!(
                "/api/machines/{id}/snapshots/{}/revert",
                encode_segment(name)
            ),
            None,
        )
        .await
    }

    pub async fn delete_snapshot(&self, id: Uuid, name: &str) -> ClientResult<(Job, Value)> {
        self.delete(
            &format!("/api/machines/{id}/snapshots/{}", encode_segment(name)),
            None,
        )
        .await
    }

    /// Run a command inside a running guest (`POST /api/machines/{id}/exec`).
    pub async fn guest_exec(
        &self,
        id: impl fmt::Display,
        req: &GuestExecRequest,
    ) -> ClientResult<GuestExecResponse> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        let http_timeout =
            Duration::from_secs(u64::from(req.timeout_secs.unwrap_or(60)).clamp(1, 600) + 30);
        let id_seg = encode_segment(&id.to_string());
        let (resp, _) = self
            .call_with_timeout(
                reqwest::Method::POST,
                &format!("/api/machines/{id_seg}/exec"),
                Some(body),
                Some(http_timeout),
            )
            .await?;
        Ok(resp)
    }

    /// Capture a PNG screenshot of a running guest (`GET /api/machines/{id}/screenshot`).
    pub async fn guest_screenshot(&self, id: impl fmt::Display) -> ClientResult<Vec<u8>> {
        self.guest_screenshot_with_options(id, false, None).await
    }

    /// Capture a PNG screenshot with optional coordinate grid overlay and crop region.
    pub async fn guest_screenshot_with_options(
        &self,
        id: impl fmt::Display,
        grid: bool,
        region: Option<(u32, u32, u32, u32)>,
    ) -> ClientResult<Vec<u8>> {
        self.guest_screenshot_with_cua_options(id, grid, region, None, None)
            .await
    }

    /// Capture a PNG or WebP screenshot with full CUA options (`grid`, `region`, `max_long_edge`, `format`).
    pub async fn guest_screenshot_with_cua_options(
        &self,
        id: impl fmt::Display,
        grid: bool,
        region: Option<(u32, u32, u32, u32)>,
        max_long_edge: Option<u32>,
        format: Option<ScreenshotFormat>,
    ) -> ClientResult<Vec<u8>> {
        let id_seg = encode_segment(&id.to_string());
        let mut params = Vec::new();
        if grid {
            params.push("grid=true".to_owned());
        }
        if let Some((x, y, w, h)) = region {
            params.push(format!("x={x}&y={y}&w={w}&h={h}"));
        }
        if let Some(edge) = max_long_edge {
            params.push(format!("max_long_edge={edge}"));
        }
        if let Some(fmt) = format {
            params.push(format!("format={}", fmt.as_str()));
        }
        let path = if params.is_empty() {
            format!("/api/machines/{id_seg}/screenshot")
        } else {
            format!("/api/machines/{id_seg}/screenshot?{}", params.join("&"))
        };
        self.download_with_timeout(&path, Some(Duration::from_secs(60)))
            .await
    }

    /// Write a base64-encoded file into a running guest (`POST /api/machines/{id}/files/push`).
    pub async fn guest_push_file(
        &self,
        id: impl fmt::Display,
        req: &GuestPushFileRequest,
    ) -> ClientResult<()> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        let id_seg = encode_segment(&id.to_string());
        self.request_with_timeout(
            reqwest::Method::POST,
            &format!("/api/machines/{id_seg}/files/push"),
            Some(body),
            Some(Duration::from_secs(120)),
        )
        .await?;
        Ok(())
    }

    /// Read a file from a running guest (`POST /api/machines/{id}/files/pull`).
    pub async fn guest_pull_file(
        &self,
        id: impl fmt::Display,
        req: &GuestPullFileRequest,
    ) -> ClientResult<GuestPullFileResponse> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        let id_seg = encode_segment(&id.to_string());
        let (resp, _) = self
            .call_with_timeout(
                reqwest::Method::POST,
                &format!("/api/machines/{id_seg}/files/pull"),
                Some(body),
                Some(Duration::from_secs(120)),
            )
            .await?;
        Ok(resp)
    }

    /// Unlock or sign into a running guest's console desktop (`POST /api/machines/{id}/unlock`).
    pub async fn guest_unlock(&self, id: impl fmt::Display) -> ClientResult<UnlockGuestResponse> {
        let id_seg = encode_segment(&id.to_string());
        let (resp, _) = self
            .call_with_timeout(
                reqwest::Method::POST,
                &format!("/api/machines/{id_seg}/unlock"),
                None,
                Some(Duration::from_secs(60)),
            )
            .await?;
        Ok(resp)
    }

    /// Send named keyboard chords and/or text to a running guest (`POST /api/machines/{id}/keys`).
    pub async fn guest_send_keys(
        &self,
        id: impl fmt::Display,
        req: &SendKeysRequest,
    ) -> ClientResult<SendKeysResponse> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        let id_seg = encode_segment(&id.to_string());
        let (resp, _) = self
            .call_with_timeout(
                reqwest::Method::POST,
                &format!("/api/machines/{id_seg}/keys"),
                Some(body),
                Some(Duration::from_secs(60)),
            )
            .await?;
        Ok(resp)
    }

    /// Send pointer actions in framebuffer pixel coordinates to a running guest (`POST /api/machines/{id}/mouse`).
    pub async fn guest_mouse(
        &self,
        id: impl fmt::Display,
        req: &MouseRequest,
    ) -> ClientResult<MouseResponse> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        let id_seg = encode_segment(&id.to_string());
        let (resp, _) = self
            .call_with_timeout(
                reqwest::Method::POST,
                &format!("/api/machines/{id_seg}/mouse"),
                Some(body),
                Some(Duration::from_secs(60)),
            )
            .await?;
        Ok(resp)
    }

    /// Wait until a running guest's QEMU guest agent answers `guest-ping` (`POST /api/machines/{id}/wait-guest`).
    pub async fn wait_guest(
        &self,
        id: impl fmt::Display,
        req: &WaitGuestRequest,
    ) -> ClientResult<WaitGuestResponse> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        let http_timeout =
            Duration::from_secs(u64::from(req.timeout_secs.unwrap_or(120)).clamp(1, 600) + 30);
        let id_seg = encode_segment(&id.to_string());
        let (resp, _) = self
            .call_with_timeout(
                reqwest::Method::POST,
                &format!("/api/machines/{id_seg}/wait-guest"),
                Some(body),
                Some(http_timeout),
            )
            .await?;
        Ok(resp)
    }

    /// Inspect visible windows and interactive UI elements (`POST /api/machines/{id}/ui-tree`).
    pub async fn guest_ui_tree(
        &self,
        id: impl fmt::Display,
        req: &UiTreeRequest,
    ) -> ClientResult<UiTreeResponse> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        let id_seg = encode_segment(&id.to_string());
        let (resp, _) = self
            .call_with_timeout(
                reqwest::Method::POST,
                &format!("/api/machines/{id_seg}/ui-tree"),
                Some(body),
                Some(Duration::from_secs(60)),
            )
            .await?;
        Ok(resp)
    }

    /// Read or write the active guest desktop clipboard (`POST /api/machines/{id}/clipboard`).
    pub async fn guest_clipboard(
        &self,
        id: impl fmt::Display,
        req: &ClipboardRequest,
    ) -> ClientResult<ClipboardResponse> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        let id_seg = encode_segment(&id.to_string());
        let (resp, _) = self
            .call_with_timeout(
                reqwest::Method::POST,
                &format!("/api/machines/{id_seg}/clipboard"),
                Some(body),
                Some(Duration::from_secs(45)),
            )
            .await?;
        Ok(resp)
    }

    pub async fn jobs(&self, machine: Option<Uuid>) -> ClientResult<(Vec<Job>, Value)> {
        match machine {
            Some(m) => self.get(&format!("/api/jobs?machine_id={m}")).await,
            None => self.get("/api/jobs").await,
        }
    }

    pub async fn job(&self, id: Uuid) -> ClientResult<(Job, Value)> {
        self.get(&format!("/api/jobs/{id}")).await
    }

    pub async fn job_log(
        &self,
        id: Uuid,
        limit: Option<u32>,
    ) -> ClientResult<(Vec<JobLogLine>, Value)> {
        match limit {
            Some(n) => self.get(&format!("/api/jobs/{id}/log?limit={n}")).await,
            None => self.get(&format!("/api/jobs/{id}/log")).await,
        }
    }

    pub async fn cancel_job(&self, id: Uuid) -> ClientResult<(Job, Value)> {
        self.post(&format!("/api/jobs/{id}/cancel"), None).await
    }

    pub async fn capacity(&self) -> ClientResult<(HostCapacity, Value)> {
        self.get("/api/host/capacity").await
    }

    /// List configured remote compute nodes (`GET /api/nodes`).
    pub async fn nodes(&self) -> ClientResult<(Vec<NodeInfo>, Value)> {
        self.get("/api/nodes").await
    }

    /// Inspect one compute node (`GET /api/nodes/{id}`).
    pub async fn node(&self, id: &str) -> ClientResult<(NodeInfo, Value)> {
        self.get(&format!("/api/nodes/{}", encode_segment(id)))
            .await
    }

    /// Update a compute node (`PATCH /api/nodes/{id}`).
    pub async fn update_node(
        &self,
        id: &str,
        req: &UpdateNodeRequest,
    ) -> ClientResult<(NodeInfo, Value)> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.patch(&format!("/api/nodes/{}", encode_segment(id)), body)
            .await
    }

    /// Revoke a compute node's credential (`POST /api/nodes/{id}/revoke`).
    pub async fn revoke_node(&self, id: &str) -> ClientResult<(NodeInfo, Value)> {
        self.post(&format!("/api/nodes/{}/revoke", encode_segment(id)), None)
            .await
    }

    /// Remove a compute node (`DELETE /api/nodes/{id}?force=...`).
    pub async fn delete_node(&self, id: &str, force: bool) -> ClientResult<Value> {
        let path = if force {
            format!("/api/nodes/{}?force=true", encode_segment(id))
        } else {
            format!("/api/nodes/{}", encode_segment(id))
        };
        self.request(reqwest::Method::DELETE, &path, None).await
    }

    /// Stop or hibernate all running VMs on a node (`POST /api/nodes/{id}/drain-vms`).
    pub async fn drain_node_vms(
        &self,
        id: &str,
        req: &DrainNodeVmsRequest,
    ) -> ClientResult<(DrainNodeVmsResponse, Value)> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.post(
            &format!("/api/nodes/{}/drain-vms", encode_segment(id)),
            Some(body),
        )
        .await
    }

    /// Pre-warm a golden/custom image on a node (`POST /api/nodes/{id}/cache/warm`).
    pub async fn warm_node_cache(
        &self,
        id: &str,
        image_id: Uuid,
    ) -> ClientResult<(WarmCacheResponse, Value)> {
        let body = serde_json::to_value(WarmCacheRequest { image_id })
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.post(
            &format!("/api/nodes/{}/cache/warm", encode_segment(id)),
            Some(body),
        )
        .await
    }

    /// Mint a single-use node join token (`POST /api/nodes/join-tokens`).
    pub async fn create_join_token(
        &self,
        req: &CreateJoinTokenRequest,
    ) -> ClientResult<(CreateJoinTokenResponse, Value)> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.post("/api/nodes/join-tokens", Some(body)).await
    }

    /// List node join tokens (`GET /api/nodes/join-tokens`).
    pub async fn join_tokens(&self) -> ClientResult<(Vec<NodeJoinTokenInfo>, Value)> {
        self.get("/api/nodes/join-tokens").await
    }

    /// Revoke a node join token (`DELETE /api/nodes/join-tokens/{id}`).
    pub async fn delete_join_token(&self, id: Uuid) -> ClientResult<Value> {
        self.request(
            reqwest::Method::DELETE,
            &format!("/api/nodes/join-tokens/{id}"),
            None,
        )
        .await
    }

    /// Find a machine by id, unique id prefix (as shown by `labctl machines`) or name.
    pub async fn resolve(&self, query: &str) -> ClientResult<Machine> {
        if let Ok(id) = query.parse::<Uuid>() {
            return Ok(self.machine(id).await?.0);
        }
        // `all=true` is ignored for non-admins, so this is "every machine I can see".
        let (list, _) = self.machines(true).await?;
        resolve_machine(&list, query).cloned()
    }

    /// Poll a job until it finishes (or `timeout` passes), retrying transient gateway/network blips.
    pub async fn wait_job(&self, id: Uuid, timeout: Duration) -> ClientResult<Job> {
        const MAX_CONSECUTIVE_TRANSIENT: u32 = 5;
        let deadline = tokio::time::Instant::now() + timeout;
        let mut consecutive_transient: u32 = 0;
        let mut polls: u32 = 0;
        loop {
            match self.job(id).await {
                Ok((job, _)) => {
                    consecutive_transient = 0;
                    if is_finished(&job) {
                        return Ok(job);
                    }
                    let now = tokio::time::Instant::now();
                    if now >= deadline {
                        return Err(ClientError::local(
                            format!(
                                "job {id} is still {} after {}s",
                                crate::render::label(&job.state),
                                timeout.as_secs()
                            ),
                            Some("It keeps running in labd; follow it with `labctl jobs`."),
                        ));
                    }
                    polls = polls.saturating_add(1);
                    let delay = if polls <= 4 {
                        Duration::from_millis(500)
                    } else if polls <= 12 {
                        Duration::from_secs(1)
                    } else {
                        Duration::from_secs(2)
                    };
                    tokio::time::sleep(delay.min(deadline.saturating_duration_since(now))).await;
                }
                Err(err)
                    if matches!(
                        err,
                        ClientError::Unreachable { .. }
                            | ClientError::Api {
                                status: 429 | 502 | 503 | 504,
                                ..
                            }
                    ) =>
                {
                    consecutive_transient += 1;
                    let now = tokio::time::Instant::now();
                    if consecutive_transient >= MAX_CONSECUTIVE_TRANSIENT || now >= deadline {
                        return Err(err);
                    }
                    let backoff = Duration::from_millis(200 * u64::from(consecutive_transient))
                        .min(deadline.saturating_duration_since(now));
                    tokio::time::sleep(backoff).await;
                }
                Err(err) => return Err(err),
            }
        }
    }
}

#[async_trait]
impl ApiTransport for Client {
    async fn request_json(
        &self,
        method: HttpMethod,
        path: &str,
        body: Option<Value>,
        timeout: Option<Duration>,
    ) -> ClientResult<Value> {
        let m = match method {
            HttpMethod::Get => reqwest::Method::GET,
            HttpMethod::Post => reqwest::Method::POST,
            HttpMethod::Put => reqwest::Method::PUT,
            HttpMethod::Patch => reqwest::Method::PATCH,
            HttpMethod::Delete => reqwest::Method::DELETE,
        };
        self.request_with_timeout(m, path, body, timeout).await
    }

    async fn get_bytes(&self, path: &str, timeout: Option<Duration>) -> ClientResult<Vec<u8>> {
        self.download_with_timeout(path, timeout).await
    }

    async fn get_bytes_with_headers(
        &self,
        path: &str,
        timeout: Option<Duration>,
    ) -> ClientResult<BinaryResponse> {
        self.download_with_headers(path, timeout).await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use lab_core::{MachineState, OsFamily, ProviderKind, Resources};

    pub(crate) fn machine(name: &str, id: &str) -> Machine {
        Machine {
            id: id.parse().unwrap(),
            name: name.into(),
            owner_id: Uuid::nil(),
            owner_login: "alice@example.com".into(),
            shared: false,
            imported: false,
            os: OsFamily::Linux,
            os_variant: "ubuntu-24.04-desktop".into(),
            provider: ProviderKind::Libvirt,
            node_id: "local".into(),
            node_name: "local".into(),
            backend_ref: format!("tl-{name}"),
            state: MachineState::Running,
            resources: Resources {
                vcpus: 2,
                memory_mib: 2048,
                disk_gib: 24,
            },
            packs: Vec::new(),
            ip_address: None,
            notes: String::new(),
            created_at: time::OffsetDateTime::UNIX_EPOCH,
            expires_at: None,
            keep_running: false,
            last_activity_at: None,
            idle_stop_at: None,
            idle_stopped_hours: None,
            state_changed_at: time::OffsetDateTime::UNIX_EPOCH,
            disk_used_gib: None,
            archive: None,
            network_condition: lab_core::NetworkCondition::default(),
            network_error: None,
            stats: None,
            active_consoles: Vec::new(),
            forked_from_machine_id: None,
            forked_from_machine_name: None,
            forked_from_snapshot: None,
        }
    }

    #[test]
    fn resolve_by_name_prefix_and_ambiguity() {
        let ms = vec![
            machine("web", "3f2a0000-0000-4000-8000-000000000001"),
            machine("db", "3f2b0000-0000-4000-8000-000000000002"),
            machine("dup", "aaaa0000-0000-4000-8000-000000000003"),
            machine("dup", "bbbb0000-0000-4000-8000-000000000004"),
        ];
        assert_eq!(resolve_machine(&ms, "web").unwrap().name, "web");
        assert_eq!(resolve_machine(&ms, "3F2B").unwrap().name, "db");
        let e = resolve_machine(&ms, "3f2").unwrap_err(); // too short to be a prefix
        assert!(e.message().contains("no machine called '3f2'"));
        assert_eq!(resolve_machine(&ms, "3f2a0000-0000").unwrap().name, "web");
        let e = resolve_machine(&ms, "dup").unwrap_err();
        assert_eq!(e.message(), "2 machines are called 'dup'");
        assert!(
            e.hint()
                .unwrap()
                .contains("bbbb0000-0000-4000-8000-000000000004")
        );
        let e = resolve_machine(&ms, "3f").unwrap_err();
        assert_eq!(
            e.hint().as_deref(),
            Some("Run `labctl machines` to list names and ids.")
        );
    }

    fn image(name: &str, id: &str) -> Image {
        Image {
            id: id.parse().unwrap(),
            catalog_id: "ubuntu-24.04-server".into(),
            kind: lab_core::ImageKind::Golden,
            name: name.into(),
            path: format!("/srv/images/{name}.qcow2"),
            state: lab_core::ImageState::Ready,
            size_bytes: Some(1024),
            sha256: None,
            managed: true,
            used_by: 0,
            used_by_names: vec![],
            job_id: None,
            error: None,
            created_at: time::OffsetDateTime::UNIX_EPOCH,
            custom: None,
            baked_packs: Vec::new(),
        }
    }

    #[test]
    fn resolve_image_by_uuid_name_prefix_and_ambiguity() {
        let imgs = vec![
            image("ifd-lin-agent-base", "3f2a0000-0000-4000-8000-000000000001"),
            image("Win11 + Office", "3f2b0000-0000-4000-8000-000000000002"),
            image("dup-img", "aaaa0000-0000-4000-8000-000000000003"),
            image("dup-img", "bbbb0000-0000-4000-8000-000000000004"),
            image("CaseA", "cccc0000-0000-4000-8000-000000000005"),
            image("casea", "dddd0000-0000-4000-8000-000000000006"),
        ];
        // 1. Exact UUID match.
        assert_eq!(
            resolve_image(&imgs, "3f2a0000-0000-4000-8000-000000000001")
                .unwrap()
                .name,
            "ifd-lin-agent-base"
        );
        // 2. Exact name match (and exact casing wins when both casings exist).
        assert_eq!(
            resolve_image(&imgs, "ifd-lin-agent-base").unwrap().id,
            "3f2a0000-0000-4000-8000-000000000001"
                .parse::<Uuid>()
                .unwrap()
        );
        assert_eq!(
            resolve_image(&imgs, "CaseA").unwrap().id,
            "cccc0000-0000-4000-8000-000000000005"
                .parse::<Uuid>()
                .unwrap()
        );
        // 3. Case-insensitive name match when there's no exact match.
        assert_eq!(
            resolve_image(&imgs, "win11 + office").unwrap().name,
            "Win11 + Office"
        );
        // 4. Ambiguous exact name lists candidate IDs.
        let e = resolve_image(&imgs, "dup-img").unwrap_err();
        assert_eq!(e.message(), "2 images are called 'dup-img'");
        let hint = e.hint().unwrap();
        assert!(
            hint.contains("aaaa0000-0000-4000-8000-000000000003"),
            "{hint}"
        );
        assert!(
            hint.contains("bbbb0000-0000-4000-8000-000000000004"),
            "{hint}"
        );
        // 5. Ambiguous case-insensitive name lists candidate IDs.
        let e = resolve_image(&imgs, "CASEA").unwrap_err();
        assert_eq!(e.message(), "2 images match the name 'CASEA'");
        let hint = e.hint().unwrap();
        assert!(
            hint.contains("cccc0000-0000-4000-8000-000000000005"),
            "{hint}"
        );
        assert!(
            hint.contains("dddd0000-0000-4000-8000-000000000006"),
            "{hint}"
        );
        // 6. Unique UUID prefix match (case-insensitive hex).
        assert_eq!(resolve_image(&imgs, "3F2B").unwrap().name, "Win11 + Office");
        // 7. Ambiguous UUID prefix.
        let e = resolve_image(&imgs, "3f2").unwrap_err();
        assert_eq!(e.message(), "'3f2' matches 2 image ids");
        assert_eq!(e.hint().as_deref(), Some("Type more of the id."));
        // 8. Missing image (and empty query).
        let e = resolve_image(&imgs, "no-such-image").unwrap_err();
        assert_eq!(e.message(), "There's no image called 'no-such-image'");
        assert_eq!(
            e.hint().as_deref(),
            Some("Run `labctl images` to list names and ids.")
        );
        let e = resolve_image(&imgs, "").unwrap_err();
        assert_eq!(e.message(), "There's no image called ''");
    }

    #[test]
    fn error_rendering() {
        let e = ClientError::Api {
            status: 409,
            error: ApiError {
                code: "capacity".into(),
                message: "not enough capacity: 4 GiB needed".into(),
                hint: Some("Stop a machine first.".into()),
                field: None,
            },
        };
        assert_eq!(
            e.render(),
            "error: not enough capacity: 4 GiB needed\n  hint: Stop a machine first.\n"
        );
        let e = ClientError::Api {
            status: 401,
            error: ApiError {
                code: "unauthenticated".into(),
                message: "Couldn't identify you".into(),
                hint: Some("Sign in through Cloudflare Access or pass a Bearer API token".into()),
                field: None,
            },
        };
        let r = e.render();
        assert!(r.starts_with(
            "error: Couldn't identify you\n  hint: Sign in through Cloudflare Access or pass a Bearer API token\n  note: "
        ));
        let e = ClientError::Unreachable {
            url: "http://127.0.0.1:1".into(),
            detail: "connection refused".into(),
        };
        assert!(e.render().starts_with("error: can't reach labd at http://127.0.0.1:1 (connection refused)\n  hint: Is labd running?"));
    }

    #[test]
    fn segment_encoding() {
        assert_eq!(encode_segment("before-agent_1.0"), "before-agent_1.0");
        assert_eq!(encode_segment("a b/c"), "a%20b%2Fc");
    }

    #[tokio::test]
    async fn resize_machine_posts_expected_payload_and_decodes_job() {
        use std::sync::{Arc, Mutex};

        use axum::extract::{Path, State};
        use axum::http::StatusCode;
        use axum::{Json, Router, routing::post};
        use lab_core::{JobKind, JobState};

        type CapturedResize = Arc<Mutex<Option<(Uuid, ResizeMachineRequest)>>>;

        let captured: CapturedResize = Arc::new(Mutex::new(None));
        let job_id = Uuid::new_v4();
        let machine_id = Uuid::new_v4();
        let captured_clone = Arc::clone(&captured);

        let app = Router::new()
            .route(
                "/api/machines/{id}/resize",
                post(
                    move |Path(id): Path<Uuid>,
                          State(cap): State<CapturedResize>,
                          Json(req): Json<ResizeMachineRequest>| async move {
                        *cap.lock().unwrap() = Some((id, req));
                        let job = Job {
                            id: job_id,
                            kind: JobKind::ResizeMachine,
                            state: JobState::Queued,
                            machine_id: Some(id),
                            user_id: Uuid::nil(),
                            message: "Resizing machine".into(),
                            progress: None,
                            eta_seconds: None,
                            step_index: None,
                            step_count: None,
                            step_label: None,
                            steps: vec![],
                            error: None,
                            created_at: time::OffsetDateTime::UNIX_EPOCH,
                            updated_at: time::OffsetDateTime::UNIX_EPOCH,
                        };
                        (StatusCode::ACCEPTED, Json(job))
                    },
                ),
            )
            .with_state(captured_clone);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = Client::new(&format!("http://{addr}")).unwrap();
        let req = ResizeMachineRequest {
            vcpus: Some(4),
            memory_mib: Some(8192),
            disk_gib: Some(80),
            restart: true,
        };
        let (job, raw) = client.resize_machine(machine_id, &req).await.unwrap();
        assert_eq!(job.id, job_id);
        assert_eq!(job.kind, JobKind::ResizeMachine);
        assert_eq!(job.machine_id, Some(machine_id));
        assert_eq!(raw["kind"], "resize_machine");

        let (seen_id, seen_req) = captured.lock().unwrap().take().unwrap();
        assert_eq!(seen_id, machine_id);
        assert_eq!(seen_req.vcpus, Some(4));
        assert_eq!(seen_req.memory_mib, Some(8192));
        assert_eq!(seen_req.disk_gib, Some(80));
        assert!(seen_req.restart);
    }

    #[test]
    fn client_validates_extra_ca_cert_bundle_and_merges_valid_pem() {
        // Missing CA cert file returns an actionable error.
        let Err(err) = Client::with_auth(
            "https://testlab.example.com",
            ClientAuth {
                ca_cert: Some(PathBuf::from("/nonexistent/testlab-ca-bundle.pem")),
                ..ClientAuth::default()
            },
        ) else {
            panic!("missing CA cert file must fail");
        };
        assert!(err.message().contains("can't read CA certificate bundle"));

        // Invalid PEM content returns an actionable error.
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("bad.pem");
        std::fs::write(&bad, "not a pem certificate").unwrap();
        let Err(err) = Client::with_auth(
            "https://testlab.example.com",
            ClientAuth {
                ca_cert: Some(bad),
                ..ClientAuth::default()
            },
        ) else {
            panic!("invalid PEM must fail");
        };
        assert!(err.message().contains("invalid PEM CA certificate bundle"));

        // Valid self-signed test X.509 certificate merges cleanly with OS native roots.
        let good = dir.path().join("good.pem");
        std::fs::write(&good, TEST_ROOT_CA_PEM).unwrap();
        Client::with_auth(
            "https://testlab.example.com",
            ClientAuth {
                ca_cert: Some(good),
                ..ClientAuth::default()
            },
        )
        .expect("valid PEM CA bundle must merge cleanly with OS native roots");
    }

    #[tokio::test]
    async fn client_does_not_follow_redirects_or_leak_credentials_cross_origin() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
        use axum::response::IntoResponse;
        use axum::{Router, routing::get};

        let sink_hits = Arc::new(AtomicUsize::new(0));
        let sink_hits_srv = Arc::clone(&sink_hits);

        // Second origin representing an attacker / external redirect target.
        let sink_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sink_addr = sink_listener.local_addr().unwrap();
        let sink_app = Router::new().route(
            "/steal",
            get(move |_headers: HeaderMap| {
                let hits = Arc::clone(&sink_hits_srv);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    StatusCode::OK
                }
            }),
        );
        let sink_srv = tokio::spawn(async move {
            let _ = axum::serve(sink_listener, sink_app).await;
        });

        let redirect_target = format!("http://{sink_addr}/steal");
        let api_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_addr = api_listener.local_addr().unwrap();
        let api_app = Router::new().route(
            "/api/me",
            get(move || {
                let loc = redirect_target.clone();
                async move {
                    let mut resp = StatusCode::FOUND.into_response();
                    resp.headers_mut()
                        .insert(header::LOCATION, HeaderValue::from_str(&loc).unwrap());
                    resp
                }
            }),
        );
        let api_srv = tokio::spawn(async move {
            let _ = axum::serve(api_listener, api_app).await;
        });

        let client = Client::with_auth(
            &format!("http://{api_addr}"),
            ClientAuth {
                token: Some("lab_secret_tok".into()),
                cf_client_id: Some("cf-id-secret".into()),
                cf_client_secret: Some("cf-secret-val".into()),
                ca_cert: None,
            },
        )
        .unwrap();

        let err = client.me().await.unwrap_err();
        match err {
            ClientError::Api { status, .. } => assert_eq!(status, 302),
            other => panic!("expected 302 Api error without redirect follow, got {other:?}"),
        }
        assert_eq!(
            sink_hits.load(Ordering::SeqCst),
            0,
            "client must never follow redirects or send credentials to redirect target"
        );

        api_srv.abort();
        sink_srv.abort();
    }

    #[tokio::test]
    async fn build_log_sends_auth_headers_and_returns_plain_text() {
        use axum::extract::Path;
        use axum::http::{HeaderMap, StatusCode};
        use axum::response::IntoResponse;
        use axum::{Router, routing::get};

        let job_id = Uuid::new_v4();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/api/images/logs/{id}",
            get(move |Path(id): Path<Uuid>, headers: HeaderMap| async move {
                assert_eq!(id, job_id);
                let auth = headers
                    .get(reqwest::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok());
                let cf_id = headers
                    .get("cf-access-client-id")
                    .and_then(|v| v.to_str().ok());
                let cf_sec = headers
                    .get("cf-access-client-secret")
                    .and_then(|v| v.to_str().ok());
                if auth != Some("Bearer lab_build_log_tok")
                    || cf_id != Some("cf-id-1")
                    || cf_sec != Some("cf-sec-1")
                {
                    return (
                        StatusCode::UNAUTHORIZED,
                        r#"{"code":"unauthenticated","message":"missing auth"}"#,
                    )
                        .into_response();
                }
                (StatusCode::OK, "step 1: building image\nstep 2: done\n").into_response()
            }),
        );
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Client::with_auth(
            &format!("http://{addr}"),
            ClientAuth {
                token: Some("lab_build_log_tok".into()),
                cf_client_id: Some("cf-id-1".into()),
                cf_client_secret: Some("cf-sec-1".into()),
                ca_cert: None,
            },
        )
        .unwrap();

        let text = client.build_log(job_id).await.unwrap();
        assert_eq!(text, "step 1: building image\nstep 2: done\n");

        // Unauthenticated client receives 401 ApiError cleanly.
        let unauth = Client::new(&format!("http://{addr}")).unwrap();
        let err = unauth.build_log(job_id).await.unwrap_err();
        match err {
            ClientError::Api { status, error } => {
                assert_eq!(status, 401);
                assert_eq!(error.code, "unauthenticated");
            }
            other => panic!("expected 401 ApiError, got {other:?}"),
        }

        srv.abort();
    }

    // Minimal valid self-signed ECDSA P-256 test CA certificate (ephemeral public test fixture; private key discarded).
    pub(crate) const TEST_ROOT_CA_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIBijCCAS+gAwIBAgIUXqddljxpkk3lutUWIeH6oNOY2pIwCgYIKoZIzj0EAwIw
GjEYMBYGA1UEAwwPVGVzdGxhYiBUZXN0IENBMB4XDTI2MTIxMDA0NDcwOVoXDTM2
MTIwNzA0NDcwOVowGjEYMBYGA1UEAwwPVGVzdGxhYiBUZXN0IENBMFkwEwYHKoZI
zj0CAQYIKoZIzj0DAQcDQgAENqq38ZohVX7/GCujuFcNt2EsLng2nX+qJCYMk4dG
g/AUPsmN8XOwBiiWeZFB9JHtYY5xglmQliPkk6TdYXkPW6NTMFEwHQYDVR0OBBYE
FODg4RcIccUZ85V4koQoP2IuoC6SMB8GA1UdIwQYMBaAFODg4RcIccUZ85V4koQo
P2IuoC6SMA8GA1UdEwEB/wQFMAMBAf8wCgYIKoZIzj0EAwIDSQAwRgIhANkT/eZ0
kwXxczDJjRmIWShvjgLlWqv5hj01iS6nemZJAiEAuqZUVKxQTpSLpSP75dxANCzL
seHYILQzmBGncHf8j/o=
-----END CERTIFICATE-----
";

    #[tokio::test]
    async fn wait_job_retries_transient_502_503_504_and_fails_fast_on_404() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::http::StatusCode;
        use axum::response::IntoResponse as _;
        use axum::{Router, routing::get};

        let job_ok = Uuid::new_v4();
        let job_missing = Uuid::new_v4();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_srv = Arc::clone(&attempts);
        let missing_attempts = Arc::new(AtomicUsize::new(0));
        let missing_srv = Arc::clone(&missing_attempts);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/api/jobs/{id}",
            get(move |axum::extract::Path(id): axum::extract::Path<Uuid>| {
                let attempts = Arc::clone(&attempts_srv);
                let missing = Arc::clone(&missing_srv);
                async move {
                    if id == job_missing {
                        missing.fetch_add(1, Ordering::SeqCst);
                        return (
                            StatusCode::NOT_FOUND,
                            r#"{"code":"not_found","message":"job not found"}"#,
                        )
                            .into_response();
                    }
                    let n = attempts.fetch_add(1, Ordering::SeqCst);
                    match n {
                        0 => (
                            StatusCode::BAD_GATEWAY,
                            r#"{"code":"backend","message":"bad gateway"}"#,
                        )
                            .into_response(),
                        1 => (
                            StatusCode::SERVICE_UNAVAILABLE,
                            r#"{"code":"backend","message":"restarting"}"#,
                        )
                            .into_response(),
                        2 => (
                            StatusCode::GATEWAY_TIMEOUT,
                            r#"{"code":"backend","message":"gateway timeout"}"#,
                        )
                            .into_response(),
                        _ => (
                            StatusCode::OK,
                            serde_json::json!({
                                "id": job_ok,
                                "kind": "start_machine",
                                "state": "succeeded",
                                "machine_id": null,
                                "user_id": Uuid::nil(),
                                "message": "done",
                                "created_at": "2026-01-01T00:00:00Z",
                                "updated_at": "2026-01-01T00:00:00Z"
                            })
                            .to_string(),
                        )
                            .into_response(),
                    }
                }
            }),
        );
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Client::new(&format!("http://{addr}")).unwrap();
        let done = client
            .wait_job(job_ok, Duration::from_secs(10))
            .await
            .expect("wait_job must recover from transient 502/503/504");
        assert_eq!(done.state, lab_core::JobState::Succeeded);
        assert_eq!(attempts.load(Ordering::SeqCst), 4);

        // Non-transient 404 must fail on the first attempt without retrying.
        let err = client
            .wait_job(job_missing, Duration::from_secs(10))
            .await
            .unwrap_err();
        assert!(matches!(err, ClientError::Api { status: 404, .. }));
        assert_eq!(missing_attempts.load(Ordering::SeqCst), 1);

        srv.abort();
    }
}
