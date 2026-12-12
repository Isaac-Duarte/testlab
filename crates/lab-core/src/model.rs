//! Core Testlab domain entities shared across `labd`, `labctl`, providers, and the web UI.
//!
//! Every struct and enum exported here derives `serde`, `utoipa::ToSchema`, and `ts_rs::TS`
//! via `api_type!`, keeping OpenAPI and generated TypeScript contracts aligned with Rust.

use time::OffsetDateTime;
use uuid::Uuid;

api_type! {
    /// Operating-system family — drives icons, templates, and software pack support.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum OsFamily { Windows, Linux, MacOs }

    /// Which backend runs a machine.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum ProviderKind { Libvirt, Container, Tart }

    /// Lifecycle state shown on every machine card. `Hibernated`: memory state was saved
    /// to disk (no RAM or vCPUs held, still counts toward disk quota); starting resumes
    /// where it left off, force-stopping discards the saved state. `Archived`: it only
    /// exists as a self-contained copy in the archive (no VM, no RAM, not counted in the
    /// disk quota); restore it to use it again.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum MachineState { Creating, Stopped, Starting, Running, Paused, Hibernated, Stopping, Deleting, Error, Unknown, Archived }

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

    /// Live resource usage of a running machine (in-memory, sampled from the hypervisor).
    pub struct MachineStats {
        /// Guest CPU utilization (`0.0..=100.0`), normalized to allocated vCPUs so 1 busy
        /// core on a 2-vCPU VM reports `50.0`.
        pub cpu_pct: f32,
        /// Live guest RAM used in MiB when reported by balloon/guest stats (`None` if
        /// unavailable).
        pub memory_used_mib: Option<u64>,
        /// Guest allocated RAM in MiB.
        pub memory_total_mib: u64,
    }

    /// One live browser console session connected to a machine (in-memory).
    pub struct ActiveConsoleSession {
        pub session_id: Uuid,
        pub user_login: String,
        pub read_only: bool,
        pub protocol: ConsoleProtocol,
        /// Recording id when this session is being captured to a `.guac` file.
        #[serde(default)]
        pub recording_id: Option<Uuid>,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub started_at: OffsetDateTime,
    }

    /// A recorded browser console session (`.guac` Guacamole instruction stream stored on disk).
    pub struct ConsoleRecording {
        pub id: Uuid,
        pub machine_id: Uuid,
        pub machine_name: String,
        /// Login of the user who started the recorded console session.
        pub started_by: String,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub started_at: OffsetDateTime,
        /// When the recorded session ended (`None` while still recording).
        #[ts(type = "string | null")]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub ended_at: Option<OffsetDateTime>,
        /// Duration in seconds (`None` while still recording).
        #[serde(default)]
        pub duration_secs: Option<u64>,
        /// Size of the `.guac` file on disk in bytes.
        pub size_bytes: u64,
        pub protocol: ConsoleProtocol,
        /// `true` if capture stopped early upon reaching the configured maximum recording size.
        #[serde(default)]
        pub capped: bool,
    }

    pub struct User {
        pub id: Uuid,
        /// User email / login name, e.g. alice@example.com
        pub login: String,
        pub display_name: String,
        pub role: Role,
        pub quota: Quota,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        /// `true` when an admin has disabled this account (blocks sign-in and revokes sessions/tokens).
        #[serde(default)]
        pub disabled: bool,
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
        /// Owner's login email, for display.
        pub owner_login: String,
        pub os: OsFamily,
        /// Catalog id, e.g. "win11-24h2", "ubuntu-24.04-desktop"
        pub os_variant: String,
        pub provider: ProviderKind,
        /// Compute node id hosting this machine (e.g. `"kvm-main"`, `"mbp-m4"`).
        #[serde(default)]
        pub node_id: String,
        /// Human-friendly display name of the compute node hosting this machine.
        #[serde(default)]
        pub node_name: String,
        /// The backend's own handle (libvirt domain name, container id, tart VM name).
        pub backend_ref: String,
        pub state: MachineState,
        pub resources: Resources,
        /// Managed software packs recorded on this machine (ADR-0008).
        #[serde(default)]
        pub packs: Vec<crate::MachinePackSummary>,
        pub ip_address: Option<String>,
        pub notes: String,
        /// Shared with the whole team: every member can open and use it (start, stop,
        /// restart, console, take snapshots). Deleting it, reverting to a snapshot, and
        /// changing sharing stay restricted to the owner and admins. Every member can
        /// *see* every machine either way.
        pub shared: bool,
        /// Adopted from a pre-existing backend machine Testlab didn't create
        /// (labd won't delete these).
        pub imported: bool,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        /// When labd deletes it automatically, unless the owner or an admin extends or
        /// clears the date (`PUT /api/machines/{id}/expiry`). Only machines labd created
        /// ever delete themselves, and only while automatic deletion is enabled
        /// (`GET /api/host/lifecycle`).
        #[ts(type = "string | null")]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub expires_at: Option<OffsetDateTime>,
        /// Never stopped for being idle, e.g. for long-running tests. Owner or admin
        /// (`PUT /api/machines/{id}/keep-running`).
        #[serde(default)]
        pub keep_running: bool,
        /// Last time someone did something with it through Testlab (an API action, a
        /// console session ending, a job finishing). None until then.
        #[ts(type = "string | null")]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub last_activity_at: Option<OffsetDateTime>,
        /// When labd stops or hibernates it for being idle if nothing happens before then. None
        /// when idle action cannot trigger: idle stop is off, Keep running is on, it isn't
        /// running, labd didn't create it, or a console is open or a job is running on it.
        #[ts(type = "string | null")]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub idle_stop_at: Option<OffsetDateTime>,
        /// Set while stopped or hibernated because labd automatically stopped/hibernated it
        /// after this many idle hours; `None` otherwise (manual action or running again).
        #[serde(default)]
        pub idle_stopped_hours: Option<u32>,
        /// When `state` last changed (e.g. "running since").
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub state_changed_at: OffsetDateTime,
        /// Host disk space its own disks actually take (GiB; a linked clone only counts
        /// what it changed). Best effort: None when the backend can't tell.
        #[serde(default)]
        pub disk_used_gib: Option<f64>,
        /// Set while it's archived (`state == archived`): where the copy is and how big.
        #[serde(default)]
        pub archive: Option<crate::MachineArchive>,
        /// Active network condition: normal, offline, isolated, or slow. Persisted across
        /// stops and reapplied whenever the machine starts, restarts, or reverts to a
        /// snapshot.
        #[serde(default)]
        pub network_condition: crate::NetworkCondition,
        /// Why the condition couldn't be applied the last time labd tried (None = it is in
        /// effect, or the machine isn't running).
        #[serde(default)]
        pub network_error: Option<String>,
        /// Live guest CPU and RAM usage while running (in-memory; omitted when not running
        /// or not yet sampled).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub stats: Option<MachineStats>,
        /// Active browser console sessions connected to this machine (in-memory; omitted when
        /// no console is open).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<ActiveConsoleSession>>", optional)]
        pub active_consoles: Vec<ActiveConsoleSession>,
        /// Source machine ID if this machine was forked/cloned from another machine.
        #[serde(default)]
        pub forked_from_machine_id: Option<Uuid>,
        /// Source machine display name at the time of forking (kept even if the source is deleted).
        #[serde(default)]
        pub forked_from_machine_name: Option<String>,
        /// Source snapshot name if this machine was forked from a specific snapshot.
        #[serde(default)]
        pub forked_from_snapshot: Option<String>,
    }

    pub struct Snapshot {
        pub name: String,
        pub description: String,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        pub is_current: bool,
        /// Login of whoever took it through Testlab; None if it was taken outside Testlab.
        #[serde(default)]
        pub created_by: Option<String>,
        /// Host disk space it takes, best effort; None when the backend can't tell.
        #[serde(default)]
        pub size_bytes: Option<u64>,
        /// Software pack states recorded when this snapshot was taken.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<crate::SnapshotPackState>>", optional)]
        pub packs_snapshot: Vec<crate::SnapshotPackState>,
        /// Pack IDs present in this snapshot (used for `clean` and revert-reinstall diffing).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<Uuid>>", optional)]
        pub clean_packs: Vec<Uuid>,
    }

    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum JobKind {
        CreateMachine, DeleteMachine, StartMachine, StopMachine, Hibernate, RebootMachine,
        DownloadImage, BuildGolden,
        InstallPack, UninstallPack, CheckPackHealth, CollectPackLogs, RunPackAction, RunRunbook,
        Snapshot, Revert, DeleteSnapshot,
        ArchiveMachine, RestoreMachine, BackupImage, RestoreImage,
        /// Generalize a machine into a reusable custom base image.
        MakeImage,
        /// Change a machine's CPU, memory, and/or disk allocation.
        ResizeMachine,
        /// Fork/clone an existing machine or snapshot into a new independent machine.
        Clone,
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
        /// Snapshot of the target machine's name (preserved after machine deletion for job lookups).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub machine_name: Option<String>,
        /// Whether the target machine was imported (preserved after machine deletion for prefix/scope checks).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub machine_imported: Option<bool>,
        pub user_id: Uuid,
        /// Human-readable current step, e.g. "Downloading Windows 11 (3.1 of 6.2 GB)"
        pub message: String,
        /// 0.0..=1.0 when known
        pub progress: Option<f32>,
        pub eta_seconds: Option<u64>,
        /// 0-based index of the current step, for jobs that report steps (see `steps`).
        #[serde(default)]
        pub step_index: Option<u32>,
        /// How many steps the job has; None for jobs without steps.
        #[serde(default)]
        pub step_count: Option<u32>,
        /// Label of the current step, e.g. "Copying the image".
        #[serde(default)]
        pub step_label: Option<String>,
        /// Every step's label, in order (empty for jobs without steps).
        #[serde(default)]
        pub steps: Vec<String>,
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
        /// The request field the error is about (validation errors), as named in the
        /// request body, e.g. `"tenant"` or `"windows.command"`. The UI marks that field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub field: Option<String>,
    }

    /// Host / cluster capacity for the capacity meter and admission control.
    pub struct HostCapacity {
        /// The controller host's name, e.g. "labhost".
        pub hostname: String,
        pub memory_total_mib: u64,
        pub memory_available_mib: u64,
        /// Memory held back for non-lab services (media stack, LLMs). Starts as labd's
        /// `memory_reserve_mib` config; admins change it with `PATCH /api/host`.
        pub memory_reserved_mib: u64,
        pub disk_total_gib: u64,
        pub disk_free_gib: u64,
        pub cpu_threads: u32,
        /// Where Testlab keeps things (data, library, archive): space, and whether each
        /// location is usable right now (e.g. its USB drive is plugged in and mounted).
        #[serde(default)]
        pub storage: Vec<crate::StorageLocation>,
        /// Compute nodes connected to or enrolled on this `labd` controller.
        #[serde(default)]
        pub nodes: Vec<crate::NodeInfo>,
    }

    /// One line of a job's log (`GET /api/jobs/{id}/log`).
    pub struct JobLogLine {
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub at: OffsetDateTime,
        pub message: String,
    }
}

