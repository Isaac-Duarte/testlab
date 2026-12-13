//! Thin HTTP client for `labd`'s JSON API (`/api/*`).
//!
//! Every non-2xx response is decoded into [`ClientError::Api`] carrying `labd`'s [`ApiError`]
//! message and hint verbatim, while transport failures become [`ClientError::Unreachable`].

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use lab_core::{
    ApiError, AttachMediaRequest, AttachedMedia, EjectMediaRequest, Job, Machine,
    MachineMetricsHistory, MoveMachineRequest, NodeInfo, NodeMetricsHistory, NodeUpdateOverview,
    PackProfile,
};
pub use lab_mcp::error::{ClientError, ClientResult};
pub use lab_mcp::helpers::{
    encode_segment, is_finished, resolve_image, resolve_image_by_kind, resolve_machine,
};
use lab_mcp::{ApiClient, ApiTransport, BinaryResponse, HttpMethod};
use serde::de::DeserializeOwned;
use serde_json::Value;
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

    /// Borrow a typed [`ApiClient`] backed by this HTTP client for all shared Testlab REST routes.
    pub const fn api(&self) -> ApiClient<'_, Self> {
        ApiClient::new(self)
    }

    fn map_transport_err(&self, e: &reqwest::Error) -> ClientError {
        ClientError::Unreachable {
            url: self.base.clone(),
            detail: if e.is_connect() {
                "connection refused".into()
            } else if e.is_timeout() {
                "timed out".into()
            } else {
                e.to_string()
            },
        }
    }

    fn decode_api_error(status: reqwest::StatusCode, bytes: &[u8]) -> ClientError {
        let error = serde_json::from_slice::<ApiError>(bytes).unwrap_or_else(|_| ApiError {
            code: format!("http_{}", status.as_u16()),
            message: format!("labd answered HTTP {status} without an error body"),
            hint: Some("Check that --url points at labd (not another service).".into()),
            field: None,
        });
        ClientError::Api {
            status: status.as_u16(),
            error,
        }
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
        let resp = req.send().await.map_err(|e| self.map_transport_err(&e))?;
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(|e| ClientError::Unreachable {
            url: self.base.clone(),
            detail: format!("reading the response failed: {e}"),
        })?;
        if !status.is_success() {
            return Err(Self::decode_api_error(status, &bytes));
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

    pub async fn pack_profile(&self, id: Uuid) -> ClientResult<(PackProfile, Value)> {
        self.get(&format!("/api/pack-profiles/{id}")).await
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
        let resp = req.send().await.map_err(|e| self.map_transport_err(&e))?;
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
            return Err(Self::decode_api_error(status, &bytes));
        }
        Ok(BinaryResponse {
            bytes: bytes.to_vec(),
            headers,
        })
    }

    /// Inspect one compute node (`GET /api/nodes/{id}`).
    pub async fn node(&self, id: &str) -> ClientResult<(NodeInfo, Value)> {
        self.get(&format!("/api/nodes/{}", encode_segment(id)))
            .await
    }

    /// Fetch global node update policy, rollout progress, hosted releases, and recent updates
    /// (`GET /api/nodes/update-policy`).
    pub async fn node_update_overview(&self) -> ClientResult<(NodeUpdateOverview, Value)> {
        self.get("/api/nodes/update-policy").await
    }

    /// Fetch recent host telemetry history for one compute node (`GET /api/nodes/{id}/metrics`).
    pub async fn node_metrics(
        &self,
        id: &str,
        limit: Option<u32>,
    ) -> ClientResult<(NodeMetricsHistory, Value)> {
        let encoded = encode_segment(id);
        let path = match limit {
            Some(n) => format!("/api/nodes/{encoded}/metrics?limit={n}"),
            None => format!("/api/nodes/{encoded}/metrics"),
        };
        self.get(&path).await
    }

    /// Fetch recent resource telemetry history for one machine (`GET /api/machines/{id}/metrics`).
    pub async fn machine_metrics(
        &self,
        id: Uuid,
        limit: Option<u32>,
    ) -> ClientResult<(MachineMetricsHistory, Value)> {
        let path = match limit {
            Some(n) => format!("/api/machines/{id}/metrics?limit={n}"),
            None => format!("/api/machines/{id}/metrics"),
        };
        self.get(&path).await
    }

    /// Submit a cross-node migration job for a machine (`POST /api/machines/{id}/move`).
    pub async fn move_machine(&self, id: Uuid, req: &MoveMachineRequest) -> ClientResult<Job> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        let (job, _) = self
            .call(
                reqwest::Method::POST,
                &format!("/api/machines/{id}/move"),
                Some(body),
            )
            .await?;
        Ok(job)
    }

    /// List virtual optical drives and mounted ISOs on a machine (`GET /api/machines/{id}/media`).
    pub async fn list_media(&self, id: Uuid) -> ClientResult<Vec<AttachedMedia>> {
        self.api().list_media(id).await
    }

    /// Insert or swap a ready ISO into a machine's optical drive (`POST /api/machines/{id}/media`).
    pub async fn attach_media(&self, id: Uuid, req: &AttachMediaRequest) -> ClientResult<Job> {
        self.api().attach_media(id, req).await
    }

    /// Eject an ISO from a machine's optical drive (`POST /api/machines/{id}/media/eject`).
    pub async fn eject_media(&self, id: Uuid, req: &EjectMediaRequest) -> ClientResult<Machine> {
        self.api().eject_media(id, req).await
    }

    /// Poll a job until it finishes (or `timeout` passes), retrying transient gateway/network blips.
    pub async fn wait_job(&self, id: Uuid, timeout: Duration) -> ClientResult<Job> {
        const MAX_CONSECUTIVE_TRANSIENT: u32 = 5;
        let deadline = tokio::time::Instant::now() + timeout;
        let mut consecutive_transient: u32 = 0;
        let mut polls: u32 = 0;
        loop {
            match self.api().job(id).await {
                Ok(job) => {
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
                Err(err) if err.is_transient_poll_error() => {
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
    use lab_core::{
        Image, Machine, MachineState, OsFamily, ProviderKind, ResizeMachineRequest, Resources,
    };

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
            iso_boot: false,
            attached_media: Vec::new(),
            hardware: None,
            visibility: lab_core::MachineVisibility::Private,
            group_id: None,
            group_name: None,
            tags: Vec::new(),
            shares: Vec::new(),
            can_control: true,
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
            Some(lab_mcp::helpers::LIST_MACHINES_HINT)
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
            custom_iso: None,
            baked_packs: Vec::new(),
            required_node_labels: Vec::new(),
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
            Some(lab_mcp::helpers::LIST_IMAGES_HINT)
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
                            machine_name: None,
                            machine_imported: None,
                            user_id: Some(Uuid::nil()),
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
        let job = client.api().resize_machine(machine_id, &req).await.unwrap();
        assert_eq!(job.id, job_id);
        assert_eq!(job.kind, JobKind::ResizeMachine);
        assert_eq!(job.machine_id, Some(machine_id));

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

        let err = client.api().me().await.unwrap_err();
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
    async fn binary_download_sends_auth_headers_and_decodes_401() {
        use axum::extract::Path;
        use axum::http::{HeaderMap, StatusCode};
        use axum::response::IntoResponse;
        use axum::{Router, routing::get};

        let machine_id = Uuid::new_v4();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/api/machines/{id}/screenshot",
            get(move |Path(id): Path<Uuid>, headers: HeaderMap| async move {
                assert_eq!(id, machine_id);
                let auth = headers
                    .get(reqwest::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok());
                let cf_id = headers
                    .get("cf-access-client-id")
                    .and_then(|v| v.to_str().ok());
                let cf_sec = headers
                    .get("cf-access-client-secret")
                    .and_then(|v| v.to_str().ok());
                if auth != Some("Bearer lab_download_tok")
                    || cf_id != Some("cf-id-1")
                    || cf_sec != Some("cf-sec-1")
                {
                    return (
                        StatusCode::UNAUTHORIZED,
                        r#"{"code":"unauthenticated","message":"missing auth"}"#,
                    )
                        .into_response();
                }
                (StatusCode::OK, b"\x89PNG\r\n\x1a\nfake".to_vec()).into_response()
            }),
        );
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Client::with_auth(
            &format!("http://{addr}"),
            ClientAuth {
                token: Some("lab_download_tok".into()),
                cf_client_id: Some("cf-id-1".into()),
                cf_client_secret: Some("cf-sec-1".into()),
                ca_cert: None,
            },
        )
        .unwrap();

        let bytes = client
            .api()
            .guest_screenshot(machine_id, false, None)
            .await
            .unwrap();
        assert_eq!(bytes, b"\x89PNG\r\n\x1a\nfake");

        // Unauthenticated client receives 401 ApiError cleanly.
        let unauth = Client::new(&format!("http://{addr}")).unwrap();
        let err = unauth
            .api()
            .guest_screenshot(machine_id, false, None)
            .await
            .unwrap_err();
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

    #[tokio::test]
    async fn media_http_methods_hit_expected_routes_and_payloads() {
        use std::sync::{Arc, Mutex};

        use axum::extract::{Path, State};
        use axum::http::StatusCode;
        use axum::routing::{get, post};
        use axum::{Json, Router};
        use lab_core::{JobKind, JobState};

        let mid = Uuid::new_v4();
        let iso_id = Uuid::new_v4();
        let jid = Uuid::new_v4();
        let captured_attach: Arc<Mutex<Option<AttachMediaRequest>>> = Arc::new(Mutex::new(None));
        let captured_eject: Arc<Mutex<Option<EjectMediaRequest>>> = Arc::new(Mutex::new(None));
        let attach_state = Arc::clone(&captured_attach);
        let eject_state = Arc::clone(&captured_eject);
        let ret_machine = machine("iso-vm", &mid.to_string());

        let app = Router::new()
            .route(
                "/api/machines/{id}/media",
                get(move |Path(id): Path<Uuid>| async move {
                    assert_eq!(id, mid);
                    Json(vec![AttachedMedia {
                        target_dev: "sda".into(),
                        image_id: Some(iso_id),
                        image_name: Some("Alpine 3.21".into()),
                        boot_order: Some(1),
                    }])
                })
                .post(
                    move |Path(id): Path<Uuid>,
                          State(cap): State<Arc<Mutex<Option<AttachMediaRequest>>>>,
                          Json(req): Json<AttachMediaRequest>| async move {
                        assert_eq!(id, mid);
                        *cap.lock().unwrap() = Some(req);
                        (
                            StatusCode::ACCEPTED,
                            Json(Job {
                                id: jid,
                                kind: JobKind::UpdateMedia,
                                state: JobState::Queued,
                                machine_id: Some(id),
                                machine_name: None,
                                machine_imported: None,
                                user_id: Some(Uuid::nil()),
                                message: "Attaching ISO".into(),
                                progress: None,
                                eta_seconds: None,
                                step_index: None,
                                step_count: None,
                                step_label: None,
                                steps: vec![],
                                error: None,
                                created_at: time::OffsetDateTime::UNIX_EPOCH,
                                updated_at: time::OffsetDateTime::UNIX_EPOCH,
                            }),
                        )
                    },
                )
                .with_state(attach_state),
            )
            .route(
                "/api/machines/{id}/media/eject",
                post(
                    move |Path(id): Path<Uuid>,
                          State(cap): State<Arc<Mutex<Option<EjectMediaRequest>>>>,
                          Json(req): Json<EjectMediaRequest>| {
                        let m = ret_machine.clone();
                        async move {
                            assert_eq!(id, mid);
                            *cap.lock().unwrap() = Some(req);
                            Json(m)
                        }
                    },
                )
                .with_state(eject_state),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Client::new(&format!("http://{addr}")).unwrap();

        let slots = client.list_media(mid).await.unwrap();
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].target_dev, "sda");
        assert_eq!(slots[0].image_id, Some(iso_id));

        let job = client
            .attach_media(
                mid,
                &AttachMediaRequest {
                    image_id: iso_id,
                    target_dev: Some("sdb".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(job.id, jid);
        assert_eq!(job.kind, JobKind::UpdateMedia);
        let seen_attach = captured_attach.lock().unwrap().take().unwrap();
        assert_eq!(seen_attach.image_id, iso_id);
        assert_eq!(seen_attach.target_dev.as_deref(), Some("sdb"));

        let updated = client
            .eject_media(
                mid,
                &EjectMediaRequest {
                    target_dev: Some("sda".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(updated.id, mid);
        let seen_eject = captured_eject.lock().unwrap().take().unwrap();
        assert_eq!(seen_eject.target_dev.as_deref(), Some("sda"));

        srv.abort();
    }

    #[tokio::test]
    async fn node_update_overview_gets_update_policy_endpoint() {
        use axum::{Json, Router, routing::get};
        use lab_core::{NodeReleaseAsset, NodeUpdatePolicy, NodeUpdatePolicyMode};

        let expected = NodeUpdateOverview {
            controller_version: "0.4.0".into(),
            policy: NodeUpdatePolicy {
                mode: NodeUpdatePolicyMode::Auto,
                ..NodeUpdatePolicy::default()
            },
            rollout: None,
            recent_updates: vec![],
            hosted_releases: vec![NodeReleaseAsset {
                version: "0.4.0".into(),
                target_triple: "x86_64-unknown-linux-gnu".into(),
                filename: "lab-node-v0.4.0-x86_64-unknown-linux-gnu".into(),
                sha256: "abcdef0123456789".into(),
                size_bytes: 12_345_678,
                uploaded_at: time::OffsetDateTime::UNIX_EPOCH,
            }],
        };
        let body = expected.clone();
        let app = Router::new().route(
            "/api/nodes/update-policy",
            get(move || {
                let body = body.clone();
                async move { Json(body) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Client::new(&format!("http://{addr}")).unwrap();
        let (overview, raw) = client.node_update_overview().await.unwrap();
        assert_eq!(overview.controller_version, "0.4.0");
        assert_eq!(overview.policy.mode, NodeUpdatePolicyMode::Auto);
        assert_eq!(overview.hosted_releases.len(), 1);
        assert_eq!(raw["controller_version"], "0.4.0");

        srv.abort();
    }
}
