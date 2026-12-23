//! Transport abstraction and typed Testlab API client used by MCP tool handlers.
//!
//! - `labctl` implements [`ApiTransport`] over HTTP using `reqwest`.
//! - `labd` implements [`ApiTransport`] in-process using `tower::ServiceExt::oneshot`.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use lab_core::{
    AttachMediaRequest, AttachWifiRequest, AttachedMedia, BatteryOptions, BatteryStateResponse,
    CatalogResponse, ClipboardRequest, ClipboardResponse, CloneMachineRequest, ConsoleRecording,
    CreateMachineRequest, CreateMachineResponse, CreateMachinesRequest, CreateMachinesResponse,
    EjectMediaRequest, FocusWindowRequest, Group, GuestActRequest, GuestActResponse, GuestActStep,
    GuestExecRequest, GuestExecResponse, GuestPullFileRequest, GuestPullFileResponse,
    GuestPushFileRequest, GuestTypeSecretRequest, GuestWaitForRequest, GuestWaitForResponse,
    HitlApproval, HitlRequest, HostCapacity, Image, InstallPackRequest, Job, JobLogLine,
    KeepRunningRequest, Machine, MachineMetricsHistory, MachinePackDetail, MachineWifiResponse,
    MakeImageRequest, MakeImageResponse, MouseRequest, MouseResponse, MoveMachineRequest,
    NetworkCondition, NetworkOptions, NodeInfo, NodeMetricsHistory, PackProfile,
    PatchBatteryRequest, PatchThermalRequest, ResizeMachineRequest, RunPackActionRequest,
    RunRunbookRequest, RunbookRunResult, RunbookScript, ScreenshotFormat, SendKeysRequest,
    SendKeysResponse, SetBatteryRequest, SetExpiryRequest, SetThermalRequest, Snapshot,
    SoftwarePack, SoftwarePackSummary, ThermalOptions, ThermalStateResponse, TrajectoryEvent,
    UiTreeRequest, UiTreeResponse, UnlockGuestResponse, UpdateMachineRequest, User,
    WaitGuestRequest, WaitGuestResponse, WifiOptions,
};
use serde::Serialize;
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