/// Alias for multi-node cluster capacity responses (`GET /api/host/capacity`).
pub type ClusterCapacity = HostCapacity;

impl Resources {
    pub fn preset(p: &SizePreset, os: &OsFamily) -> Option<Self> {
        Some(match (p, os) {
            (SizePreset::Small, OsFamily::Windows) => Self {
                vcpus: 2,
                memory_mib: 4096,
                disk_gib: 64,
            },
            (SizePreset::Medium, OsFamily::Windows) => Self {
                vcpus: 4,
                memory_mib: 8192,
                disk_gib: 80,
            },
            (SizePreset::Large, OsFamily::Windows) => Self {
                vcpus: 8,
                memory_mib: 16384,
                disk_gib: 128,
            },
            (SizePreset::Small, OsFamily::MacOs) => Self {
                vcpus: 4,
                memory_mib: 8192,
                disk_gib: 50,
            },
            (SizePreset::Medium, OsFamily::MacOs) => Self {
                vcpus: 6,
                memory_mib: 12288,
                disk_gib: 64,
            },
            (SizePreset::Small, OsFamily::Linux) => Self {
                vcpus: 2,
                memory_mib: 2048,
                disk_gib: 24,
            },
            (SizePreset::Medium, OsFamily::Linux) => Self {
                vcpus: 4,
                memory_mib: 4096,
                disk_gib: 40,
            },
            (SizePreset::Large, OsFamily::MacOs | OsFamily::Linux) => Self {
                vcpus: 8,
                memory_mib: 16384,
                disk_gib: 80,
            },
            (SizePreset::Custom, _) => return None,
        })
    }
}

impl From<&crate::LabError> for ApiError {
    fn from(e: &crate::LabError) -> Self {
        Self {
            code: e.code().to_owned(),
            message: e.to_string(),
            hint: e.hint().map(str::to_owned),
            field: e.field().map(str::to_owned),
        }
    }
}
