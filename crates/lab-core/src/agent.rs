//! ControlUp agent profiles and per-machine agent state (WP-11, ADR-0002 #5, #6, #12, #13).
//!
//! A profile holds the tenant, the registration code (stored encrypted, never returned
//! except by the admin-only, audited `POST /api/agent-profiles/{id}/reveal-code`) and, per
//! OS, how the agent goes on: `automatic` (an uploaded installer + a silent-install
//! command), `guided` (admin-written Markdown steps the user ticks off) or `off`.

use time::OffsetDateTime;
use uuid::Uuid;

use crate::OsFamily;

api_type! {
    /// How a profile puts the agent on one OS (ADR-0002 #13).
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum AgentMethod {
        /// Testlab copies the installer in and runs the silent-install command.
        Automatic,
        /// The user follows admin-written steps and ticks them off.
        Guided,
        /// Not offered for this OS ("installer needed").
        #[default]
        Off,
    }

    /// Where the agent stands on one machine.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum AgentState {
        #[default]
        NotInstalled,
        Installing,
        Installed,
        Failed,
    }

    /// An installer an admin uploaded to a profile (stored under `<data_dir>/agent/`).
    pub struct InstallerFile {
        pub file_name: String,
        pub size_bytes: u64,
        pub sha256: String,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub uploaded_at: OffsetDateTime,
        pub uploaded_by: String,
    }

    /// One OS's install method in a profile. Members get `method` and `steps` only.
    pub struct AgentOsMethod {
        pub method: AgentMethod,
        /// automatic: the uploaded installer; None until an admin uploads one.
        pub installer: Option<InstallerFile>,
        /// automatic: the silent-install command. Placeholders: `{installer}` (the
        /// installer's path inside the machine), `{tenant}`, `{code}`, and `{log}` (where
        /// the installer should write its log, collected by "Collect logs").
        pub command: String,
        /// guided: the steps, in order (Markdown each).
        pub steps: Vec<String>,
    }

    /// A profile's method for every OS.
    pub struct AgentOsMethods {
        pub windows: AgentOsMethod,
        pub linux: AgentOsMethod,
        pub chrome_os: AgentOsMethod,
        pub mac_os: AgentOsMethod,
    }

    /// `GET /api/agent-profiles`. Admins see everything but the code; members see the
    /// name and which method each OS uses.
    pub struct AgentProfile {
        pub id: Uuid,
        pub name: String,
        /// Admins only (None for members).
        pub tenant: Option<String>,
        /// A registration code is stored. It is never returned here: admins use
        /// `POST /api/agent-profiles/{id}/reveal-code` (audited).
        pub code_set: bool,
        pub methods: AgentOsMethods,
        /// Machines that use this profile.
        pub machines: u32,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub updated_at: OffsetDateTime,
        /// Login of the admin who last changed it.
        pub updated_by: Option<String>,
    }

    /// One OS's method in a create/update request. Omitted fields keep their value
    /// (on create: the default for that OS).
    #[derive(Default)]
    pub struct AgentOsMethodInput {
        pub method: AgentMethod,
        #[serde(default)]
        #[ts(optional)]
        pub command: Option<String>,
        #[serde(default)]
        #[ts(optional)]
        pub steps: Option<Vec<String>>,
    }

    /// `POST /api/agent-profiles` (admins). Omitted OSes get the defaults: Windows
    /// automatic (msiexec), Linux off, ChromeOS guided (no steps yet), macOS off.
    pub struct CreateAgentProfileRequest {
        pub name: String,
        pub tenant: String,
        /// The registration code (stored encrypted).
        pub code: String,
        #[serde(default)]
        #[ts(optional)]
        pub windows: Option<AgentOsMethodInput>,
        #[serde(default)]
        #[ts(optional)]
        pub linux: Option<AgentOsMethodInput>,
        #[serde(default)]
        #[ts(optional)]
        pub chrome_os: Option<AgentOsMethodInput>,
        #[serde(default)]
        #[ts(optional)]
        pub mac_os: Option<AgentOsMethodInput>,
    }

    /// `PATCH /api/agent-profiles/{id}` (admins); omitted fields are unchanged.
    #[derive(Default)]
    pub struct UpdateAgentProfileRequest {
        #[serde(default)]
        #[ts(optional)]
        pub name: Option<String>,
        #[serde(default)]
        #[ts(optional)]
        pub tenant: Option<String>,
        /// A new registration code (replaces the stored one).
        #[serde(default)]
        #[ts(optional)]
        pub code: Option<String>,
        #[serde(default)]
        #[ts(optional)]
        pub windows: Option<AgentOsMethodInput>,
        #[serde(default)]
        #[ts(optional)]
        pub linux: Option<AgentOsMethodInput>,
        #[serde(default)]
        #[ts(optional)]
        pub chrome_os: Option<AgentOsMethodInput>,
        #[serde(default)]
        #[ts(optional)]
        pub mac_os: Option<AgentOsMethodInput>,
    }

    /// Query of `PUT /api/agent-profiles/{id}/installers/{os}` (admins; the body is the
    /// raw file, `application/octet-stream`).
    #[derive(Default, utoipa::IntoParams)]
    #[into_params(parameter_in = Query)]
    pub struct UploadInstallerQuery {
        /// File name to keep, e.g. `agentmanagersetup.msi`.
        pub file_name: String,
    }

    /// Response of `POST /api/agent-profiles/{id}/reveal-code` (admins; audited).
    pub struct RevealCodeResponse {
        pub code: String,
    }

    /// `POST /api/machines/{id}/agent/install`.
    pub struct InstallAgentRequest {
        pub profile_id: Uuid,
    }

    /// `POST /api/machines/{id}/agent/guided-step`: tick or untick one guided step.
    pub struct GuidedStepRequest {
        /// The profile whose steps these are (becomes the machine's profile).
        pub profile_id: Uuid,
        /// 0-based step index.
        pub index: u32,
        pub done: bool,
    }

    /// `POST /api/machines/{id}/agent/guided-complete`: tick every step (marks it installed).
    pub struct GuidedCompleteRequest {
        pub profile_id: Uuid,
    }

    /// One guided step on a machine's checklist.
    pub struct GuidedStep {
        /// Markdown.
        pub text: String,
        pub done: bool,
        pub done_by: Option<String>,
        #[ts(type = "string | null")]
        #[schema(value_type = Option<String>)]
        #[serde(with = "time::serde::rfc3339::option")]
        pub done_at: Option<OffsetDateTime>,
    }

    /// The newest "Collect logs" zip of a machine.
    pub struct AgentLogsInfo {
        pub job_id: Uuid,
        pub size_bytes: u64,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        /// `GET` this to download the zip.
        pub download_url: String,
    }

    /// `GET /api/machines/{id}/agent`: the agent on one machine.
    pub struct MachineAgent {
        pub machine_id: Uuid,
        pub os: OsFamily,
        pub state: AgentState,
        /// Installed version, when the installer/OS reports one.
        pub version: Option<String>,
        pub profile_id: Option<Uuid>,
        pub profile_name: Option<String>,
        /// The method the machine's profile uses for its OS (`off` without a profile).
        pub method: AgentMethod,
        /// guided: the checklist (empty otherwise, or when the admin wrote no steps).
        pub steps: Vec<GuidedStep>,
        /// What the last install/uninstall/check found, in plain words.
        pub message: Option<String>,
        /// The agent's Windows service / Linux unit and its state, e.g.
        /// "ControlUp Agent Manager (cuAgentManager): Running".
        pub service: Option<String>,
        #[ts(type = "string | null")]
        #[schema(value_type = Option<String>)]
        #[serde(with = "time::serde::rfc3339::option")]
        pub checked_at: Option<OffsetDateTime>,
        pub logs: Option<AgentLogsInfo>,
    }
}
