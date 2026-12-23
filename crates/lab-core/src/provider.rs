//! Backend [`Provider`] abstraction, optional capability sub-traits, and transfer records.
//!
//! Every virtualization backend (libvirt, Tart) implements the slim core [`Provider`] trait
//! (identity, inventory, lifecycle, consoles, and IP discovery). Optional capabilities live in
//! cohesive, object-safe sub-traits exposed via `as_*` accessors on [`Provider`]:
//! - [`SnapshotProvider`] (`as_snapshots`)
//! - [`MachineOpsProvider`] (`as_machine_ops` — hibernate, resize, clone)
//! - [`GuestProvider`] (`as_guest` — guest-agent ping, clock sync, exec, file transfer)
//! - [`CuaProvider`] (`as_cua` — screenshots, keyboard/mouse input, display geometry, macro execution)
//! - [`ArchiveProvider`] (`as_archive` — export, import, disk flattening)
//! - [`NetworkProvider`] (`as_network` — NIC inspection and traffic conditioning)
//! - [`MediaProvider`] (`as_media` — virtual CD-ROM ISO attach/eject)
//! - [`ThermalProvider`] (`as_thermal` — virtual IPMI thermal sensors)
//! - [`BatteryProvider`] (`as_battery` — virtual ACPI battery and AC adapter)
//! - [`WifiProvider`] (`as_wifi` — host USB Wi-Fi adapter passthrough)
//!
//! Implementations must be safe to share behind `Arc<dyn Provider>` and handle concurrent calls.

use std::collections::HashMap;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{
    ConsoleProtocol, LabResult, MachineState, OsFamily, ProviderKind, Resources, Snapshot,
};

/// Everything a provider needs to create a machine. Paths are host paths resolved by labd.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateSpec {
    /// Unique backend name, e.g. "tl-alice-win11-3f2a" (labd generates it).
    pub backend_name: String,
    pub os: OsFamily,
    pub os_variant: String,
    pub resources: Resources,
    /// Base image to linked-clone from (golden qcow2, container image, tart image).
    pub base_image: Option<String>,
    /// Install media to attach (OS ISO, driver ISO, seed/unattend ISO), in boot order.
    pub install_media: Vec<String>,
    /// libvirt network / docker network name.
    pub network: String,
    /// Optional KVM hardware overrides (disk bus, Secure Boot, TPM).
    #[serde(default)]
    pub hardware: crate::MachineHardwareConfig,
}

/// Information about a single virtual optical drive (CD-ROM) slot on a hypervisor domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdromSlot {
    /// Target device name (e.g. `"sda"`, `"sdb"`).
    pub target_dev: String,
    /// Currently inserted host file path, or `None` if the tray is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    /// Firmware boot order if configured on this drive (e.g. `Some(1)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_order: Option<u32>,
}

/// Everything a provider needs to fork/clone an existing machine or one of its snapshots.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloneSpec {
    /// Existing source machine handle (e.g. libvirt domain name).
    pub source_backend_ref: String,
    /// Unique target backend name, e.g. "tl-alice-win11-fork-3f2a" (labd generates it).
    pub target_backend_name: String,
    /// Optional snapshot name on the source machine to fork from. `None` forks its current state.
    pub snapshot: Option<String>,
    /// Optional resource overrides for the forked machine (`None` inherits the source's resources).
    pub resources: Option<Resources>,
    /// Optional target network name (`None` inherits the source's network).
    pub network: Option<String>,
}

/// From where a [`ConsoleEndpoint`] is reachable.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ConsoleScope {
    /// A host-side listener (VNC/SPICE of the hypervisor), reachable from the host.
    HostLoopback,
    /// A service inside the guest (RDP/SSH) on the guest's own network address.
    GuestNetwork,
}

/// Where and how to reach a machine's console. labd turns this into a guacd session.
///
/// [`std::fmt::Debug`] redacts `password` so console credentials are never logged in plaintext.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct ConsoleEndpoint {
    pub protocol: ConsoleProtocol,
    pub scope: ConsoleScope,
    pub host: String,
    pub port: u16,
    pub password: Option<String>,
    pub username: Option<String>,
}

impl std::fmt::Debug for ConsoleEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConsoleEndpoint")
            .field("protocol", &self.protocol)
            .field("scope", &self.scope)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("username", &self.username)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Point-in-time CPU, memory, and disk usage reading for a running backend machine.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct DomainSample {
    /// Cumulative guest CPU time in nanoseconds.
    pub cpu_time_ns: u64,
    /// Allocated virtual CPUs.
    pub vcpus: u32,
    /// Live guest RAM used in MiB when reported by balloon/guest stats (`None` if unavailable).
    pub memory_used_mib: Option<u64>,
    /// Guest allocated RAM in MiB.
    pub memory_total_mib: u64,
    /// Host disk space used by the machine's own disks in bytes (`None` if unavailable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_used_bytes: Option<u64>,
}

/// Core machine backend contract.
///
/// Implementations must be cheap to share behind `Arc<dyn Provider>` and safe to call
/// concurrently. Optional subsystems are exposed via the `as_*` capability accessors; backends
/// that do not support a subsystem return `None` rather than implementing stub methods.
#[async_trait]
pub trait Provider: Send + Sync {
    fn kind(&self) -> ProviderKind;

