//! Transport abstraction and typed Testlab API client used by MCP tool handlers.
//!
//! - `labctl` implements [`ApiTransport`] over HTTP using `reqwest`.
//! - `labd` implements [`ApiTransport`] in-process using `tower::ServiceExt::oneshot`.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use lab_core::{
    CatalogResponse, ClipboardRequest, ClipboardResponse, CloneMachineRequest, ConsoleRecording,
    CreateMachineRequest, CreateMachineResponse, CreateMachinesRequest, CreateMachinesResponse,
    FocusWindowRequest, GuestActRequest, GuestActResponse, GuestActStep, GuestExecRequest,
    GuestExecResponse, GuestPullFileRequest, GuestPullFileResponse, GuestPushFileRequest,
    GuestTypeSecretRequest, GuestWaitForRequest, GuestWaitForResponse, HitlApproval, HitlRequest,
    HostCapacity, Image, InstallPackRequest, Job, JobLogLine, KeepRunningRequest, Machine,
    MachinePackDetail, MakeImageRequest, MakeImageResponse, MouseRequest, MouseResponse,
    NetworkCondition, NetworkOptions, NodeInfo, PackProfile, ResizeMachineRequest,
    RunPackActionRequest, RunRunbookRequest, RunbookRunResult, RunbookScript, ScreenshotFormat,
    SendKeysRequest, SendKeysResponse, SetExpiryRequest, Snapshot, SoftwarePack,
    SoftwarePackSummary, TrajectoryEvent, UiTreeRequest, UiTreeResponse, UnlockGuestResponse, User,
    WaitGuestRequest, WaitGuestResponse,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::{ClientError, ClientResult};
use crate::helpers::{encode_segment, resolve_machine};

/// Raw binary HTTP response paired with lowercased HTTP header names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryResponse {
    pub bytes: Vec<u8>,
    pub headers: BTreeMap<String, String>,
}

impl BinaryResponse {
    /// Look up a header value case-insensitively (expects lowercased keys in `headers`).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

/// HTTP method used by [`ApiTransport::request_json`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

/// Low-level request transport connecting MCP tool dispatch to `labd`'s `/api/*` surface.
#[async_trait]
pub trait ApiTransport: Send + Sync {
    /// Send a JSON API request to `path` (e.g. `"/api/machines"`) and return the parsed JSON body
    /// (or [`Value::Null`] for an empty 2xx response).
    async fn request_json(
        &self,
        method: HttpMethod,
        path: &str,
        body: Option<Value>,
        timeout: Option<Duration>,
    ) -> ClientResult<Value>;

    /// Perform a `GET` request to `path` returning raw response bytes (PNG screenshot, logs zip).
    async fn get_bytes(&self, path: &str, timeout: Option<Duration>) -> ClientResult<Vec<u8>>;

    /// Perform a `GET` request to `path` returning raw bytes plus lowercased response headers.
    ///
    /// Defaults to delegating to [`Self::get_bytes`] with an empty header map for transports that
    /// do not expose response headers.
    async fn get_bytes_with_headers(
        &self,
        path: &str,
        timeout: Option<Duration>,
    ) -> ClientResult<BinaryResponse> {
        let bytes = self.get_bytes(path, timeout).await?;
        Ok(BinaryResponse {
            bytes,
            headers: BTreeMap::new(),
        })
    }
}

/// Typed Testlab API wrapper backed by any [`ApiTransport`].
pub struct ApiClient<'a, T: ApiTransport + ?Sized> {
    transport: &'a T,
}

impl<'a, T: ApiTransport + ?Sized> ApiClient<'a, T> {
    /// Wrap a transport reference in a typed API client.
    pub const fn new(transport: &'a T) -> Self {
        Self { transport }
    }

    async fn decode<R: DeserializeOwned>(
        &self,
        method: HttpMethod,
        path: &str,
        body: Option<Value>,
        timeout: Option<Duration>,
    ) -> ClientResult<R> {
        let raw = self
            .transport
            .request_json(method, path, body, timeout)
            .await?;
        serde_json::from_value(raw).map_err(|e| {
            ClientError::local(format!("labd returned an unexpected shape: {e}"), None)
        })
    }

