use time::OffsetDateTime;
use uuid::Uuid;

api_type! {
    /// Operating-system family — drives icons, templates and agent install method.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum OsFamily { Windows, Linux, ChromeOs, MacOs }

    /// Which backend runs a machine.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum ProviderKind { Libvirt, Container, Tart }

    /// Lifecycle state shown on every machine card.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum MachineState { Creating, Stopped, Starting, Running, Paused, Stopping, Deleting, Error, Unknown }

    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum Role { Admin, Member }

    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum ConsoleProtocol { Vnc, Spice, Rdp, Ssh, Webrtc }

    /// Size presets offered in the "New machine" wizard.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum SizePreset { Small, Medium, Large, Custom }

    pub struct Resources {
        pub vcpus: u32,
        pub memory_mib: u64,
        pub disk_gib: u64,
    }

    pub struct User {
        pub id: Uuid,
        /// Tailscale login name, e.g. alice@example.com
        pub login: String,
        pub display_name: String,
        pub role: Role,
        pub quota: Quota,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
    }

    pub struct Quota {
        pub max_vcpus: u32,
        pub max_memory_mib: u64,
        pub max_disk_gib: u64,
        pub max_running: u32,
    }

    pub struct Machine {
        pub id: Uuid,
        pub name: String,
        pub owner_id: Uuid,
        /// Owner's Tailscale login, for display.
        pub owner_login: String,
        pub os: OsFamily,
        /// Catalog id, e.g. "win11-24h2", "ubuntu-24.04-desktop"
        pub os_variant: String,
        pub provider: ProviderKind,
        /// The backend's own handle (libvirt domain name, container id, tart VM name).
        pub backend_ref: String,
        pub state: MachineState,
        pub resources: Resources,
        pub agent_profile_id: Option<Uuid>,
        pub agent_installed: bool,
        pub ip_address: Option<String>,
        pub notes: String,
        /// Visible (read-only) to every teammate, not just the owner and admins.
        pub shared: bool,
        /// Asked for GPU acceleration.
        pub gpu: bool,
        /// Adopted from a pre-existing backend machine Testlab didn't create
        /// (labd won't delete these).
        pub imported: bool,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string | null")]
        #[serde(with = "time::serde::rfc3339::option")]
        pub expires_at: Option<OffsetDateTime>,
    }

    pub struct Snapshot {
        pub name: String,
        pub description: String,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        pub is_current: bool,
    }

    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum JobKind {
        CreateMachine, DeleteMachine, StartMachine, StopMachine, RebootMachine,
        DownloadImage, BuildGolden, InstallAgent, UninstallAgent, CollectLogs,
        Snapshot, Revert, DeleteSnapshot,
    }

    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum JobState { Queued, Running, Succeeded, Failed, Cancelled }

    /// A long-running operation. Streamed to the UI over SSE.
    pub struct Job {
        pub id: Uuid,
        pub kind: JobKind,
        pub state: JobState,
        pub machine_id: Option<Uuid>,
        pub user_id: Uuid,
        /// Human-readable current step, e.g. "Downloading Windows 11 (3.1 of 6.2 GB)"
        pub message: String,
        /// 0.0..=1.0 when known
        pub progress: Option<f32>,
        pub eta_seconds: Option<u64>,
        pub error: Option<ApiError>,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub updated_at: OffsetDateTime,
    }

    /// Body of every non-2xx API response.
    pub struct ApiError {
        pub code: String,
        pub message: String,
        /// What the user should do about it.
        pub hint: Option<String>,
    }

    /// Host capacity for the capacity meter and admission control.
    pub struct HostCapacity {
        pub memory_total_mib: u64,
        pub memory_available_mib: u64,
        /// Memory held back for non-lab services (media stack, LLMs).
        pub memory_reserved_mib: u64,
        pub disk_total_gib: u64,
        pub disk_free_gib: u64,
        pub cpu_threads: u32,
        pub gpu: Option<GpuInfo>,
    }

    pub struct GpuInfo {
        pub name: String,
        pub memory_total_mib: u64,
        pub memory_used_mib: u64,
        pub utilization_pct: u32,
        pub encoder_sessions: u32,
    }
}

impl Resources {
    pub fn preset(p: &SizePreset, os: &OsFamily) -> Option<Resources> {
        let win = matches!(os, OsFamily::Windows);
        Some(match p {
            SizePreset::Small => Resources {
                vcpus: 2,
                memory_mib: if win { 4096 } else { 2048 },
                disk_gib: if win { 64 } else { 24 },
            },
            SizePreset::Medium => Resources {
                vcpus: 4,
                memory_mib: if win { 8192 } else { 4096 },
                disk_gib: if win { 80 } else { 40 },
            },
            SizePreset::Large => Resources {
                vcpus: 8,
                memory_mib: 16384,
                disk_gib: if win { 128 } else { 80 },
            },
            SizePreset::Custom => return None,
        })
    }
}

impl From<&crate::LabError> for ApiError {
    fn from(e: &crate::LabError) -> Self {
        ApiError {
            code: e.code().to_owned(),
            message: e.to_string(),
            hint: e.hint().map(str::to_owned),
        }
    }
}