    /// List backend handles this provider manages (used for import + reconciliation).
    async fn list(&self) -> LabResult<Vec<DiscoveredMachine>>;
    async fn state(&self, backend_ref: &str) -> LabResult<MachineState>;

    /// Create (but don't necessarily start) a machine; returns its `backend_ref`.
    async fn create(&self, spec: &CreateSpec) -> LabResult<String>;
    async fn start(&self, backend_ref: &str) -> LabResult<()>;
    /// Graceful shutdown; `force` = power off (or discard saved state on a hibernated machine).
    async fn stop(&self, backend_ref: &str, force: bool) -> LabResult<()>;
    async fn reboot(&self, backend_ref: &str) -> LabResult<()>;
    /// Remove the machine and its own disks (never base images).
    async fn delete(&self, backend_ref: &str) -> LabResult<()>;

    async fn consoles(&self, backend_ref: &str) -> LabResult<Vec<ConsoleEndpoint>>;
    async fn ip_address(&self, backend_ref: &str) -> LabResult<Option<String>>;

    /// Make an [`Ownership::Legacy`] machine this labd's own (e.g. stamp the labd instance id
    /// into its metadata). Called by the reconciler only for legacy machines that labd's
    /// database already has. Backends without instance ownership have nothing to do.
    async fn claim(&self, _backend_ref: &str) -> LabResult<()> {
        Ok(())
    }

    /// Live CPU and memory counters for running [`Ownership::Ours`] machines, keyed by
    /// `backend_ref`. Backends that do not collect guest stats return an empty map.
    async fn domain_stats(&self) -> LabResult<HashMap<String, DomainSample>> {
        Ok(HashMap::new())
    }

    // ---- Optional capability sub-traits ----

    /// Snapshot management capability ([`SnapshotProvider`]).
    fn as_snapshots(&self) -> Option<&dyn SnapshotProvider> {
        None
    }

    /// Advanced machine lifecycle capability ([`MachineOpsProvider`]: hibernate, resize, clone).
    fn as_machine_ops(&self) -> Option<&dyn MachineOpsProvider> {
        None
    }

    /// Guest-agent execution and file transfer capability ([`GuestProvider`]).
    fn as_guest(&self) -> Option<&dyn GuestProvider> {
        None
    }

    /// Graphical display and HID input capability ([`CuaProvider`]).
    fn as_cua(&self) -> Option<&dyn CuaProvider> {
        None
    }

    /// Machine archiving and base-image disk flattening capability ([`ArchiveProvider`]).
    fn as_archive(&self) -> Option<&dyn ArchiveProvider> {
        None
    }

    /// Host-side NIC inspection and network conditioning capability ([`NetworkProvider`]).
    fn as_network(&self) -> Option<&dyn NetworkProvider> {
        None
    }

    /// Virtual optical media (CD-ROM) attach/eject capability ([`MediaProvider`]).
    fn as_media(&self) -> Option<&dyn MediaProvider> {
        None
    }

    /// Virtual thermal sensor emulation capability ([`ThermalProvider`]).
    fn as_thermal(&self) -> Option<&dyn ThermalProvider> {
        None
    }

    /// Virtual ACPI battery and AC adapter emulation capability ([`BatteryProvider`]).
    fn as_battery(&self) -> Option<&dyn BatteryProvider> {
        None
    }

    /// Physical USB Wi-Fi adapter passthrough capability ([`WifiProvider`]).
    fn as_wifi(&self) -> Option<&dyn WifiProvider> {
        None
    }
}

/// Optional snapshot management capability for a [`Provider`].
#[async_trait]
pub trait SnapshotProvider: Send + Sync {
    async fn snapshots(&self, backend_ref: &str) -> LabResult<Vec<Snapshot>>;
    async fn snapshot(&self, backend_ref: &str, name: &str, description: &str) -> LabResult<()>;
    async fn revert(&self, backend_ref: &str, name: &str) -> LabResult<()>;
    async fn delete_snapshot(&self, backend_ref: &str, name: &str) -> LabResult<()>;
}

/// Optional advanced machine lifecycle mutations (hibernate, resize, clone) for a [`Provider`].
#[async_trait]
pub trait MachineOpsProvider: Send + Sync {
    /// Save a running machine's memory state to disk and power it off (`managedSave`).
    async fn hibernate(&self, backend_ref: &str) -> LabResult<()>;

    /// Update a **stopped** machine's vCPU, memory, and (grow-only) virtual disk size.
    async fn resize(&self, backend_ref: &str, resources: &Resources) -> LabResult<()>;

    /// Fork/clone an existing machine (or one of its snapshots) into an independent new machine,
    /// returning its `backend_ref`.
    ///
    /// Parent and child MUST be completely independent after this call: mutating, snapshotting,
    /// or deleting the parent must never corrupt or break the child.
    async fn clone_machine(&self, spec: &CloneSpec, progress: ProgressFn<'_>) -> LabResult<String>;
}

/// Optional guest-agent capability (ping, clock sync, command execution, file transfer).
#[async_trait]
pub trait GuestProvider: Send + Sync {
    /// Lightweight guest-agent readiness probe (QGA `guest-ping`).
    ///
    /// Returns `Ok(true)` if the guest agent responded, or `Ok(false)` if the machine is still
    /// booting or its guest agent is not answering yet.
    async fn guest_ping(&self, _backend_ref: &str) -> LabResult<bool> {
        Ok(true)
    }

