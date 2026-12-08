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
    /// Ask for GPU acceleration (virgl for VMs, --gpus for containers).
    pub gpu: bool,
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

/// Where and how to reach a machine's console. labd turns this into a guacd/Selkies session.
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

/// A machine backend. Implementations must be cheap to clone/share (`Arc<dyn Provider>`)
/// and safe to call concurrently. Long operations should still return promptly where the
/// backend allows; labd wraps every call in a Job for progress reporting.
#[async_trait]
pub trait Provider: Send + Sync {
    fn kind(&self) -> ProviderKind;

    /// List backend handles this provider manages (used for import + reconciliation).
    async fn list(&self) -> LabResult<Vec<DiscoveredMachine>>;
    async fn state(&self, backend_ref: &str) -> LabResult<MachineState>;

    /// Create (but don't necessarily start) a machine; returns its backend_ref.
    async fn create(&self, spec: &CreateSpec) -> LabResult<String>;
    async fn start(&self, backend_ref: &str) -> LabResult<()>;
    /// Graceful shutdown; `force` = power off.
    async fn stop(&self, backend_ref: &str, force: bool) -> LabResult<()>;
    async fn reboot(&self, backend_ref: &str) -> LabResult<()>;
    /// Remove the machine and its own disks (never base images).
    async fn delete(&self, backend_ref: &str) -> LabResult<()>;

    async fn snapshots(&self, backend_ref: &str) -> LabResult<Vec<Snapshot>>;
    async fn snapshot(&self, backend_ref: &str, name: &str, description: &str) -> LabResult<()>;
    async fn revert(&self, backend_ref: &str, name: &str) -> LabResult<()>;
    async fn delete_snapshot(&self, backend_ref: &str, name: &str) -> LabResult<()>;

    async fn consoles(&self, backend_ref: &str) -> LabResult<Vec<ConsoleEndpoint>>;
    async fn ip_address(&self, backend_ref: &str) -> LabResult<Option<String>>;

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

    /// Make a [`Ownership::Legacy`] machine this labd's own (e.g. stamp the labd instance id
    /// into its metadata). Called by the reconciler only for legacy machines that labd's
    /// database already has. Backends without instance ownership have nothing to do.
    async fn claim(&self, _backend_ref: &str) -> LabResult<()> {
        Ok(())
    }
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
    /// Whose machine this is (WP-17). `managed` = `Ours` or `Legacy`.
    #[serde(default)]
    pub ownership: Ownership,
    /// Bytes of host storage the machine's own disks take (a linked clone's overlay, not
    /// the shared base image). Best effort: None when the backend can't tell.
    #[serde(default)]
    pub disk_used_bytes: Option<u64>,
}
