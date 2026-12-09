//! # lab-libvirt: the KVM/libvirt backend for Testlab
//!
//! [`LibvirtProvider`] implements [`lab_core::Provider`] on top of libvirt through the
//! `virt` crate (system URI `qemu:///system`).
//!
//! ## Design
//!
//! * **Blocking API, async trait.** Every libvirt call runs on
//!   [`tokio::task::spawn_blocking`]. [`LibvirtProvider`] is `Clone` (backed by an `Arc`)
//!   and shares one `virConnect`; if libvirtd restarts, the next call notices the dead
//!   connection (`virConnectIsAlive`) and reconnects transparently.
//! * **Domain XML is generated here** ([`xml`] module: string templates, every value
//!   escaped), rather than by `virt-install`. One template per [`lab_core::OsFamily`]:
//!   * Windows: q35, UEFI + Secure Boot (+ SMM; `enrolled-keys` when the host ships a
//!     pre-enrolled VARS template), TPM 2.0 `tpm-crb` emulator, host-passthrough CPU,
//!     Hyper-V enlightenments, virtio disk (`cache=none`, `discard=unmap`) and NIC, VNC on
//!     127.0.0.1, virtio video, and guest-agent channel.
//!   * Linux: q35, UEFI without Secure Boot, virtio, guest-agent channel, VNC; with
//!     `gpu`: virtio-vga + `accel3d` and `egl-headless` GL with SPICE on 127.0.0.1.
//!   * ChromeOS Flex: the GPU Linux template, with a SATA system disk and a TPM 2.0
//!     emulator.
//!   * macOS: returns [`lab_core::LabError::Unsupported`] (macOS runs on the Tart node).
//!
//!   Testlab domains carry a `<testlab:machine xmlns:testlab="https://testlab.local/schema/1">`
//!   metadata element (OS, variant, base image, creation time, and the defining labd's
//!   instance id) plus `<title>`/`<description>`.
//! * **Disks** live in a per-machine directory `<machines_dir>/<domain name>/`:
//!   `disk0.qcow2` (a qcow2 *linked clone* via `qemu-img create -b <base> -F <fmt>`, or a
//!   blank sparse qcow2), `VARS.qcow2` (the UEFI NVRAM, see below), and `snapshots/` for
//!   external snapshots. Install media are attached as SATA CD-ROMs in order; a machine
//!   without a base image boots from the first one.
//! * **Firmware** is selected from QEMU firmware descriptors (`/usr/share/qemu/firmware`)
//!   rather than libvirt's automatic selection, because per-machine NVRAM is stored as
//!   qcow2.
//!
//! ## Snapshot strategy
//!
//! Internal snapshots of a UEFI domain with raw NVRAM are rejected by libvirt 12
//! (*"internal snapshots of a VM with pflash based firmware require QCOW2 nvram format"*),
//! and distros only ship raw VARS templates. At create time Testlab therefore converts the
//! VARS template to a per-machine **qcow2 NVRAM** (`qemu-img convert -O qcow2`) and names
//! the loader and NVRAM explicitly.
//!
//! **Testlab-created machines use internal snapshots** (`virDomainSnapshotCreateXML` with
//! no flags): single-file, atomic, memory state included when running, NVRAM included,
//! instant revert, and deletion needs no block-commit. Snapshot names are validated
//! (`[A-Za-z0-9._-]`), and revert retries with `REVERT_FORCE` only if libvirt marks the
//! revert as risky.
//!
//! **Fallback for imported domains** (e.g. a hand-made VM with raw NVRAM): an *external*
//! snapshot under `<machines_dir>/<domain>/snapshots/` (memory + disk overlays when
//! running; disk-only when stopped). External snapshots do not capture NVRAM, and libvirt
//! places revert overlays (`<disk>.<unix seconds>`) next to the original disk, so `revert`
//! retries across 1-second timestamp collisions.
//!
//! Neither snapshot kind captures swtpm (TPM) state; BitLocker-style TPM sealing across a
//! revert is not supported.
//!
//! ## Safety
//!
//! Multiple `labd` instances (e.g. production and dev) can share one libvirt host. Each
//! stamps its [`LibvirtConfig::instance_id`] into every domain it defines, and
//! [`guard::classify`] sorts every domain as *ours*, *foreign* (another instance's),
//! *legacy* (created by Testlab without an instance id), or *pre-existing*.
//!
//! [`lab_core::Provider::list`] returns every domain **except foreign ones**, allowing
//! pre-existing VMs to be imported and legacy domains to be claimed via
//! [`lab_core::Provider::claim`]. Every per-domain call checks [`guard::ensure_access`]
//! first: foreign domains are refused outright, unclaimed legacy domains are read-only,
//! and destruction is double-guarded by [`LibvirtConfig::name_prefix`] and instance id,
//! removing only regular files that resolve inside the machine's own directory (never
//! symlinks and never the recorded base image).
//!
//! ## Guest agent
//!
//! `exec`, `push_file`, and `pull_file` use `virDomainQemuAgentCommand` (QGA `guest-exec`
//! with `guest-exec-status` polling, and chunked base64 `guest-file-*` transfers). When
//! the guest agent is absent, errors include [`agent::AGENT_HINT`].