    /// Synchronize the guest OS clock to the host's current UTC time (used after resuming from
    /// hibernation so TLS, auth tokens, and agents don't experience clock skew).
    ///
    /// Backends without a guest-time API no-op and return `Ok(())`.
    async fn sync_time(&self, _backend_ref: &str) -> LabResult<()> {
        Ok(())
    }

    /// Run a command in the guest (guest agent / tart exec).
    /// `timeout`: how long to wait for it to finish (`None` = the provider's default).
    async fn exec(
        &self,
        backend_ref: &str,
        program: &str,
        args: &[String],
        timeout: Option<std::time::Duration>,
    ) -> LabResult<ExecOutput>;

    async fn push_file(
        &self,
        backend_ref: &str,
        local: &std::path::Path,
        guest_path: &str,
    ) -> LabResult<u64>;

    async fn pull_file(
        &self,
        backend_ref: &str,
        guest_path: &str,
        local: &std::path::Path,
    ) -> LabResult<u64>;
}

/// Optional graphical display and HID input (CUA) capability for a [`Provider`].
#[async_trait]
pub trait CuaProvider: Send + Sync {
    /// Capture the machine's graphical display as raw PNG bytes.
    async fn screenshot(&self, backend_ref: &str) -> LabResult<Vec<u8>>;

    /// Press simultaneous Linux evdev keycodes (`VIR_KEYCODE_SET_LINUX`) on a running machine's
    /// virtual keyboard.
    async fn send_key(&self, backend_ref: &str, keycodes: &[u32]) -> LabResult<()>;

    /// Deliver a batched sequence of pointer steps (with optional per-step dwell) in one call.
    async fn send_mouse_sequence(
        &self,
        backend_ref: &str,
        steps: &[crate::MouseStep],
    ) -> LabResult<()>;

    /// Deliver a batched sequence of keyboard chord steps on the worker node in a single call.
    ///
    /// Default fallback delegates [`crate::KeyAction::Press`] and [`crate::KeyAction::Hold`] steps
    /// to [`Self::send_key`]; backends with split key event support (e.g. QMP `input-send-event`
    /// or RFB) override this to handle `Down`/`Up`, inter-step delays, and RAII modifier cleanup.
    async fn send_key_sequence(
        &self,
        backend_ref: &str,
        steps: &[crate::KeyChordStep],
        _default_delay_ms: u32,
    ) -> LabResult<()> {
        for step in steps {
            match step.action {
                crate::KeyAction::Press | crate::KeyAction::Hold { .. } => {
                    if !step.keycodes.is_empty() {
                        self.send_key(backend_ref, &step.keycodes).await?;
                    }
                }
                crate::KeyAction::Down | crate::KeyAction::Up => {
                    return Err(crate::LabError::unsupported("Split key down/up events"));
                }
            }
        }
        Ok(())
    }

    /// Query the running machine's physical and logical display geometry cheaply.
    ///
    /// Default fallback inspects the PNG `IHDR` dimensions of [`Self::screenshot`]; backends with
    /// cached or RFB-reported display dimensions override this to avoid full framebuffer captures.
    async fn display_geometry(&self, backend_ref: &str) -> LabResult<crate::DisplayGeometry> {
        let png = self.screenshot(backend_ref).await?;
        let (w, h) = crate::mouse::png_dimensions(&png).ok_or_else(|| {
            crate::LabError::backend(
                "Couldn't determine display geometry from screenshot PNG header",
                None,
            )
        })?;
        Ok(crate::DisplayGeometry::from_physical(w, h))
    }

    /// Release any currently held virtual keys, modifiers, or mouse buttons on a running machine.
    ///
    /// Backends that do not track held state default to a no-op `Ok(())`.
    async fn release_all_inputs(&self, _backend_ref: &str) -> LabResult<()> {
        Ok(())
    }

    /// Execute a sequential macro of guest input steps on the worker node, failing fast on error
    /// and optionally capturing a settled post-action screenshot.
    ///
    /// Default fallback executes steps sequentially via [`crate::execute_guest_act_default`].
    async fn execute_guest_act(
        &self,
        backend_ref: &str,
        req: &crate::GuestActRequest,
    ) -> LabResult<crate::GuestActResponse> {
        crate::execute_guest_act_default(self, backend_ref, req).await
    }
}

/// Optional archiving and disk-flattening capability for a [`Provider`].
///
/// The three host-local filesystem methods (`export`, `import_export`, `flatten_disk`) default to
/// [`crate::LabError::Unsupported`] so remote Protocol v2 providers (which stream archives via
/// presigned artifact grants) only implement the metadata/cleanup RPCs.
#[async_trait]
pub trait ArchiveProvider: Send + Sync {
    /// Bytes a flattened copy of this (stopped) machine's disks needs at most, before
    /// compression: what [`export`](Self::export) may write.
    async fn export_size(&self, backend_ref: &str) -> LabResult<u64>;

    /// Remove a machine that was just exported, keeping host-side state its export needs
    /// to come back exactly (libvirt: the TPM state). Never touches base images.
    async fn remove_exported(&self, backend_ref: &str) -> LabResult<()>;

    /// Forget host-side state kept by [`remove_exported`](Self::remove_exported) for an
    /// export that will never be restored (the archive is being deleted). Best effort.
    async fn discard_export(&self, export: &MachineExport) -> LabResult<()>;