macro_rules! api_endpoints {
    ($(
        $kind:ident $name:ident ($($arg:ident : $aty:ty),* $(,)?) $(-> $ret:ty)? => $path:expr
        $(, query $qvar:ident = $qkey:literal)?
        $(, body $body:expr)?
        $(, timeout $secs:expr)?;
    )*) => {
        $(api_endpoints!(@one $kind $name ($($arg : $aty),*) $(-> $ret)? => $path $(, query $qvar = $qkey)? $(, body $body)? $(, timeout $secs)?);)*
    };
    (@opt_timeout) => { None };
    (@opt_timeout $secs:expr) => { Some(Duration::from_secs($secs)) };
    (@opt_body) => { None };
    (@opt_body $body:expr) => { Some($body) };
    (@one get $name:ident ($($arg:ident : $aty:ty),*) -> $ret:ty => $path:expr $(, timeout $secs:expr)?) => {
        pub async fn $name(&self, $($arg: $aty),*) -> ClientResult<$ret> {
            self.decode(HttpMethod::Get, &$path, None, api_endpoints!(@opt_timeout $($secs)?)).await
        }
    };
    (@one get_q $name:ident ($($arg:ident : $aty:ty),*) -> $ret:ty => $path:expr, query $qvar:ident = $qkey:literal $(, timeout $secs:expr)?) => {
        pub async fn $name(&self, $($arg: $aty),*) -> ClientResult<$ret> {
            let path = Self::with_opt_query(&$path, $qkey, $qvar);
            self.decode(HttpMethod::Get, &path, None, api_endpoints!(@opt_timeout $($secs)?)).await
        }
    };
    (@one post_empty $name:ident ($($arg:ident : $aty:ty),*) -> $ret:ty => $path:expr $(, timeout $secs:expr)?) => {
        pub async fn $name(&self, $($arg: $aty),*) -> ClientResult<$ret> {
            self.decode(HttpMethod::Post, &$path, None, api_endpoints!(@opt_timeout $($secs)?)).await
        }
    };
    (@one post $name:ident ($($arg:ident : $aty:ty),*) -> $ret:ty => $path:expr, body $body:expr $(, timeout $secs:expr)?) => {
        pub async fn $name(&self, $($arg: $aty),*) -> ClientResult<$ret> {
            self.send_json(HttpMethod::Post, &$path, $body, api_endpoints!(@opt_timeout $($secs)?)).await
        }
    };
    (@one put $name:ident ($($arg:ident : $aty:ty),*) -> $ret:ty => $path:expr, body $body:expr $(, timeout $secs:expr)?) => {
        pub async fn $name(&self, $($arg: $aty),*) -> ClientResult<$ret> {
            self.send_json(HttpMethod::Put, &$path, $body, api_endpoints!(@opt_timeout $($secs)?)).await
        }
    };
    (@one patch $name:ident ($($arg:ident : $aty:ty),*) -> $ret:ty => $path:expr, body $body:expr $(, timeout $secs:expr)?) => {
        pub async fn $name(&self, $($arg: $aty),*) -> ClientResult<$ret> {
            self.send_json(HttpMethod::Patch, &$path, $body, api_endpoints!(@opt_timeout $($secs)?)).await
        }
    };
    (@one delete $name:ident ($($arg:ident : $aty:ty),*) -> $ret:ty => $path:expr $(, body $body:expr)? $(, timeout $secs:expr)?) => {
        pub async fn $name(&self, $($arg: $aty),*) -> ClientResult<$ret> {
            let body: Option<Value> = api_endpoints!(@opt_body $($body)?);
            self.decode(HttpMethod::Delete, &$path, body, api_endpoints!(@opt_timeout $($secs)?)).await
        }
    };
    (@one bytes $name:ident ($($arg:ident : $aty:ty),*) => $path:expr, timeout $secs:expr) => {
        pub async fn $name(&self, $($arg: $aty),*) -> ClientResult<Vec<u8>> {
            self.transport.get_bytes(&$path, Some(Duration::from_secs($secs))).await
        }
    };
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

    fn encode_body<B: Serialize>(req: &B) -> ClientResult<Value> {
        serde_json::to_value(req)
            .map_err(|e| ClientError::local(format!("couldn't encode request: {e}"), None))
    }

    fn with_opt_query<V: std::fmt::Display>(base: &str, key: &str, val: Option<V>) -> String {
        match val {
            Some(v) => format!("{base}?{key}={v}"),
            None => base.to_owned(),
        }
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

    async fn send_json<B: Serialize, R: DeserializeOwned>(
        &self,
        method: HttpMethod,
        path: &str,
        req: &B,
        timeout: Option<Duration>,
    ) -> ClientResult<R> {
        let body = Self::encode_body(req)?;
        self.decode(method, path, Some(body), timeout).await
    }

    api_endpoints! {
        get me() -> User => "/api/me";
        get capacity() -> HostCapacity => "/api/host/capacity";
        get nodes() -> Vec<NodeInfo> => "/api/nodes";
        get groups() -> Vec<Group> => "/api/groups";
        get_q node_metrics(node_id: &str, limit: Option<u32>) -> NodeMetricsHistory => format!("/api/nodes/{}/metrics", encode_segment(node_id)), query limit = "limit";
        get catalog() -> CatalogResponse => "/api/catalog";
        get images() -> Vec<Image> => "/api/images";
        get packs() -> Vec<SoftwarePackSummary> => "/api/packs";
        get pack(id: Uuid) -> SoftwarePack => format!("/api/packs/{id}");
        get_q pack_profiles(pack_id: Option<Uuid>) -> Vec<PackProfile> => "/api/pack-profiles", query pack_id = "pack_id";
        get runbooks() -> Vec<RunbookScript> => "/api/runbooks";
        get machine(id: Uuid) -> Machine => format!("/api/machines/{id}");
        get snapshots(id: Uuid) -> Vec<Snapshot> => format!("/api/machines/{id}/snapshots");
        get recordings(id: Uuid) -> Vec<ConsoleRecording> => format!("/api/machines/{id}/recordings");
        get_q machine_metrics(id: Uuid, limit: Option<u32>) -> MachineMetricsHistory => format!("/api/machines/{id}/metrics"), query limit = "limit";
        post move_machine(id: Uuid, req: &MoveMachineRequest) -> Job => format!("/api/machines/{id}/move"), body req;
        get_q jobs(machine_id: Option<Uuid>) -> Vec<Job> => "/api/jobs", query machine_id = "machine_id";
        get job(id: Uuid) -> Job => format!("/api/jobs/{id}");
        get_q job_log(id: Uuid, tail: Option<u32>) -> Vec<JobLogLine> => format!("/api/jobs/{id}/log"), query tail = "limit";
        post_empty cancel_job(id: Uuid) -> Job => format!("/api/jobs/{id}/cancel");
        post create_machine(req: &CreateMachineRequest) -> CreateMachineResponse => "/api/machines", body req;
        post create_machines(req: &CreateMachinesRequest) -> CreateMachinesResponse => "/api/machines/batch", body req;
        put set_expiry(id: Uuid, req: &SetExpiryRequest) -> Machine => format!("/api/machines/{id}/expiry"), body req;
        put set_keep_running(id: Uuid, req: &KeepRunningRequest) -> Machine => format!("/api/machines/{id}/keep-running"), body req;
        patch update_machine(id: Uuid, req: &UpdateMachineRequest) -> Machine => format!("/api/machines/{id}"), body req;
        post_empty start(id: Uuid) -> Job => format!("/api/machines/{id}/start");
        post stop(id: Uuid, force: bool) -> Job => format!("/api/machines/{id}/stop"), body &json!({ "force": force });
        post_empty hibernate(id: Uuid) -> Job => format!("/api/machines/{id}/hibernate");
        post_empty reboot(id: Uuid) -> Job => format!("/api/machines/{id}/reboot");
        post resize_machine(id: Uuid, req: &ResizeMachineRequest) -> Job => format!("/api/machines/{id}/resize"), body req;
        post clone_machine(id: Uuid, req: &CloneMachineRequest) -> CreateMachineResponse => format!("/api/machines/{id}/clone"), body req;
        get list_media(id: Uuid) -> Vec<AttachedMedia> => format!("/api/machines/{id}/media");
        post attach_media(id: Uuid, req: &AttachMediaRequest) -> Job => format!("/api/machines/{id}/media"), body req;
        post eject_media(id: Uuid, req: &EjectMediaRequest) -> Machine => format!("/api/machines/{id}/media/eject"), body req;
        delete delete_machine(id: Uuid, confirm_name: &str) -> Job => format!("/api/machines/{id}"), body json!({ "confirm_name": confirm_name });
        post snapshot(id: Uuid, name: &str, description: &str) -> Job => format!("/api/machines/{id}/snapshots"), body &json!({ "name": name, "description": description });
        post_empty revert(id: Uuid, name: &str) -> Job => format!("/api/machines/{id}/snapshots/{}/revert", encode_segment(name));
        delete delete_snapshot(id: Uuid, name: &str) -> Job => format!("/api/machines/{id}/snapshots/{}", encode_segment(name));
        post make_image(id: Uuid, req: &MakeImageRequest) -> MakeImageResponse => format!("/api/machines/{id}/make-image"), body req;
        get network_options() -> NetworkOptions => "/api/network-conditions";
        put set_network(id: Uuid, cond: &NetworkCondition) -> Machine => format!("/api/machines/{id}/network"), body cond;
        get thermal_presets() -> ThermalOptions => "/api/thermal-presets";
        get get_thermal(id: Uuid) -> ThermalStateResponse => format!("/api/machines/{id}/thermal");
        put set_thermal(id: Uuid, req: &SetThermalRequest) -> ThermalStateResponse => format!("/api/machines/{id}/thermal"), body req;
        patch patch_thermal(id: Uuid, req: &PatchThermalRequest) -> ThermalStateResponse => format!("/api/machines/{id}/thermal"), body req;
        get battery_presets() -> BatteryOptions => "/api/battery-presets";
        get get_battery(id: Uuid) -> BatteryStateResponse => format!("/api/machines/{id}/battery");
        put set_battery(id: Uuid, req: &SetBatteryRequest) -> BatteryStateResponse => format!("/api/machines/{id}/battery"), body req;
        patch patch_battery(id: Uuid, req: &PatchBatteryRequest) -> BatteryStateResponse => format!("/api/machines/{id}/battery"), body req;
        get wifi_adapters() -> WifiOptions => "/api/wifi-adapters";
        get get_wifi(id: Uuid) -> MachineWifiResponse => format!("/api/machines/{id}/wifi");
        put attach_wifi(id: Uuid, req: &AttachWifiRequest) -> MachineWifiResponse => format!("/api/machines/{id}/wifi"), body req;
        delete detach_wifi(id: Uuid) -> MachineWifiResponse => format!("/api/machines/{id}/wifi");
        get machine_packs(id: Uuid) -> Vec<MachinePackDetail> => format!("/api/machines/{id}/packs");
        post install_pack(machine_id: Uuid, pack_id: Uuid, req: &InstallPackRequest) -> Job => format!("/api/machines/{machine_id}/packs/{pack_id}/install"), body req;
        post_empty uninstall_pack(machine_id: Uuid, pack_id: Uuid) -> Job => format!("/api/machines/{machine_id}/packs/{pack_id}/uninstall");
        post_empty check_pack_health(machine_id: Uuid, pack_id: Uuid) -> Job => format!("/api/machines/{machine_id}/packs/{pack_id}/check");
        post_empty collect_pack_logs(machine_id: Uuid, pack_id: Uuid) -> Job => format!("/api/machines/{machine_id}/packs/{pack_id}/logs");
        bytes pack_logs_zip(machine_id: Uuid, pack_id: Uuid, job_id: Uuid) => format!("/api/machines/{machine_id}/packs/{pack_id}/logs/{job_id}"), timeout 120;
        post run_pack_action(machine_id: Uuid, pack_id: Uuid, action_slug: &str, req: &RunPackActionRequest) -> Job => format!("/api/machines/{machine_id}/packs/{pack_id}/actions/{}", encode_segment(action_slug)), body req;
        post run_runbook(machine_id: Uuid, slug: &str, req: &RunRunbookRequest) -> Job => format!("/api/machines/{machine_id}/runbooks/{}/run", encode_segment(slug)), body req;
        get runbook_result(machine_id: Uuid, job_id: Uuid) -> RunbookRunResult => format!("/api/machines/{machine_id}/runbooks/runs/{job_id}");
        bytes runbook_bundle_zip(machine_id: Uuid, job_id: Uuid) => format!("/api/machines/{machine_id}/runbooks/bundles/{job_id}"), timeout 120;
        post guest_pull_file(id: Uuid, req: &GuestPullFileRequest) -> GuestPullFileResponse => format!("/api/machines/{id}/files/pull"), body req, timeout 120;
        post_empty guest_unlock(id: Uuid) -> UnlockGuestResponse => format!("/api/machines/{id}/unlock"), timeout 60;
        post guest_send_keys(id: Uuid, req: &SendKeysRequest) -> SendKeysResponse => format!("/api/machines/{id}/keys"), body req, timeout 60;
        post guest_mouse(id: Uuid, req: &MouseRequest) -> MouseResponse => format!("/api/machines/{id}/mouse"), body req, timeout 60;
        post guest_ui_tree(id: Uuid, req: &UiTreeRequest) -> UiTreeResponse => format!("/api/machines/{id}/ui-tree"), body req, timeout 60;
        post guest_clipboard(id: Uuid, req: &ClipboardRequest) -> ClipboardResponse => format!("/api/machines/{id}/clipboard"), body req, timeout 45;
        post_empty guest_release_inputs(id: Uuid) -> Value => format!("/api/machines/{id}/release-inputs"), timeout 30;
        post guest_focus_window(id: Uuid, req: &FocusWindowRequest) -> Value => format!("/api/machines/{id}/focus-window"), body req, timeout 45;
        post guest_type_secret(id: Uuid, req: &GuestTypeSecretRequest) -> Value => format!("/api/machines/{id}/type-secret"), body req, timeout 60;
        post guest_request_human(id: Uuid, req: &HitlRequest) -> HitlApproval => format!("/api/machines/{id}/hitl/request"), body req, timeout 30;
        get guest_check_human(id: Uuid, approval_id: Uuid) -> HitlApproval => format!("/api/machines/{id}/hitl/{approval_id}"), timeout 30;
        post guest_recording_start(id: Uuid) -> Value => format!("/api/machines/{id}/recordings/headless/start"), body &json!({}), timeout 30;
        post guest_recording_stop(id: Uuid) -> Value => format!("/api/machines/{id}/recordings/headless/stop"), body &json!({}), timeout 30;
        get_q machine_trajectory(id: Uuid, limit: Option<u32>) -> Vec<TrajectoryEvent> => format!("/api/machines/{id}/trajectory"), query limit = "limit", timeout 30;
        get_q recording_trajectory(id: Uuid, limit: Option<u32>) -> Vec<TrajectoryEvent> => format!("/api/recordings/{id}/trajectory"), query limit = "limit", timeout 30;
    }

    pub async fn machines(&self, all: bool) -> ClientResult<Vec<Machine>> {
        self.machines_filtered(all, None).await
    }

    pub async fn machines_filtered(
        &self,
        all: bool,
        node_id: Option<&str>,
    ) -> ClientResult<Vec<Machine>> {
        self.machines_query(all, node_id, None, None).await
    }

    pub async fn machines_query(
        &self,
        all: bool,
        node_id: Option<&str>,
        group_id: Option<Uuid>,
        tag: Option<&str>,
    ) -> ClientResult<Vec<Machine>> {
        let mut params = Vec::new();
        if all {
            params.push("all=true".to_owned());
        }
        if let Some(node) = node_id.filter(|s| !s.is_empty()) {
            params.push(format!("node_id={}", encode_segment(node)));
        }
        if let Some(gid) = group_id {
            params.push(format!("group_id={gid}"));
        }
        if let Some(t) = tag.map(str::trim).filter(|s| !s.is_empty()) {
            params.push(format!("tag={}", encode_segment(t)));
        }
        let path = if params.is_empty() {
            "/api/machines".to_owned()
        } else {
            format!("/api/machines?{}", params.join("&"))
        };
        self.decode(HttpMethod::Get, &path, None, None).await
    }

    /// Resolve a machine by full UUID, exact name, or unique UUID prefix.
    pub async fn resolve(&self, query: &str) -> ClientResult<Machine> {
        if let Ok(id) = query.parse::<Uuid>() {
            return self.machine(id).await;
        }
        let list = self.machines(true).await?;
        resolve_machine(&list, query).cloned()
    }

    pub async fn delete_image(&self, id: Uuid) -> ClientResult<()> {
        self.transport
            .request_json(HttpMethod::Delete, &format!("/api/images/{id}"), None, None)
            .await?;
        Ok(())
    }

    pub async fn guest_exec(
        &self,
        id: Uuid,
        req: &GuestExecRequest,
    ) -> ClientResult<GuestExecResponse> {
        let timeout =
            Duration::from_secs(u64::from(req.timeout_secs.unwrap_or(60)).clamp(1, 600) + 30);
        self.send_json(
            HttpMethod::Post,
            &format!("/api/machines/{id}/exec"),
            req,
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
            .get_bytes_with_headers(&path, Some(Duration::from_secs(60)))
            .await
    }

    pub async fn guest_push_file(&self, id: Uuid, req: &GuestPushFileRequest) -> ClientResult<()> {
        let body = Self::encode_body(req)?;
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

    pub async fn wait_guest(
        &self,
        id: Uuid,
        req: &WaitGuestRequest,
    ) -> ClientResult<WaitGuestResponse> {
        let http_timeout =
            Duration::from_secs(u64::from(req.timeout_secs.unwrap_or(120)).clamp(1, 600) + 30);
        self.send_json(
            HttpMethod::Post,
            &format!("/api/machines/{id}/wait-guest"),
            req,
            Some(http_timeout),
        )
        .await
    }

    pub async fn guest_act(
        &self,
        id: Uuid,
        req: &GuestActRequest,
    ) -> ClientResult<GuestActResponse> {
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
        self.send_json(
            HttpMethod::Post,
            &format!("/api/machines/{id}/act"),
            req,
            Some(http_timeout),
        )
        .await
    }

    pub async fn guest_wait_for(
        &self,
        id: Uuid,
        req: &GuestWaitForRequest,
    ) -> ClientResult<GuestWaitForResponse> {
        let wait_secs = u64::from(req.timeout_ms.unwrap_or(15_000)).div_ceil(1000);
        let http_timeout = Duration::from_secs(wait_secs.clamp(1, 300) + 30);
        self.send_json(
            HttpMethod::Post,
            &format!("/api/machines/{id}/wait-for"),
            req,
            Some(http_timeout),
        )
        .await
    }
}