    pub async fn me(&self) -> ClientResult<User> {
        self.decode(HttpMethod::Get, "/api/me", None, None).await
    }

    pub async fn capacity(&self) -> ClientResult<HostCapacity> {
        self.decode(HttpMethod::Get, "/api/host/capacity", None, None)
            .await
    }

    pub async fn nodes(&self) -> ClientResult<Vec<NodeInfo>> {
        self.decode(HttpMethod::Get, "/api/nodes", None, None).await
    }

    pub async fn catalog(&self) -> ClientResult<CatalogResponse> {
        self.decode(HttpMethod::Get, "/api/catalog", None, None)
            .await
    }

    pub async fn images(&self) -> ClientResult<Vec<Image>> {
        self.decode(HttpMethod::Get, "/api/images", None, None)
            .await
    }

    pub async fn packs(&self) -> ClientResult<Vec<SoftwarePackSummary>> {
        self.decode(HttpMethod::Get, "/api/packs", None, None).await
    }

    pub async fn pack(&self, id: Uuid) -> ClientResult<SoftwarePack> {
        self.decode(HttpMethod::Get, &format!("/api/packs/{id}"), None, None)
            .await
    }

    pub async fn pack_profiles(&self, pack_id: Option<Uuid>) -> ClientResult<Vec<PackProfile>> {
        let path = match pack_id {
            Some(pid) => format!("/api/pack-profiles?pack_id={pid}"),
            None => "/api/pack-profiles".to_owned(),
        };
        self.decode(HttpMethod::Get, &path, None, None).await
    }

    pub async fn runbooks(&self) -> ClientResult<Vec<RunbookScript>> {
        self.decode(HttpMethod::Get, "/api/runbooks", None, None)
            .await
    }

    pub async fn machines(&self, all: bool) -> ClientResult<Vec<Machine>> {
        let path = if all {
            "/api/machines?all=true"
        } else {
            "/api/machines"
        };
        self.decode(HttpMethod::Get, path, None, None).await
    }

    pub async fn machine(&self, id: Uuid) -> ClientResult<Machine> {
        self.decode(HttpMethod::Get, &format!("/api/machines/{id}"), None, None)
            .await
    }

    /// Resolve a machine by full UUID, exact name, or unique UUID prefix.
    pub async fn resolve(&self, query: &str) -> ClientResult<Machine> {
        if let Ok(id) = query.parse::<Uuid>() {
            return self.machine(id).await;
        }
        let list = self.machines(true).await?;
        resolve_machine(&list, query).cloned()
    }

    pub async fn snapshots(&self, id: Uuid) -> ClientResult<Vec<Snapshot>> {
        self.decode(
            HttpMethod::Get,
            &format!("/api/machines/{id}/snapshots"),
            None,
            None,
        )
        .await
    }

    pub async fn recordings(&self, id: Uuid) -> ClientResult<Vec<ConsoleRecording>> {
        self.decode(
            HttpMethod::Get,
            &format!("/api/machines/{id}/recordings"),
            None,
            None,
        )
        .await
    }

    pub async fn jobs(&self, machine_id: Option<Uuid>) -> ClientResult<Vec<Job>> {
        let path = match machine_id {
            Some(id) => format!("/api/jobs?machine_id={id}"),
            None => "/api/jobs".to_owned(),
        };
        self.decode(HttpMethod::Get, &path, None, None).await
    }

    pub async fn job(&self, id: Uuid) -> ClientResult<Job> {
        self.decode(HttpMethod::Get, &format!("/api/jobs/{id}"), None, None)
            .await
    }

    pub async fn job_log(&self, id: Uuid, tail: Option<u32>) -> ClientResult<Vec<JobLogLine>> {
        let path = match tail {
            Some(n) => format!("/api/jobs/{id}/log?limit={n}"),
            None => format!("/api/jobs/{id}/log"),
        };
        self.decode(HttpMethod::Get, &path, None, None).await
    }