    /// Write a self-contained copy of a **stopped** machine into the empty folder `dest`:
    /// its disks flattened (no base image needed) and compressed, plus its definition.
    /// Doesn't change the machine. Reports progress (`0..=1`) through `progress`.
    async fn export(
        &self,
        _backend_ref: &str,
        _dest: &std::path::Path,
        _progress: ProgressFn<'_>,
    ) -> LabResult<MachineExport> {
        Err(crate::LabError::unsupported("Archiving"))
    }

    /// Re-create a machine from an export in `src` (files are copied, `src` is unchanged).
    /// `base_image`: a base to link the copy to again (saves space), when it still exists.
    /// Returns the `backend_ref` (normally `export`'s original name).
    async fn import_export(
        &self,
        _src: &std::path::Path,
        _export: &MachineExport,
        _base_image: Option<&str>,
        _progress: ProgressFn<'_>,
    ) -> LabResult<String> {
        Err(crate::LabError::unsupported("Restoring an archive"))
    }

    /// Write a **stopped** machine's system disk to `dest` (which must not exist) as one
    /// self-contained qcow2: the backing chain flattened, uncompressed, no snapshots.
    /// Doesn't change the machine. Returns the bytes `dest` takes.
    async fn flatten_disk(
        &self,
        _backend_ref: &str,
        _dest: &std::path::Path,
        _progress: ProgressFn<'_>,
    ) -> LabResult<u64> {
        Err(crate::LabError::unsupported(
            "Making a base image from a machine",
        ))
    }
}

/// Optional host-side NIC inspection and network conditioning capability for a [`Provider`].
#[async_trait]
pub trait NetworkProvider: Send + Sync {
    /// The machine's network card: MAC address and, while it runs, the host-side device.
    async fn nic(&self, backend_ref: &str) -> LabResult<NicInfo>;

    /// Make the machine's network behave as `plan` says, replacing whatever was applied
    /// before (idempotent). Stopped machines keep the link and filter settings for their
    /// next start; shaping only applies while running. Returns the NIC it applied to.
    async fn apply_network(&self, backend_ref: &str, plan: &NetworkPlan) -> LabResult<NicInfo>;
}

/// Optional virtual optical media (CD-ROM) management capability for a [`Provider`].
#[async_trait]
pub trait MediaProvider: Send + Sync {
    /// List virtual optical drive slots currently defined on `backend_ref`.
    async fn list_media(&self, backend_ref: &str) -> LabResult<Vec<CdromSlot>>;

    /// Insert or swap an ISO file at `iso_path` into a CD-ROM slot on `backend_ref` (running or
    /// stopped). When `target_dev` is `None`, uses the primary CD-ROM slot. Returns the updated
    /// [`CdromSlot`].
    async fn attach_media(
        &self,
        backend_ref: &str,
        iso_path: &str,
        target_dev: Option<&str>,
    ) -> LabResult<CdromSlot>;

    /// Eject media from a CD-ROM slot on `backend_ref` (running or stopped). When `target_dev`
    /// is `None`, ejects the first occupied CD-ROM slot (or slot 0). Returns the updated
    /// [`CdromSlot`].
    async fn eject_media(
        &self,
        backend_ref: &str,
        target_dev: Option<&str>,
    ) -> LabResult<CdromSlot>;
}

/// Optional virtual thermal sensor management capability for a [`Provider`].
///
/// Implementations attach a virtual IPMI 2.0 BMC (`ipmi-bmc-extern` + `isa-ipmi-kcs`) to KVM
/// domains and serve live sensor readings, thresholds, and fault states over a host-local socket.
#[async_trait]
pub trait ThermalProvider: Send + Sync {
    /// Inspect whether virtual thermal hardware is currently attached to `backend_ref` and return
    /// the active [`crate::ThermalConfig`] served by the node, if any.
    async fn thermal_state(
        &self,
        backend_ref: &str,
    ) -> LabResult<(bool, Option<crate::ThermalConfig>)>;

    /// Apply `config` to `backend_ref`.
    ///
    /// * On a stopped machine, attaches or detaches the virtual thermal BMC in the domain
    ///   definition and stages the desired sensor state.
    /// * On a running machine that already has the virtual thermal BMC attached, updates the live
    ///   sensor readings, thresholds, and fault states immediately without restarting the guest.
    /// * Returns `true` when the virtual thermal BMC hardware is attached after applying.
    async fn apply_thermal(
        &self,
        backend_ref: &str,
        config: &crate::ThermalConfig,
    ) -> LabResult<bool>;
}

/// Optional virtual ACPI battery and AC adapter management capability for a [`Provider`].
///
/// Implementations attach a virtual ACPI Control Method Battery (`PNP0C0A`) and AC Adapter
/// (`ACPI0003`) to KVM domains and serve live charge, state, health, and adapter updates without
/// restarting the guest.
#[async_trait]
pub trait BatteryProvider: Send + Sync {
    /// Inspect whether virtual battery hardware is currently attached to `backend_ref` and return
    /// the active [`crate::BatteryConfig`] served by the node, if any.
    async fn battery_state(
        &self,
        backend_ref: &str,
    ) -> LabResult<(bool, Option<crate::BatteryConfig>)>;