pub mod agent;
mod connection;
mod disk;
mod error;
pub mod firmware;
pub mod guard;
pub mod inspect;
mod lifecycle;
pub mod netcond;
pub mod plan;
mod provider;
mod qga;
pub mod secureboot;
mod snapshots;
mod state;
pub mod storage;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod xml;

use std::path::{Path, PathBuf};
use std::time::Duration;

pub use error::CONNECT_HINT;
pub use firmware::{Firmware, FirmwareSet};
pub use provider::LibvirtProvider;
pub use state::map_state;

/// Configuration for [`LibvirtProvider`].
#[derive(Debug, Clone)]
pub struct LibvirtConfig {
    /// Directory where per-machine folders (qcow2 overlays, NVRAM, external snapshots) live.
    pub machines_dir: PathBuf,
    /// libvirt network used when a [`lab_core::CreateSpec`] leaves `network` empty.
    pub default_network: String,
    /// Prefix of every domain Testlab creates; only domains with this prefix can be deleted.
    pub name_prefix: String,
    /// DRM render node for `egl-headless` GL (`None` lets libvirt choose).
    pub render_node: Option<String>,
    /// Maximum time `exec` waits for a guest command to finish.
    pub exec_timeout: Duration,
    /// Maximum time a graceful `stop` waits for the guest to power off.
    pub shutdown_timeout: Duration,
    /// Per-command guest-agent timeout.
    pub agent_timeout: Duration,
    /// This `labd` instance id (stored in its database). Stamped into every domain it
    /// defines; domains with another id are never listed or touched. Must not be empty.
    pub instance_id: String,
    /// Directory holding a Secure Boot VARS template with Microsoft's keys enrolled when the
    /// host's firmware package ships none ([`FirmwareSet::with_testlab_keys`]). When `None`,
    /// host templates are used as-is (Secure Boot in setup mode if unenrolled).
    pub secure_boot_keys_dir: Option<PathBuf>,
    /// Command prefix used to invoke `tc` for network shaping (program plus leading args).
    /// Defaults to `["tc"]`; `labd` needs `CAP_NET_ADMIN` to shape host tap devices.
    pub tc_command: Vec<String>,
}

impl LibvirtConfig {
    /// Defaults: network `"default"`, prefix `"tl-"`, render node `/dev/dri/renderD128` if
    /// present. `instance_id` is left empty and must be set before
    /// [`LibvirtProvider::connect`].
    pub fn new(machines_dir: impl Into<PathBuf>) -> Self {
        let rn = "/dev/dri/renderD128";
        Self {
            machines_dir: machines_dir.into(),
            default_network: "default".into(),
            name_prefix: "tl-".into(),
            render_node: Path::new(rn).exists().then(|| rn.to_owned()),
            exec_timeout: Duration::from_secs(600),
            shutdown_timeout: Duration::from_secs(180),
            agent_timeout: Duration::from_secs(30),
            instance_id: String::new(),
            secure_boot_keys_dir: None,
            tc_command: vec!["tc".into()],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults() {
        let c = LibvirtConfig::new("/srv/testlab/machines");
        assert_eq!(c.default_network, "default");
        assert_eq!(c.name_prefix, "tl-");
    }
}
