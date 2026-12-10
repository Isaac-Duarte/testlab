//! Backend [`Provider`] abstraction and transfer records for machine lifecycle operations.
//!
//! Each virtualization backend (libvirt, containers, Tart) implements [`Provider`].
//! Implementations must be safe to share behind `Arc<dyn Provider>` and handle concurrent
//! calls. Optional capabilities (archiving, disk flattening, network conditions, and instance
//! ownership claiming) provide sensible defaults that return [`crate::LabError::Unsupported`]
//! or no-op where a backend does not implement them.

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
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConsoleEndpoint {
    pub protocol: ConsoleProtocol,
    pub scope: ConsoleScope,
    pub host: String,
    pub port: u16,
    pub password: Option<String>,
    pub username: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Point-in-time CPU and memory reading for a running backend machine.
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
}

/// A machine backend. Implementations must be cheap to clone/share (`Arc<dyn Provider>`)
/// and safe to call concurrently. Long operations should still return promptly where the
/// backend allows; labd wraps every call in a Job for progress reporting.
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
    /// Save a running machine's memory state to disk and power it off (`managedSave`).
    async fn hibernate(&self, backend_ref: &str) -> LabResult<()> {
        let _ = backend_ref;
        Err(crate::LabError::unsupported("Hibernating a machine"))
    }
    /// Discard saved hibernation state on a hibernated machine so it returns to `Stopped`.
    async fn discard_saved_state(&self, backend_ref: &str) -> LabResult<()> {
        let _ = backend_ref;
        Ok(())
    }
    async fn reboot(&self, backend_ref: &str) -> LabResult<()>;
    /// Remove the machine and its own disks (never base images).
    async fn delete(&self, backend_ref: &str) -> LabResult<()>;

    async fn snapshots(&self, backend_ref: &str) -> LabResult<Vec<Snapshot>>;
    async fn snapshot(&self, backend_ref: &str, name: &str, description: &str) -> LabResult<()>;
    async fn revert(&self, backend_ref: &str, name: &str) -> LabResult<()>;
    async fn delete_snapshot(&self, backend_ref: &str, name: &str) -> LabResult<()>;

    async fn consoles(&self, backend_ref: &str) -> LabResult<Vec<ConsoleEndpoint>>;
    async fn ip_address(&self, backend_ref: &str) -> LabResult<Option<String>>;

    /// Lightweight guest-agent readiness probe (QGA `guest-ping`).
    ///
    /// Returns `Ok(true)` if the guest agent responded, or `Ok(false)` if the machine is still
    /// booting or its guest agent is not answering yet.
    async fn guest_ping(&self, backend_ref: &str) -> LabResult<bool> {
        let _ = backend_ref;
        Ok(true)
    }

    /// Synchronize the guest OS clock to the host's current UTC time (used after resuming from
    /// hibernation so TLS, auth tokens, and agents don't experience clock skew).
    ///
    /// Backends without a guest-time API no-op and return `Ok(())`.
    async fn sync_time(&self, backend_ref: &str) -> LabResult<()> {
        let _ = backend_ref;
        Ok(())
    }

    /// Run a command in the guest (guest agent / docker exec / tart exec).
    /// `timeout`: how long to wait for it to finish (None = the provider's default).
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

    /// Capture the machine's graphical display as raw PNG bytes.
    async fn screenshot(&self, backend_ref: &str) -> LabResult<Vec<u8>> {
        let _ = backend_ref;
        Err(crate::LabError::unsupported("Screenshots"))
    }

    /// Press simultaneous Linux evdev keycodes (`VIR_KEYCODE_SET_LINUX`) on a running machine's
    /// virtual keyboard.
    async fn send_key(&self, backend_ref: &str, keycodes: &[u32]) -> LabResult<()> {
        let _ = (backend_ref, keycodes);
        Err(crate::LabError::unsupported("Sending keyboard input"))
    }

    /// Deliver one atomic batch of virtual pointer events (`0..=32767` tablet coordinates and
    /// mouse buttons / wheel ticks) to a running machine.
    async fn send_mouse(
        &self,
        backend_ref: &str,
        events: &[crate::MouseInputEvent],
    ) -> LabResult<()> {
        let _ = (backend_ref, events);
        Err(crate::LabError::unsupported("Sending mouse input"))
    }

    // ---- archiving. Defaults: not supported by this backend. ----

    /// Bytes a flattened copy of this (stopped) machine's disks needs at most, before
    /// compression: what [`export`](Self::export) may write.
    async fn export_size(&self, backend_ref: &str) -> LabResult<u64> {
        let _ = backend_ref;
        Err(crate::LabError::unsupported("Archiving"))
    }

    /// Write a self-contained copy of a **stopped** machine into the empty folder `dest`:
    /// its disks flattened (no base image needed) and compressed, plus its definition.
    /// Doesn't change the machine. Reports progress (0..=1) through `progress`.
    async fn export(
        &self,
        backend_ref: &str,
        dest: &std::path::Path,
        progress: ProgressFn<'_>,
    ) -> LabResult<MachineExport> {
        let _ = (backend_ref, dest, progress);
        Err(crate::LabError::unsupported("Archiving"))
    }

    /// Remove a machine that was just exported, keeping host-side state its export needs
    /// to come back exactly (libvirt: the TPM state). Never touches base images.
    async fn remove_exported(&self, backend_ref: &str) -> LabResult<()> {
        self.delete(backend_ref).await
    }

    /// Re-create a machine from an export in `src` (files are copied, `src` is unchanged).
    /// `base_image`: a base to link the copy to again (saves space), when it still exists.
    /// Returns the `backend_ref` (normally `export`'s original name).
    async fn import_export(
        &self,
        src: &std::path::Path,
        export: &MachineExport,
        base_image: Option<&str>,
        progress: ProgressFn<'_>,
    ) -> LabResult<String> {
        let _ = (src, export, base_image, progress);
        Err(crate::LabError::unsupported("Restoring an archive"))
    }

    /// Forget host-side state kept by [`remove_exported`](Self::remove_exported) for an
    /// export that will never be restored (the archive is being deleted). Best effort.
    async fn discard_export(&self, export: &MachineExport) -> LabResult<()> {
        let _ = export;
        Ok(())
    }

    // ---- base images from machines. Default: not supported by this backend. ----

    /// Write a **stopped** machine's system disk to `dest` (which must not exist) as one
    /// self-contained qcow2: the backing chain flattened, uncompressed, no snapshots.
    /// Doesn't change the machine. Returns the bytes `dest` takes.
    async fn flatten_disk(
        &self,
        backend_ref: &str,
        dest: &std::path::Path,
        progress: ProgressFn<'_>,
    ) -> LabResult<u64> {
        let _ = (backend_ref, dest, progress);
        Err(crate::LabError::unsupported(
            "Making a base image from a machine",
        ))
    }

    // ---- network conditions. Default: not supported by this backend. ----

    /// The machine's network card: MAC address and, while it runs, the host-side device.
    async fn nic(&self, backend_ref: &str) -> LabResult<NicInfo> {
        let _ = backend_ref;
        Err(crate::LabError::unsupported("Network conditions"))
    }

    /// Make the machine's network behave as `plan` says, replacing whatever was applied
    /// before (idempotent). Stopped machines keep the link and filter settings for their
    /// next start; shaping only applies while running. Returns the NIC it applied to.
    async fn apply_network(&self, backend_ref: &str, plan: &NetworkPlan) -> LabResult<NicInfo> {
        let _ = backend_ref;
        if plan.is_normal() {
            return Ok(NicInfo::default());
        }
        Err(crate::LabError::unsupported("Network conditions"))
    }

    /// Make a [`Ownership::Legacy`] machine this labd's own (e.g. stamp the labd instance id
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

    /// Update a **stopped** machine's vCPU, memory, and (grow-only) virtual disk size.
    async fn resize(&self, backend_ref: &str, resources: &Resources) -> LabResult<()> {
        let _ = (backend_ref, resources);
        Err(crate::LabError::unsupported("Resizing a machine"))
    }

    /// Fork/clone an existing machine (or one of its snapshots) into an independent new machine,
    /// returning its `backend_ref`.
    ///
    /// Parent and child MUST be completely independent after this call: mutating, snapshotting,
    /// or deleting the parent must never corrupt or break the child.
    async fn clone_machine(&self, spec: &CloneSpec, progress: ProgressFn<'_>) -> LabResult<String> {
        let _ = (spec, progress);
        Err(crate::LabError::unsupported("Cloning a machine"))
    }
}

/// Progress callback (0.0..=1.0) for long provider operations.
pub type ProgressFn<'a> = &'a (dyn Fn(f32) + Send + Sync);

/// What [`Provider::export`] wrote; kept in the archive's manifest so
/// [`Provider::import_export`] can re-create the machine.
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

/// What [`Provider::apply_network`] should make of a machine's network (labd computes it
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