    /// Apply `config` to `backend_ref`.
    ///
    /// * On a stopped machine, attaches or detaches the virtual ACPI battery hardware in the
    ///   domain definition and stages the desired battery state.
    /// * On a running machine that already has virtual battery hardware attached, updates live
    ///   charge, AC adapter status, rate, voltage, capacity/health, and cycle count immediately
    ///   without restarting the guest.
    /// * Returns `true` when the virtual battery hardware is attached after applying.
    async fn apply_battery(
        &self,
        backend_ref: &str,
        config: &crate::BatteryConfig,
    ) -> LabResult<bool>;
}

/// Optional physical USB Wi-Fi adapter passthrough capability for a [`Provider`].
///
/// Implementations discover physical USB Wi-Fi dongles on Linux KVM nodes and attach or detach
/// them exclusively to domains via libvirt `<hostdev mode='subsystem' type='usb' managed='yes'>`
/// on the VM's xHCI USB controller (supporting both stopped VMs and live hot-plug).
#[async_trait]
pub trait WifiProvider: Send + Sync {
    /// Discover physical USB Wi-Fi adapters currently present on the compute node.
    async fn list_wifi_adapters(&self) -> LabResult<Vec<crate::HostWifiAdapter>>;

    /// Inspect whether a USB Wi-Fi adapter is currently attached to `backend_ref`.
    async fn wifi_state(
        &self,
        backend_ref: &str,
    ) -> LabResult<Option<crate::MachineWifiAttachment>>;

    /// Attach the host USB Wi-Fi adapter at physical USB port path `adapter_id` (e.g. `"1-9"`)
    /// to `backend_ref` (stopped or running hot-plug).
    ///
    /// When `expected_vendor_id` and `expected_product_id` are provided, verifies the USB device
    /// currently connected at `adapter_id` still matches before passing it through.
    async fn attach_wifi(
        &self,
        backend_ref: &str,
        adapter_id: &str,
        expected_vendor_id: Option<&str>,
        expected_product_id: Option<&str>,
    ) -> LabResult<crate::MachineWifiAttachment>;

    /// Detach any USB Wi-Fi passthrough device from `backend_ref` (stopped or running).
    ///
    /// Idempotent: succeeds if no USB Wi-Fi passthrough device is present.
    async fn detach_wifi(&self, backend_ref: &str) -> LabResult<()>;
}

impl dyn Provider + '_ {
    /// Require snapshot support on this provider or return [`crate::LabError::Unsupported`].
    pub fn require_snapshots(&self) -> LabResult<&dyn SnapshotProvider> {
        self.as_snapshots()
            .ok_or_else(|| crate::LabError::unsupported("Snapshots"))
    }

    /// Require advanced machine operations (hibernate/resize/clone) or return
    /// [`crate::LabError::Unsupported`].
    pub fn require_machine_ops(&self) -> LabResult<&dyn MachineOpsProvider> {
        self.as_machine_ops()
            .ok_or_else(|| crate::LabError::unsupported("Advanced machine operations"))
    }

    /// Require guest-agent support on this provider or return [`crate::LabError::Unsupported`].
    pub fn require_guest(&self) -> LabResult<&dyn GuestProvider> {
        self.as_guest()
            .ok_or_else(|| crate::LabError::unsupported("Guest agent operations"))
    }

    /// Require graphical display/input (CUA) support or return [`crate::LabError::Unsupported`].
    pub fn require_cua(&self) -> LabResult<&dyn CuaProvider> {
        self.as_cua()
            .ok_or_else(|| crate::LabError::unsupported("Graphical display and input"))
    }

    /// Require archive/export support or return [`crate::LabError::Unsupported`].
    pub fn require_archive(&self) -> LabResult<&dyn ArchiveProvider> {
        self.as_archive()
            .ok_or_else(|| crate::LabError::unsupported("Archiving"))
    }

    /// Require network conditioning support or return [`crate::LabError::Unsupported`].
    pub fn require_network(&self) -> LabResult<&dyn NetworkProvider> {
        self.as_network()
            .ok_or_else(|| crate::LabError::unsupported("Network conditions"))
    }

    /// Require virtual optical media (CD-ROM) support or return [`crate::LabError::Unsupported`].
    pub fn require_media(&self) -> LabResult<&dyn MediaProvider> {
        self.as_media()
            .ok_or_else(|| crate::LabError::unsupported("Optical media (CD-ROM) management"))
    }

    /// Require virtual thermal sensor support or return [`crate::LabError::Unsupported`].
    pub fn require_thermal(&self) -> LabResult<&dyn ThermalProvider> {
        self.as_thermal()
            .ok_or_else(|| crate::LabError::unsupported("Virtual thermal sensors"))
    }

    /// Require virtual battery emulation support or return [`crate::LabError::Unsupported`].
    pub fn require_battery(&self) -> LabResult<&dyn BatteryProvider> {
        self.as_battery()
            .ok_or_else(|| crate::LabError::unsupported("Virtual battery emulation"))
    }

    /// Require physical USB Wi-Fi passthrough support or return [`crate::LabError::Unsupported`].
    pub fn require_wifi(&self) -> LabResult<&dyn WifiProvider> {
        self.as_wifi()
            .ok_or_else(|| crate::LabError::unsupported("USB Wi-Fi passthrough"))
    }

