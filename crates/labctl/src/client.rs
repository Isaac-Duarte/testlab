//! Thin HTTP client for `labd`'s JSON API (`/api/*`).
//!
//! Every non-2xx response is decoded into [`ClientError::Api`] carrying `labd`'s [`ApiError`]
//! message and hint verbatim, while transport failures become [`ClientError::Unreachable`].

use std::fmt;
use std::time::Duration;

use lab_core::{
    AgentProfile, ApiError, CatalogResponse, CreateMachineRequest, CreateMachineResponse,
    GuestExecRequest, GuestExecResponse, GuestPullFileRequest, GuestPullFileResponse,
    GuestPushFileRequest, HostCapacity, Image, Job, JobLogLine, Machine, MachineAgent,
    MachineLogin, MakeImageRequest, MakeImageResponse, NetworkCondition, NetworkOptions,
    ResizeMachineRequest, Snapshot, UpdateMachineRequest, User,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;

pub const DEFAULT_URL: &str = "http://127.0.0.1:7610";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq)]
pub enum ClientError {
    /// labd answered with a non-2xx status.
    Api { status: u16, error: ApiError },
    /// Couldn't talk to labd at all.
    Unreachable { url: String, detail: String },
    /// A problem on our side (bad input, unexpected response).
    Local {
        message: String,
        hint: Option<String>,
    },
}

impl ClientError {
    pub fn local(message: impl Into<String>, hint: Option<&str>) -> Self {
        Self::Local {
            message: message.into(),
            hint: hint.map(str::to_owned),
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Api { error, .. } => error.message.clone(),
            Self::Unreachable { url, detail } => format!("can't reach labd at {url} ({detail})"),
            Self::Local { message, .. } => message.clone(),
        }
    }

    pub fn hint(&self) -> Option<String> {
        match self {
            Self::Api { error, .. } => error.hint.clone(),
            Self::Unreachable { .. } => Some(
                "Is labd running? `labctl doctor` checks it. Otherwise pass --url (or set LABCTL_URL)."
                    .into(),
            ),
            Self::Local { hint, .. } => hint.clone(),
        }
    }