    pub async fn cancel_job(&self, id: Uuid) -> ClientResult<Job> {
        self.decode(
            HttpMethod::Post,
            &format!("/api/jobs/{id}/cancel"),
            None,
            None,
        )
        .await
    }

    pub async fn create_machine(
        &self,
        req: &CreateMachineRequest,
    ) -> ClientResult<CreateMachineResponse> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.decode(HttpMethod::Post, "/api/machines", Some(body), None)
            .await
    }

    pub async fn create_machines(
        &self,
        req: &CreateMachinesRequest,
    ) -> ClientResult<CreateMachinesResponse> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.decode(HttpMethod::Post, "/api/machines/batch", Some(body), None)
            .await
    }

    pub async fn set_expiry(&self, id: Uuid, req: &SetExpiryRequest) -> ClientResult<Machine> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.decode(
            HttpMethod::Put,
            &format!("/api/machines/{id}/expiry"),
            Some(body),
            None,
        )
        .await
    }

    pub async fn set_keep_running(
        &self,
        id: Uuid,
        req: &KeepRunningRequest,
    ) -> ClientResult<Machine> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.decode(
            HttpMethod::Put,
            &format!("/api/machines/{id}/keep-running"),
            Some(body),
            None,
        )
        .await
    }

    pub async fn start(&self, id: Uuid) -> ClientResult<Job> {
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{id}/start"),
            None,
            None,
        )
        .await
    }

    pub async fn stop(&self, id: Uuid, force: bool) -> ClientResult<Job> {
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{id}/stop"),
            Some(json!({ "force": force })),
            None,
        )
        .await
    }

    pub async fn hibernate(&self, id: Uuid) -> ClientResult<Job> {
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{id}/hibernate"),
            None,
            None,
        )
        .await
    }

    pub async fn reboot(&self, id: Uuid) -> ClientResult<Job> {
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{id}/reboot"),
            None,
            None,
        )
        .await
    }

    pub async fn resize_machine(&self, id: Uuid, req: &ResizeMachineRequest) -> ClientResult<Job> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{id}/resize"),
            Some(body),
            None,
        )
        .await
    }

    pub async fn clone_machine(
        &self,
        id: Uuid,
        req: &CloneMachineRequest,
    ) -> ClientResult<CreateMachineResponse> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{id}/clone"),
            Some(body),
            None,
        )
        .await
    }

    pub async fn delete_machine(&self, id: Uuid, confirm_name: &str) -> ClientResult<Job> {
        self.decode(
            HttpMethod::Delete,
            &format!("/api/machines/{id}"),
            Some(json!({ "confirm_name": confirm_name })),
            None,
        )
        .await
    }

    pub async fn snapshot(&self, id: Uuid, name: &str, description: &str) -> ClientResult<Job> {
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{id}/snapshots"),
            Some(json!({ "name": name, "description": description })),
            None,
        )
        .await
    }

    pub async fn revert(&self, id: Uuid, name: &str) -> ClientResult<Job> {
        let seg = encode_segment(name);
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{id}/snapshots/{seg}/revert"),
            None,
            None,
        )
        .await
    }

    pub async fn delete_snapshot(&self, id: Uuid, name: &str) -> ClientResult<Job> {
        let seg = encode_segment(name);
        self.decode(
            HttpMethod::Delete,
            &format!("/api/machines/{id}/snapshots/{seg}"),
            None,
            None,
        )
        .await
    }

    pub async fn make_image(
        &self,
        id: Uuid,
        req: &MakeImageRequest,
    ) -> ClientResult<MakeImageResponse> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{id}/make-image"),
            Some(body),
            None,
        )
        .await
    }

    pub async fn network_options(&self) -> ClientResult<NetworkOptions> {
        self.decode(HttpMethod::Get, "/api/network-conditions", None, None)
            .await
    }

    pub async fn set_network(&self, id: Uuid, cond: &NetworkCondition) -> ClientResult<Machine> {
        let body = serde_json::to_value(cond)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.decode(
            HttpMethod::Put,
            &format!("/api/machines/{id}/network"),
            Some(body),
            None,
        )
        .await
    }

    pub async fn machine_packs(&self, id: Uuid) -> ClientResult<Vec<MachinePackDetail>> {
        self.decode(
            HttpMethod::Get,
            &format!("/api/machines/{id}/packs"),
            None,
            None,
        )
        .await
    }

    pub async fn install_pack(
        &self,
        machine_id: Uuid,
        pack_id: Uuid,
        req: &InstallPackRequest,
    ) -> ClientResult<Job> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{machine_id}/packs/{pack_id}/install"),
            Some(body),
            None,
        )
        .await
    }

    pub async fn uninstall_pack(&self, machine_id: Uuid, pack_id: Uuid) -> ClientResult<Job> {
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{machine_id}/packs/{pack_id}/uninstall"),
            None,
            None,
        )
        .await
    }

    pub async fn check_pack_health(&self, machine_id: Uuid, pack_id: Uuid) -> ClientResult<Job> {
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{machine_id}/packs/{pack_id}/check"),
            None,
            None,
        )
        .await
    }

    pub async fn collect_pack_logs(&self, machine_id: Uuid, pack_id: Uuid) -> ClientResult<Job> {
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{machine_id}/packs/{pack_id}/logs"),
            None,
            None,
        )
        .await
    }

    pub async fn pack_logs_zip(
        &self,
        machine_id: Uuid,
        pack_id: Uuid,
        job_id: Uuid,
    ) -> ClientResult<Vec<u8>> {
        self.transport
            .get_bytes(
                &format!("/api/machines/{machine_id}/packs/{pack_id}/logs/{job_id}"),
                Some(Duration::from_secs(120)),
            )
            .await
    }

    pub async fn run_pack_action(
        &self,
        machine_id: Uuid,
        pack_id: Uuid,
        action_slug: &str,
        req: &RunPackActionRequest,
    ) -> ClientResult<Job> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        let seg = encode_segment(action_slug);
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{machine_id}/packs/{pack_id}/actions/{seg}"),
            Some(body),
            None,
        )
        .await
    }

    pub async fn run_runbook(
        &self,
        machine_id: Uuid,
        slug: &str,
        req: &RunRunbookRequest,
    ) -> ClientResult<Job> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        let seg = encode_segment(slug);
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{machine_id}/runbooks/{seg}/run"),
            Some(body),
            None,
        )
        .await
    }

    pub async fn runbook_result(
        &self,
        machine_id: Uuid,
        job_id: Uuid,
    ) -> ClientResult<RunbookRunResult> {
        self.decode(
            HttpMethod::Get,
            &format!("/api/machines/{machine_id}/runbooks/runs/{job_id}"),
            None,
            None,
        )
        .await
    }

    pub async fn runbook_bundle_zip(
        &self,
        machine_id: Uuid,
        job_id: Uuid,
    ) -> ClientResult<Vec<u8>> {
        self.transport
            .get_bytes(
                &format!("/api/machines/{machine_id}/runbooks/bundles/{job_id}"),
                Some(Duration::from_secs(120)),
            )
            .await
    }

    pub async fn guest_exec(
        &self,
        id: Uuid,
        req: &GuestExecRequest,
    ) -> ClientResult<GuestExecResponse> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        let timeout =
            Duration::from_secs(u64::from(req.timeout_secs.unwrap_or(60)).clamp(1, 600) + 30);
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{id}/exec"),
            Some(body),
            Some(timeout),
        )
        .await
    }

    pub async fn guest_screenshot(
        &self,
        id: Uuid,
        grid: bool,
        region: Option<(u32, u32, u32, u32)>,
    ) -> ClientResult<Vec<u8>> {
        self.guest_screenshot_with_options(id, grid, region, None, None)
            .await
            .map(|r| r.bytes)
    }

    pub async fn guest_screenshot_with_options(
        &self,
        id: Uuid,
        grid: bool,
        region: Option<(u32, u32, u32, u32)>,
        max_long_edge: Option<u32>,
        format: Option<ScreenshotFormat>,
    ) -> ClientResult<BinaryResponse> {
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
            format!("/api/machines/{id}/screenshot")
        } else {
            format!("/api/machines/{id}/screenshot?{}", params.join("&"))
        };
        self.transport
            .get_bytes_with_headers(&path, Some(Duration::from_secs(45)))
            .await
    }

    pub async fn guest_push_file(&self, id: Uuid, req: &GuestPushFileRequest) -> ClientResult<()> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.transport
            .request_json(
                HttpMethod::Post,
                &format!("/api/machines/{id}/files/push"),
                Some(body),
                Some(Duration::from_secs(120)),
            )
            .await?;
        Ok(())
    }

    pub async fn guest_pull_file(
        &self,
        id: Uuid,
        req: &GuestPullFileRequest,
    ) -> ClientResult<GuestPullFileResponse> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{id}/files/pull"),
            Some(body),
            Some(Duration::from_secs(120)),
        )
        .await
    }

    pub async fn guest_unlock(&self, id: Uuid) -> ClientResult<UnlockGuestResponse> {
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{id}/unlock"),
            None,
            Some(Duration::from_secs(60)),
        )
        .await
    }

    pub async fn guest_send_keys(
        &self,
        id: Uuid,
        req: &SendKeysRequest,
    ) -> ClientResult<SendKeysResponse> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{id}/keys"),
            Some(body),
            Some(Duration::from_secs(60)),
        )
        .await
    }

    pub async fn guest_mouse(&self, id: Uuid, req: &MouseRequest) -> ClientResult<MouseResponse> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{id}/mouse"),
            Some(body),
            Some(Duration::from_secs(60)),
        )
        .await
    }

    pub async fn wait_guest(
        &self,
        id: Uuid,
        req: &WaitGuestRequest,
    ) -> ClientResult<WaitGuestResponse> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        let http_timeout =
            Duration::from_secs(u64::from(req.timeout_secs.unwrap_or(120)).clamp(1, 600) + 30);
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{id}/wait-guest"),
            Some(body),
            Some(http_timeout),
        )
        .await
    }

    pub async fn guest_ui_tree(
        &self,
        id: Uuid,
        req: &UiTreeRequest,
    ) -> ClientResult<UiTreeResponse> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{id}/ui-tree"),
            Some(body),
            Some(Duration::from_secs(60)),
        )
        .await
    }

    pub async fn guest_clipboard(
        &self,
        id: Uuid,
        req: &ClipboardRequest,
    ) -> ClientResult<ClipboardResponse> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{id}/clipboard"),
            Some(body),
            Some(Duration::from_secs(45)),
        )
        .await
    }

    pub async fn guest_release_inputs(&self, id: Uuid) -> ClientResult<Value> {
        self.transport
            .request_json(
                HttpMethod::Post,
                &format!("/api/machines/{id}/release-inputs"),
                None,
                Some(Duration::from_secs(30)),
            )
            .await
    }

    pub async fn guest_focus_window(
        &self,
        id: Uuid,
        req: &FocusWindowRequest,
    ) -> ClientResult<Value> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.transport
            .request_json(
                HttpMethod::Post,
                &format!("/api/machines/{id}/focus-window"),
                Some(body),
                Some(Duration::from_secs(45)),
            )
            .await
    }

    pub async fn guest_act(
        &self,
        id: Uuid,
        req: &GuestActRequest,
    ) -> ClientResult<GuestActResponse> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        let steps_ms: u64 = req.steps.iter().fold(0u64, |acc, step| {
            let extra = match step {
                GuestActStep::Sleep { ms } => u64::from(*ms),
                GuestActStep::HoldKey { hold_ms, .. } => u64::from(*hold_ms),
                GuestActStep::Type { text, delay_ms, .. } => {
                    u64::from(delay_ms.unwrap_or(40)).saturating_mul(text.chars().count() as u64)
                }
                GuestActStep::Key { keys, delay_ms } => {
                    u64::from(delay_ms.unwrap_or(40)).saturating_mul(keys.len() as u64)
                }
                _ => 0,
            };
            acc.saturating_add(extra)
        });
        let settle_ms = req
            .settle
            .as_ref()
            .map_or(0, |s| u64::from(s.effective_timeout_ms()));
        let http_timeout =
            Duration::from_secs(steps_ms.saturating_add(settle_ms).div_ceil(1000).min(600) + 120);
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{id}/act"),
            Some(body),
            Some(http_timeout),
        )
        .await
    }

    pub async fn guest_wait_for(
        &self,
        id: Uuid,
        req: &GuestWaitForRequest,
    ) -> ClientResult<GuestWaitForResponse> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        let wait_secs = u64::from(req.timeout_ms.unwrap_or(15_000)).div_ceil(1000);
        let http_timeout = Duration::from_secs(wait_secs.clamp(1, 300) + 30);
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{id}/wait-for"),
            Some(body),
            Some(http_timeout),
        )
        .await
    }

    pub async fn guest_type_secret(
        &self,
        id: Uuid,
        req: &GuestTypeSecretRequest,
    ) -> ClientResult<Value> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.transport
            .request_json(
                HttpMethod::Post,
                &format!("/api/machines/{id}/type-secret"),
                Some(body),
                Some(Duration::from_secs(60)),
            )
            .await
    }

    pub async fn guest_request_human(
        &self,
        id: Uuid,
        req: &HitlRequest,
    ) -> ClientResult<HitlApproval> {
        let body = serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))?;
        self.decode(
            HttpMethod::Post,
            &format!("/api/machines/{id}/hitl/request"),
            Some(body),
            Some(Duration::from_secs(30)),
        )
        .await
    }

    pub async fn guest_check_human(
        &self,
        id: Uuid,
        approval_id: Uuid,
    ) -> ClientResult<HitlApproval> {
        self.decode(
            HttpMethod::Get,
            &format!("/api/machines/{id}/hitl/{approval_id}"),
            None,
            Some(Duration::from_secs(30)),
        )
        .await
    }

    pub async fn guest_recording_start(&self, id: Uuid) -> ClientResult<Value> {
        self.transport
            .request_json(
                HttpMethod::Post,
                &format!("/api/machines/{id}/recordings/headless/start"),
                Some(json!({})),
                Some(Duration::from_secs(30)),
            )
            .await
    }

    pub async fn guest_recording_stop(&self, id: Uuid) -> ClientResult<Value> {
        self.transport
            .request_json(
                HttpMethod::Post,
                &format!("/api/machines/{id}/recordings/headless/stop"),
                Some(json!({})),
                Some(Duration::from_secs(30)),
            )
            .await
    }

    pub async fn machine_trajectory(
        &self,
        id: Uuid,
        limit: Option<u32>,
    ) -> ClientResult<Vec<TrajectoryEvent>> {
        let path = match limit {
            Some(n) => format!("/api/machines/{id}/trajectory?limit={n}"),
            None => format!("/api/machines/{id}/trajectory"),
        };
        self.decode(HttpMethod::Get, &path, None, Some(Duration::from_secs(30)))
            .await
    }

    pub async fn recording_trajectory(
        &self,
        id: Uuid,
        limit: Option<u32>,
    ) -> ClientResult<Vec<TrajectoryEvent>> {
        let path = match limit {
            Some(n) => format!("/api/recordings/{id}/trajectory?limit={n}"),
            None => format!("/api/recordings/{id}/trajectory"),
        };
        self.decode(HttpMethod::Get, &path, None, Some(Duration::from_secs(30)))
            .await
    }
}