    /// Apply `plan` when the backend implements [`NetworkProvider`], or treat a
    /// [`NetworkPlan::normal`] plan as a no-op returning default [`NicInfo`] on backends without
    /// network conditioning.
    pub async fn apply_network_or_normal(
        &self,
        backend_ref: &str,
        plan: &NetworkPlan,
    ) -> LabResult<NicInfo> {
        match self.as_network() {
            Some(net) => net.apply_network(backend_ref, plan).await,
            None if plan.is_normal() => Ok(NicInfo::default()),
            None => Err(crate::LabError::unsupported("Network conditions")),
        }
    }
}

/// Progress callback (0.0..=1.0) for long provider operations.
pub type ProgressFn<'a> = &'a (dyn Fn(f32) + Send + Sync);

/// What [`ArchiveProvider::export`] wrote; kept in the archive's manifest so
/// [`ArchiveProvider::import_export`] can re-create the machine.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MachineExport {
    /// The backend's name for the machine (libvirt domain name).
    pub backend_ref: String,
    /// Backend-specific definition (libvirt: the domain XML, with the paths of the
    /// machine's own files replaced by `{{dir}}`).
    pub definition: String,
    /// Files written into the export folder (names relative to it).
    pub files: Vec<String>,
    /// Bytes those files take.
    pub size_bytes: u64,
    /// The base image the machine was a linked clone of, if any.
    pub base_image: Option<String>,
}

/// Which labd a machine on a backend belongs to. Several labds (production and dev
/// instances) can share one host; each only adopts and acts on its own machines.
/// Machines of *another* labd instance are never reported by [`Provider::list`].
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Ownership {
    /// Made by this labd (carries its instance id).
    Ours,
    /// Made by a Testlab from before instance ids: this labd's only if its database
    /// already has the machine (then it is claimed), otherwise another instance's.
    Legacy,
    /// Not made by Testlab (e.g. a VM built by hand before Testlab existed).
    #[default]
    Unmanaged,
}

/// A machine found on a backend, possibly not yet known to labd (e.g. pre-existing VMs).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredMachine {
    pub backend_ref: String,
    pub state: MachineState,
    pub resources: Resources,
    pub os_hint: Option<OsFamily>,
    /// Created by Testlab (has the provider's name prefix / Testlab metadata), as opposed
    /// to a pre-existing machine labd merely adopts.
    pub managed: bool,
    /// Multi-instance ownership classification. `managed` is true for [`Ownership::Ours`] and
    /// [`Ownership::Legacy`].
    #[serde(default)]
    pub ownership: Ownership,
    /// Bytes of host storage the machine's own disks take (a linked clone's overlay, not
    /// the shared base image). Best effort: None when the backend can't tell.
    #[serde(default)]
    pub disk_used_bytes: Option<u64>,
}

/// What [`NetworkProvider::apply_network`] should make of a machine's network (labd computes it
/// from the machine's [`crate::NetworkCondition`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NetworkPlan {
    /// false = the virtual cable is unplugged.
    pub link_up: bool,
    /// Some = isolated: only frames to and from these MAC addresses (its group, its own
    /// included), plus ARP and DHCP, get through.
    pub isolate_peers: Option<Vec<String>>,
    /// Latency, loss and bandwidth on the host side of its NIC.
    pub shaping: Option<crate::NetShaping>,
}

impl NetworkPlan {
    pub fn normal() -> Self {
        Self {
            link_up: true,
            isolate_peers: None,
            shaping: None,
        }
    }

    pub fn is_normal(&self) -> bool {
        self.link_up && self.isolate_peers.is_none() && self.shaping.is_none()
    }
}

/// A machine's network card, as far as the backend can tell.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct NicInfo {
    /// e.g. "52:54:00:12:34:56" (lower case).
    pub mac: Option<String>,
    /// The host-side device while it runs (libvirt: the tap, e.g. "vnet12").
    pub tap: Option<String>,
}

#[cfg(test)]
mod default_cua_tests {
    use std::future::Future;
    use std::pin::pin;
    use std::sync::Mutex;
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::{
        DisplayGeometry, GuestActRequest, GuestActStep, KeyAction, KeyChordStep, MouseButton,
        MouseInputEvent, MouseStep, ScreenshotFormat,
    };