    /// What `labctl` prints on stderr: the message, then the hint, then (for auth
    /// failures) how CLI auth works.
    pub fn render(&self) -> String {
        let mut out = format!("error: {}\n", self.message());
        if let Some(h) = self.hint() {
            let _ = std::fmt::Write::write_fmt(&mut out, format_args!("  hint: {h}\n"));
        }
        if matches!(self, Self::Api { status: 401, .. }) {
            out.push_str(
                "  note: labd knows you by your Tailscale identity, and requests from 127.0.0.1 have none. \
                 Use the portal's tailnet address with --url, or run labd in dev mode. See `labctl --help`.\n",
            );
        }
        out
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for ClientError {}

pub type ClientResult<T> = Result<T, ClientError>;

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base: String,
}

impl Client {
    pub fn new(base_url: &str) -> ClientResult<Self> {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .user_agent(concat!("labctl/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| ClientError::local(format!("can't set up HTTP: {e}"), None))?;
        Ok(Self {
            http,
            base: base_url.trim_end_matches('/').to_owned(),
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base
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
        let mut req = self.http.request(method, &url);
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
        let url = format!("{}/api/images/logs/{job}", self.base);
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| ClientError::Unreachable {
                url: self.base.clone(),
                detail: e.to_string(),
            })?;
        let status = resp.status();
        let bytes = resp.bytes().await.unwrap_or_default();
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
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub async fn agent_profiles(&self) -> ClientResult<(Vec<AgentProfile>, Value)> {
        self.get("/api/agent-profiles").await
    }

    pub async fn machine_agent(&self, machine: Uuid) -> ClientResult<(MachineAgent, Value)> {
        self.get(&format!("/api/machines/{machine}/agent")).await
    }

    /// `POST /api/machines/{id}/agent/{action}` (install, uninstall, check, logs).
    pub async fn agent_action(
        &self,
        machine: Uuid,
        action: &str,
        body: Option<Value>,
    ) -> ClientResult<(Job, Value)> {
        self.post(&format!("/api/machines/{machine}/agent/{action}"), body)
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
        let url = format!("{}{path}", self.base);
        let mut req = self.http.get(&url);
        if let Some(t) = timeout {
            req = req.timeout(t);
        }
        let resp = req.send().await.map_err(|e| ClientError::Unreachable {
            url: self.base.clone(),
            detail: e.to_string(),
        })?;
        let status = resp.status();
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
        Ok(bytes.to_vec())
    }

    /// Download a machine's collected agent logs zip (`GET /api/machines/{id}/agent/logs/{job_id}`).
    pub async fn agent_logs_zip(&self, machine: Uuid, job: Uuid) -> ClientResult<Vec<u8>> {
        self.download_with_timeout(
            &format!("/api/machines/{machine}/agent/logs/{job}"),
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
        self.get(if all {
            "/api/machines?all=true"
        } else {
            "/api/machines"
        })
        .await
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
        let id_seg = encode_segment(&id.to_string());
        self.download_with_timeout(
            &format!("/api/machines/{id_seg}/screenshot"),
            Some(Duration::from_secs(60)),
        )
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

    /// Find a machine by id, unique id prefix (as shown by `labctl machines`) or name.
    pub async fn resolve(&self, query: &str) -> ClientResult<Machine> {
        if let Ok(id) = query.parse::<Uuid>() {
            return Ok(self.machine(id).await?.0);
        }
        // `all=true` is ignored for non-admins, so this is "every machine I can see".
        let (list, _) = self.machines(true).await?;
        resolve_machine(&list, query).cloned()
    }

    /// Poll a job until it finishes (or `timeout` passes).
    pub async fn wait_job(&self, id: Uuid, timeout: Duration) -> ClientResult<Job> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let (job, _) = self.job(id).await?;
            if is_finished(&job) {
                return Ok(job);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(ClientError::local(
                    format!(
                        "job {id} is still {} after {}s",
                        crate::render::label(&job.state),
                        timeout.as_secs()
                    ),
                    Some("It keeps running in labd; follow it with `labctl jobs`."),
                ));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

pub fn is_finished(job: &Job) -> bool {
    use lab_core::JobState::{Cancelled, Failed, Succeeded};
    matches!(job.state, Succeeded | Failed | Cancelled)
}

/// RFC 3986 unreserved characters left unencoded in a path segment.
const SEGMENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Percent-encode a path segment (snapshot names are restricted, but be safe).
fn encode_segment(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, SEGMENT).to_string()
}

/// Resolve an [`Image`] by exact id, exact or case-insensitive name, or unique id prefix.
///
/// Mirrors [`resolve_machine`] so `labctl create --image`, `labctl image delete/backup`, and
/// `labctl mcp` all accept image names as advertised in `--help` while keeping UUID and unique
/// prefix lookups working.
pub fn resolve_image<'a>(images: &'a [Image], query: &str) -> ClientResult<&'a Image> {
    if let Ok(id) = query.parse::<Uuid>()
        && let Some(img) = images.iter().find(|i| i.id == id)
    {
        return Ok(img);
    }
    let by_name: Vec<&Image> = images.iter().filter(|i| i.name == query).collect();
    match by_name.len() {
        1 => return Ok(by_name[0]),
        n if n > 1 => {
            let ids: Vec<String> = by_name.iter().map(|i| i.id.to_string()).collect();
            return Err(ClientError::local(
                format!("{n} images are called '{query}'"),
                Some(&format!("Use the id instead: {}", ids.join(", "))),
            ));
        }
        _ => {}
    }
    let q_lower = query.to_lowercase();
    let by_ci_name: Vec<&Image> = images
        .iter()
        .filter(|i| i.name.to_lowercase() == q_lower)
        .collect();
    match by_ci_name.len() {
        1 => return Ok(by_ci_name[0]),
        n if n > 1 => {
            let ids: Vec<String> = by_ci_name.iter().map(|i| i.id.to_string()).collect();
            return Err(ClientError::local(
                format!("{n} images match the name '{query}'"),
                Some(&format!("Use the id instead: {}", ids.join(", "))),
            ));
        }
        _ => {}
    }
    let q_hex = query.to_ascii_lowercase();
    if !q_hex.is_empty() && q_hex.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        let by_id: Vec<&Image> = images
            .iter()
            .filter(|i| i.id.to_string().starts_with(&q_hex))
            .collect();
        match by_id.len() {
            1 => return Ok(by_id[0]),
            n if n > 1 => {
                return Err(ClientError::local(
                    format!("'{query}' matches {n} image ids"),
                    Some("Type more of the id."),
                ));
            }
            _ => {}
        }
    }
    Err(ClientError::local(
        format!("There's no image called '{query}'"),
        Some("Run `labctl images` to list names and ids."),
    ))
}

/// Resolve a [`Machine`] by exact name or unique id prefix (at least 4 hex characters).
pub fn resolve_machine<'a>(machines: &'a [Machine], query: &str) -> ClientResult<&'a Machine> {
    let by_name: Vec<&Machine> = machines.iter().filter(|m| m.name == query).collect();
    match by_name.len() {
        1 => return Ok(by_name[0]),
        n if n > 1 => {
            let ids: Vec<String> = by_name.iter().map(|m| m.id.to_string()).collect();
            return Err(ClientError::local(
                format!("{n} machines are called '{query}'"),
                Some(&format!("Use the id instead: {}", ids.join(", "))),
            ));
        }
        _ => {}
    }
    let q = query.to_ascii_lowercase();
    if q.len() >= 4 && q.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        let by_id: Vec<&Machine> = machines
            .iter()
            .filter(|m| m.id.to_string().starts_with(&q))
            .collect();
        match by_id.len() {
            1 => return Ok(by_id[0]),
            n if n > 1 => {
                return Err(ClientError::local(
                    format!("'{query}' matches {n} machine ids"),
                    Some("Type more of the id."),
                ));
            }
            _ => {}
        }
    }
    Err(ClientError::local(
        format!("There's no machine called '{query}' that you can see"),
        Some("Run `labctl machines` to list names and ids."),
    ))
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
            backend_ref: format!("tl-{name}"),
            state: MachineState::Running,
            resources: Resources {
                vcpus: 2,
                memory_mib: 2048,
                disk_gib: 24,
            },
            agent_profile_id: None,
            agent_installed: false,
            agent_state: lab_core::AgentState::NotInstalled,
            agent_version: None,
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
                hint: Some("Open Testlab from a device on the tailnet".into()),
                field: None,
            },
        };
        let r = e.render();
        assert!(r.starts_with(
            "error: Couldn't identify you\n  hint: Open Testlab from a device on the tailnet\n  note: "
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
}