    fn block_on_ready<F: Future>(fut: F) -> F::Output {
        let mut fut = pin!(fut);
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(out) => out,
            Poll::Pending => panic!("mock provider future unexpectedly yielded Pending"),
        }
    }

    fn minimal_png_header(w: u32, h: u32) -> Vec<u8> {
        let mut png = Vec::with_capacity(24);
        png.extend_from_slice(crate::png::PNG_MAGIC);
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&w.to_be_bytes());
        png.extend_from_slice(&h.to_be_bytes());
        png
    }

    struct StubCuaProvider {
        keys: Mutex<Vec<Vec<u32>>>,
        mouse: Mutex<Vec<Vec<MouseInputEvent>>>,
        png: Vec<u8>,
    }

    #[async_trait]
    impl CuaProvider for StubCuaProvider {
        async fn screenshot(&self, _: &str) -> LabResult<Vec<u8>> {
            Ok(self.png.clone())
        }
        async fn send_key(&self, _: &str, keycodes: &[u32]) -> LabResult<()> {
            self.keys.lock().unwrap().push(keycodes.to_vec());
            Ok(())
        }
        async fn send_mouse_sequence(&self, _: &str, steps: &[MouseStep]) -> LabResult<()> {
            let mut log = self.mouse.lock().unwrap();
            for step in steps {
                if !step.events.is_empty() {
                    log.push(step.events.clone());
                }
            }
            Ok(())
        }
    }

    struct MinimalCoreProvider;

    #[async_trait]
    impl Provider for MinimalCoreProvider {
        fn kind(&self) -> ProviderKind {
            ProviderKind::Tart
        }
        async fn list(&self) -> LabResult<Vec<DiscoveredMachine>> {
            Ok(Vec::new())
        }
        async fn state(&self, _: &str) -> LabResult<MachineState> {
            Ok(MachineState::Stopped)
        }
        async fn create(&self, _: &CreateSpec) -> LabResult<String> {
            Ok(String::new())
        }
        async fn start(&self, _: &str) -> LabResult<()> {
            Ok(())
        }
        async fn stop(&self, _: &str, _: bool) -> LabResult<()> {
            Ok(())
        }
        async fn reboot(&self, _: &str) -> LabResult<()> {
            Ok(())
        }
        async fn delete(&self, _: &str) -> LabResult<()> {
            Ok(())
        }
        async fn consoles(&self, _: &str) -> LabResult<Vec<ConsoleEndpoint>> {
            Ok(Vec::new())
        }
        async fn ip_address(&self, _: &str) -> LabResult<Option<String>> {
            Ok(None)
        }
    }

    #[test]
    fn capability_accessors_default_to_none_and_return_unsupported() {
        let p: &dyn Provider = &MinimalCoreProvider;
        assert!(p.as_snapshots().is_none());
        assert!(p.as_machine_ops().is_none());
        assert!(p.as_guest().is_none());
        assert!(p.as_cua().is_none());
        assert!(p.as_archive().is_none());
        assert!(p.as_network().is_none());
        assert!(p.as_media().is_none());
        assert!(p.as_thermal().is_none());
        assert!(p.as_battery().is_none());

        assert_eq!(p.require_snapshots().err().unwrap().code(), "unsupported");
        assert_eq!(p.require_machine_ops().err().unwrap().code(), "unsupported");
        assert_eq!(p.require_guest().err().unwrap().code(), "unsupported");
        assert_eq!(p.require_cua().err().unwrap().code(), "unsupported");
        assert_eq!(p.require_archive().err().unwrap().code(), "unsupported");
        assert_eq!(p.require_network().err().unwrap().code(), "unsupported");
        assert_eq!(p.require_media().err().unwrap().code(), "unsupported");
        assert_eq!(p.require_thermal().err().unwrap().code(), "unsupported");
        assert_eq!(p.require_battery().err().unwrap().code(), "unsupported");

        assert_eq!(
            block_on_ready(p.apply_network_or_normal("vm1", &NetworkPlan::normal())).unwrap(),
            NicInfo::default()
        );
        let offline = NetworkPlan {
            link_up: false,
            ..NetworkPlan::normal()
        };
        assert_eq!(
            block_on_ready(p.apply_network_or_normal("vm1", &offline))
                .unwrap_err()
                .code(),
            "unsupported"
        );
    }

    #[test]
    fn default_provider_cua_fallbacks_work_and_fail_fast() {
        let p = StubCuaProvider {
            keys: Mutex::new(Vec::new()),
            mouse: Mutex::new(Vec::new()),
            png: minimal_png_header(1280, 800),
        };

        // display_geometry falls back to PNG IHDR dimensions.
        let geom = block_on_ready(p.display_geometry("vm1")).unwrap();
        assert_eq!(geom, DisplayGeometry::from_physical(1280, 800));

        // release_all_inputs defaults to no-op Ok(()).
        block_on_ready(p.release_all_inputs("vm1")).unwrap();

        // send_key_sequence delegates Press/Hold and rejects split Down/Up by default.
        block_on_ready(p.send_key_sequence(
            "vm1",
            &[
                KeyChordStep::press(vec![28]),
                KeyChordStep {
                    keycodes: vec![57],
                    action: KeyAction::Hold { hold_ms: 100 },
                    delay_ms: Some(10),
                },
            ],
            40,
        ))
        .unwrap();
        assert_eq!(*p.keys.lock().unwrap(), vec![vec![28], vec![57]]);

        let err = block_on_ready(p.send_key_sequence(
            "vm1",
            &[KeyChordStep {
                keycodes: vec![29],
                action: KeyAction::Down,
                delay_ms: None,
            }],
            0,
        ))
        .unwrap_err();
        assert_eq!(err.code(), "unsupported");

        // send_mouse_sequence delegates each step.
        block_on_ready(p.send_mouse_sequence(
            "vm1",
            &[MouseStep::new(
                vec![MouseInputEvent::Button {
                    button: MouseButton::WheelRight,
                    down: true,
                }],
                Some(20),
            )],
        ))
        .unwrap();
        assert_eq!(p.mouse.lock().unwrap().len(), 1);

        // execute_guest_act executes sequentially and attaches screenshot when requested.
        let act_req = GuestActRequest {
            steps: vec![
                GuestActStep::Click {
                    x: Some(640),
                    y: Some(400),
                    target_ref: None,
                    epoch: None,
                    modifiers: vec![],
                },
                GuestActStep::Type {
                    text: "hi".into(),
                    delay_ms: None,
                    unicode_mode: None,
                },
                GuestActStep::Sleep { ms: 0 },
            ],
            include_screenshot: true,
            ..Default::default()
        };
        let resp = block_on_ready(p.execute_guest_act("vm1", &act_req)).unwrap();
        assert_eq!(resp.steps_executed, 3);
        assert_eq!(resp.failed_step, None);
        assert!(resp.error.is_none());
        assert!(resp.screenshot_base64.is_some());
        let meta = resp.screenshot_meta.unwrap();
        assert_eq!((meta.width, meta.height), (1280, 800));
        assert_eq!(meta.format, ScreenshotFormat::Png);

        // Fail-fast on unresolved target_ref stops before subsequent steps.
        let fail_req = GuestActRequest {
            steps: vec![
                GuestActStep::Move {
                    x: Some(10),
                    y: Some(20),
                    target_ref: None,
                    epoch: None,
                },
                GuestActStep::Click {
                    x: None,
                    y: None,
                    target_ref: Some("e1".into()),
                    epoch: Some(1),
                    modifiers: vec![],
                },
                GuestActStep::Key {
                    keys: vec!["Enter".into()],
                    delay_ms: None,
                },
            ],
            include_screenshot: false,
            ..Default::default()
        };
        let fail_resp = block_on_ready(p.execute_guest_act("vm1", &fail_req)).unwrap();
        assert_eq!(fail_resp.steps_executed, 1);
        assert_eq!(fail_resp.failed_step, Some(1));
        assert!(fail_resp.error.as_deref().unwrap().contains("target_ref"));
    }

    #[test]
    fn console_endpoint_debug_redacts_password() {
        let ep = ConsoleEndpoint {
            protocol: ConsoleProtocol::Vnc,
            scope: ConsoleScope::HostLoopback,
            host: "127.0.0.1".into(),
            port: 5900,
            password: Some("super-secret-vnc-pw".into()),
            username: Some("admin".into()),
        };
        let dbg = format!("{ep:?}");
        assert!(
            !dbg.contains("super-secret-vnc-pw"),
            "password leaked in Debug: {dbg}"
        );
        assert!(
            dbg.contains("[REDACTED]"),
            "expected redaction marker: {dbg}"
        );
        assert!(dbg.contains("127.0.0.1"));

        let no_pw = ConsoleEndpoint {
            password: None,
            ..ep
        };
        let dbg_none = format!("{no_pw:?}");
        assert!(dbg_none.contains("password: None"), "{dbg_none}");
    }

    #[test]
    fn execute_guest_act_default_enforces_sleep_chord_wheel_and_png_guards() {
        let p = StubCuaProvider {
            keys: Mutex::new(Vec::new()),
            mouse: Mutex::new(Vec::new()),
            png: minimal_png_header(1280, 800),
        };

        // Non-zero Sleep fails fast instead of silently succeeding with zero delay.
        let sleep_resp = block_on_ready(p.execute_guest_act(
            "vm1",
            &GuestActRequest {
                steps: vec![GuestActStep::Sleep { ms: 50 }],
                ..Default::default()
            },
        ))
        .unwrap();
        assert_eq!(sleep_resp.failed_step, Some(0));
        assert!(sleep_resp.error.as_deref().unwrap_or("").contains("Sleep"));

        // Wheel button on MouseDown is rejected.
        let wheel_resp = block_on_ready(p.execute_guest_act(
            "vm1",
            &GuestActRequest {
                steps: vec![GuestActStep::MouseDown {
                    x: Some(10),
                    y: Some(10),
                    target_ref: None,
                    epoch: None,
                    button: Some(MouseButton::WheelUp),
                    modifiers: vec![],
                }],
                ..Default::default()
            },
        ))
        .unwrap();
        assert_eq!(wheel_resp.failed_step, Some(0));
        assert!(
            wheel_resp
                .error
                .as_deref()
                .unwrap_or("")
                .contains("Scroll wheel")
        );

        // Combined modifiers exceeding MAX_CHORD_KEYS are rejected.
        let chord_resp = block_on_ready(p.execute_guest_act(
            "vm1",
            &GuestActRequest {
                steps: vec![GuestActStep::Click {
                    x: Some(10),
                    y: Some(10),
                    target_ref: None,
                    epoch: None,
                    modifiers: vec![
                        "Ctrl".into(),
                        "Alt".into(),
                        "Shift".into(),
                        "Win".into(),
                        "a".into(),
                        "b".into(),
                        "c".into(),
                        "d".into(),
                        "e".into(),
                    ],
                }],
                ..Default::default()
            },
        ))
        .unwrap();
        assert_eq!(chord_resp.failed_step, Some(0));
        assert!(
            chord_resp
                .error
                .as_deref()
                .unwrap_or("")
                .contains("maximum")
        );

        // Partial screen hints fail fast.
        let hint_err = block_on_ready(p.execute_guest_act(
            "vm1",
            &GuestActRequest {
                screen_width: Some(1920),
                screen_height: None,
                ..Default::default()
            },
        ))
        .unwrap_err();
        assert_eq!(hint_err.code(), "invalid");

        // Corrupt PNG bytes return a backend error instead of fabricating 0x0 metadata.
        let bad_p = StubCuaProvider {
            keys: Mutex::new(Vec::new()),
            mouse: Mutex::new(Vec::new()),
            png: b"not a valid png".to_vec(),
        };
        let png_err = block_on_ready(bad_p.execute_guest_act(
            "vm1",
            &GuestActRequest {
                include_screenshot: true,
                ..Default::default()
            },
        ))
        .unwrap_err();
        assert_eq!(png_err.code(), "backend");
    }
}
