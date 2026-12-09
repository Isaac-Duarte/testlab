//! # lab-libvirt: the KVM/libvirt backend for Testlab
//!
//! [`LibvirtProvider`] implements [`lab_core::Provider`] on top of libvirt through the
//! `virt` crate (system URI `qemu:///system`).
//!
//! ## Design
//!
//! * **Blocking API, async trait.** Every libvirt call runs on
//!   [`tokio::task::spawn_blocking`]. The provider is `Clone` (an `Arc` inside) and keeps one
//!   shared `virConnect`; if libvirtd restarts, the next call notices the dead connection
//!   (`virConnectIsAlive`) and reconnects.
//! * **Domain XML is generated here** ([`xml`] module: string templates, every value
//!   escaped), not by virt-install. One template per [`OsFamily`]:
//!   * Windows: q35, UEFI + Secure Boot (+ SMM; `enrolled-keys` when the host ships a
//!     pre-enrolled VARS template), TPM 2.0 `tpm-crb` emulator, host-passthrough CPU,
//!     Hyper-V enlightenments, virtio disk (`cache=none`, `discard=unmap`) and NIC, VNC on
//!     127.0.0.1, virtio video, guest-agent channel. Mirrors `scripts/02-create-vm.sh`.
//!   * Linux: q35, UEFI without Secure Boot, virtio, guest-agent channel, VNC; with
//!     `gpu`: virtio-vga + `accel3d` and `egl-headless` GL with SPICE on 127.0.0.1
//!     (copied from the working `chromeos-flex` domain).
//!   * ChromeOS Flex: the GPU Linux template, with a SATA system disk and a TPM like the
//!     hand-built `chromeos-flex` domain.
//!   * macOS: [`LabError::Unsupported`] (macOS runs on the Tart node).
//!
//!   Testlab domains carry a `<testlab:machine xmlns:testlab="https://testlab.local/schema/1">`
//!   metadata element (OS, variant, base image, creation time, and the defining labd's
//!   instance id) plus `<title>`/`<description>`.
//! * **Disks** live in a per-machine directory `<machines_dir>/<domain name>/`:
//!   `disk0.qcow2` (a qcow2 *linked clone* via `qemu-img create -b <base> -F <fmt>`, or a
//!   blank sparse qcow2), `VARS.qcow2` (the UEFI NVRAM, see below), and `snapshots/` for
//!   the rare external snapshot. Install media are attached as SATA cdroms in order; a
//!   machine without a base image boots from the first one.
//! * **Firmware** is picked from the QEMU firmware descriptors (`/usr/share/qemu/firmware`)
//!   rather than by libvirt's auto-selection, because we store NVRAM as qcow2 (next point).
//!
//! ## Snapshot strategy
//!
//! Measured on the reference host (libvirt 12.10, QEMU 11.1, edk2-ovmf 202608):
//!
//! * Internal snapshots of a UEFI domain with the usual **raw** NVRAM are refused:
//!   *"internal snapshots of a VM with pflash based firmware require QCOW2 nvram format"*.
//!   libvirt also refuses to convert the raw template to qcow2 itself ("conversion of the
//!   nvram template to another target format is not supported"), and no distro ships qcow2
//!   descriptors.
//! * So at create time Testlab converts the VARS template to a per-machine
//!   **qcow2 NVRAM** (`qemu-img convert -O qcow2`) and names loader + NVRAM explicitly.
//!   With that, **internal snapshots work** for running and stopped domains, including
//!   Secure Boot + SMM + TPM (Windows template) and qcow2 linked clones, and revert works
//!   in both directions (running→stopped snapshot, stopped→running snapshot).
//!
//! **Testlab-created machines therefore use internal snapshots** (`virDomainSnapshotCreateXML`
//! with no flags): one file, atomic, memory state included when running, NVRAM included,
//! instant revert, and deletion needs no block-commit. Snapshots are named, validated
//! (`[A-Za-z0-9._-]`), and revert retries with `REVERT_FORCE` only if libvirt says the
//! revert is "risky".
//!
//! **Fallback for imported domains** (e.g. a hand-made VM with raw NVRAM): an *external*
//! snapshot, which libvirt 12 can also revert and delete. Running → memory + disk overlays
//! (`<memory snapshot='external'>`); stopped → disk-only. Files go to
//! `<machines_dir>/<domain>/snapshots/`. Caveat: external snapshots don't capture the
//! NVRAM, and libvirt puts revert overlays (`<disk>.<unix seconds>`) next to the original
//! disk; two reverts within one second collide, so `revert` waits a second and retries.
//!
//! Neither kind captures swtpm (TPM) state; BitLocker-style TPM sealing across a revert is
//! not supported.
//!
//! ## Safety
//!
//! Several labds can share one libvirt host (production + dev instances). Each has an
//! instance id ([`LibvirtConfig::instance_id`]) that is stamped into every domain it
//! defines, and every domain is classified ([`guard::classify`]) as *ours*, *foreign*
//! (another labd's), *legacy* (made by Testlab before instance ids) or *pre-existing*.
//!
//! [`Provider::list`] returns every domain **except foreign ones** (so pre-existing VMs can
//! be imported and legacy ones claimed, see [`Provider::claim`]). Every per-domain call
//! checks the class first ([`guard::ensure_access`]): foreign domains are refused
//! outright; unclaimed legacy domains can only be read; lifecycle / snapshot /
//! guest-agent / console calls work on our own and pre-existing domains. Destruction is
//! guarded twice: `delete` refuses domains whose name lacks
//! [`LibvirtConfig::name_prefix`] (before any libvirt call) and domains that don't carry
//! our instance id, and only deletes regular files that resolve inside the machine's own
//! directory (never symlinks, never the recorded base image, never anything else on the
//! host).
//!
//! ## Guest agent
//!
//! `exec`, `push_file` and `pull_file` use `virDomainQemuAgentCommand` (QGA `guest-exec` +
//! polling `guest-exec-status`; `guest-file-*` with base64 chunks, ported from
//! `scripts/vm-copy.py`). Without a running agent the error hint tells the user to
//! install the QEMU guest agent / virtio-win guest tools.

pub mod agent;
mod disk;
mod error;
pub mod firmware;
pub mod guard;
pub mod inspect;
pub mod netcond;
pub mod plan;
pub mod secureboot;
pub mod storage;
pub mod testing;
pub mod xml;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use lab_core::{
    ConsoleEndpoint, CreateSpec, DiscoveredMachine, ExecOutput, LabError, LabResult, MachineState,
    OsFamily, Ownership, Provider, ProviderKind, Resources, Snapshot,
};
use serde_json::Value;
use virt::connect::Connect;
use virt::domain::{
    Domain, DomainPausedReason, DomainState, DomainStateEnum, DomainStateReason,
    DomainStateReasonEnum,
};
use virt::enumutil::Enum;
use virt::error::ErrorNumber;
use virt::sys;

pub use error::CONNECT_HINT;
pub use firmware::{Firmware, FirmwareSet};

use crate::error::from_virt;
use crate::guard::{Access, DomainClass};
use crate::inspect::DomainFacts;

/// Configuration for [`LibvirtProvider`].
#[derive(Debug, Clone)]
pub struct LibvirtConfig {
    /// Where per-machine directories (qcow2 overlays, NVRAM, external snapshots) go.
    pub machines_dir: PathBuf,
    /// libvirt network used when a [`CreateSpec`] leaves `network` empty.
    pub default_network: String,
    /// Prefix of every domain Testlab creates; only these can be deleted.
    pub name_prefix: String,
    /// DRM render node for `egl-headless` GL (None = let libvirt choose).
    pub render_node: Option<String>,
    /// How long `exec` waits for a guest command to finish.
    pub exec_timeout: Duration,
    /// How long a graceful `stop` waits for the guest to power off.
    pub shutdown_timeout: Duration,
    /// Per-command guest-agent timeout.
    pub agent_timeout: Duration,
    /// This labd's instance id (stored in its database). Stamped into every domain it
    /// defines; domains with another id are never listed or touched. Must not be empty.
    pub instance_id: String,
    /// Where to keep a Secure Boot VARS template with Microsoft's keys enrolled when the
    /// host's firmware package has none ([`FirmwareSet::with_testlab_keys`]). None: use the
    /// host's templates as they are (no keys: Secure Boot in setup mode).
    pub secure_boot_keys_dir: Option<PathBuf>,
    /// How to run `tc` for slow networks (WP-15): the program and arguments put before
    /// tc's own. Default `["tc"]`; labd needs `CAP_NET_ADMIN` for it.
    pub tc_command: Vec<String>,
}

impl LibvirtConfig {
    /// Defaults: network "default", prefix "tl-", render node `/dev/dri/renderD128` if present.
    /// `instance_id` is left empty and must be set before [`LibvirtProvider::connect`].
    pub fn new(machines_dir: impl Into<PathBuf>) -> Self {
        let rn = "/dev/dri/renderD128";
        LibvirtConfig {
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

/// libvirt/KVM [`Provider`]. Cheap to clone; all clones share one connection.
#[derive(Clone)]
pub struct LibvirtProvider {
    inner: Arc<Inner>,
}

struct Inner {
    uri: String,
    cfg: LibvirtConfig,
    firmware: FirmwareSet,
    conn: Mutex<Option<Connect>>,
}

fn open(uri: &str) -> LabResult<Connect> {
    Connect::open(Some(uri)).map_err(|e| {
        LabError::backend(
            format!("could not connect to libvirt at {uri}: {}", e.message()),
            Some(CONNECT_HINT),
        )
    })
}

impl Inner {
    fn conn(&self) -> LabResult<Connect> {
        let mut slot = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(c) = slot.as_ref()
            && c.is_alive().unwrap_or(false)
        {
            return Ok(c.clone());
        }
        tracing::info!(uri = %self.uri, "(re)connecting to libvirt");
        let c = open(&self.uri)?;
        *slot = Some(c.clone());
        Ok(c)
    }

    fn machine_dir(&self, name: &str) -> PathBuf {
        guard::machine_dir(&self.cfg.machines_dir, name)
    }
}

fn lookup(conn: &Connect, name: &str) -> LabResult<Domain> {
    conn.lookup_domain_by_name(name).map_err(|e| {
        if e.code() == Enum::Known(ErrorNumber::NoDomain) {
            LabError::not_found(format!("machine '{name}'"))
        } else {
            from_virt(e, &format!("look up '{name}'"))
        }
    })
}

fn facts(dom: &Domain, flags: sys::virDomainXMLFlags, name: &str) -> LabResult<DomainFacts> {
    let xml = dom
        .xml_desc(flags)
        .map_err(|e| from_virt(e, &format!("read the definition of '{name}'")))?;
    inspect::parse_domain(&xml)
}

fn class_of(inner: &Inner, dom: &Domain, name: &str) -> LabResult<DomainClass> {
    let f = facts(dom, 0, name)?;
    Ok(guard::classify(
        name,
        f.testlab.as_ref(),
        &inner.cfg.name_prefix,
        &inner.cfg.instance_id,
    ))
}

/// Look up `name` and check that this labd may `access` it ([`guard::ensure_access`]).
/// For [`Access::Destroy`] the name-prefix guard runs first, before any libvirt call.
fn lookup_for(inner: &Inner, conn: &Connect, name: &str, access: Access) -> LabResult<Domain> {
    if access == Access::Destroy {
        guard::ensure_managed(name, &inner.cfg.name_prefix)?;
    }
    let dom = lookup(conn, name)?;
    guard::ensure_access(name, &class_of(inner, &dom, name)?, access)?;
    Ok(dom)
}

/// Write this labd's instance id into the domain's Testlab metadata (keeping the other
/// attributes), in the persistent definition and, if running, the live one.
fn stamp(inner: &Inner, dom: &Domain, name: &str) -> LabResult<()> {
    let f = facts(dom, sys::VIR_DOMAIN_XML_INACTIVE, name)?;
    let existing = f
        .testlab
        .as_ref()
        .map(|t| t.attributes.clone())
        .unwrap_or_default();
    let element = xml::render_claim_element(&existing, &f.os_hint(), &inner.cfg.instance_id);
    let mut flags = sys::VIR_DOMAIN_AFFECT_CONFIG;
    if is_active(dom, name)? {
        flags |= sys::VIR_DOMAIN_AFFECT_LIVE;
    }
    dom.set_metadata(
        sys::VIR_DOMAIN_METADATA_ELEMENT as i32,
        Some(&element),
        Some(xml::TESTLAB_KEY),
        Some(xml::TESTLAB_NS),
        flags,
    )
    .map_err(|e| from_virt(e, &format!("mark '{name}' as this labd's machine")))
}

fn is_active(dom: &Domain, name: &str) -> LabResult<bool> {
    dom.is_active()
        .map_err(|e| from_virt(e, &format!("check whether '{name}' is running")))
}

fn not_running(name: &str) -> LabError {
    LabError::invalid(
        format!("'{name}' is not running"),
        Some("Start the machine first."),
    )
}

/// `(capacity, allocation)` of one disk, via `virDomainGetBlockInfo`: the guest-visible
/// size, and the host bytes its top image takes (for a linked clone: the overlay only).
/// (`virt` 0.5's `Domain::block_info` ignores errors, so we call the C API directly.)
fn block_info(dom: &Domain, target: &str) -> Option<(u64, u64)> {
    let c = std::ffi::CString::new(target).ok()?;
    let mut info = std::mem::MaybeUninit::<sys::virDomainBlockInfo>::zeroed();
    // SAFETY: `dom` keeps the domain pointer alive for this call; `info` is a plain C
    // struct we own, zero-initialised, written by libvirt only on success.
    let rc = unsafe { sys::virDomainGetBlockInfo(dom.as_ptr(), c.as_ptr(), info.as_mut_ptr(), 0) };
    if rc < 0 {
        return None;
    }
    // SAFETY: zero-initialised POD, filled in by libvirt on success.
    let info = unsafe { info.assume_init() };
    Some((info.capacity, info.allocation))
}

/// Map a libvirt state (+ reason) to the UI state.
pub fn map_state(state: DomainStateEnum, reason: DomainStateReasonEnum) -> MachineState {
    match state {
        Enum::Known(DomainState::Running) | Enum::Known(DomainState::Blocked) => {
            MachineState::Running
        }
        Enum::Known(DomainState::Paused) => match reason {
            Enum::Known(DomainStateReason::Paused(Enum::Known(DomainPausedReason::StartingUp))) => {
                MachineState::Starting
            }
            Enum::Known(DomainStateReason::Paused(Enum::Known(
                DomainPausedReason::ShuttingDown,
            ))) => MachineState::Stopping,
            _ => MachineState::Paused,
        },
        Enum::Known(DomainState::PMSuspended) => MachineState::Paused,
        Enum::Known(DomainState::Shutdown) => MachineState::Stopping,
        Enum::Known(DomainState::Shutoff) => MachineState::Stopped,
        Enum::Known(DomainState::Crashed) => MachineState::Error,
        Enum::Known(DomainState::NoState) | Enum::Unknown(_) => MachineState::Unknown,
    }
}

fn domain_state(dom: &Domain, name: &str) -> LabResult<MachineState> {
    let (s, r) = dom
        .state()
        .map_err(|e| from_virt(e, &format!("read the state of '{name}'")))?;
    Ok(map_state(s, r))
}

/// Best guest IP: guest agent first, then DHCP leases, then the ARP table.
fn guest_ip(dom: &Domain) -> Option<String> {
    if !dom.is_active().unwrap_or(false) {
        return None;
    }
    for src in [
        sys::VIR_DOMAIN_INTERFACE_ADDRESSES_SRC_AGENT,
        sys::VIR_DOMAIN_INTERFACE_ADDRESSES_SRC_LEASE,
        sys::VIR_DOMAIN_INTERFACE_ADDRESSES_SRC_ARP,
    ] {
        match dom.interface_addresses(src, 0) {
            Ok(ifaces) => {
                let ip = inspect::pick_ip(
                    ifaces
                        .iter()
                        .filter(|i| i.name != "lo")
                        .flat_map(|i| i.addrs.iter().map(|a| a.addr.as_str())),
                );
                if ip.is_some() {
                    return ip;
                }
            }
            Err(e) => tracing::debug!(source = src, "interface addresses: {}", e.message()),
        }
    }
    None
}

/// Guest-agent transport over `virDomainQemuAgentCommand`.
struct DomainAgent<'a> {
    dom: &'a Domain,
    timeout_secs: i32,
}

impl agent::AgentTransport for DomainAgent<'_> {
    fn call(&self, execute: &str, arguments: Option<Value>) -> LabResult<Value> {
        let cmd = agent::command_json(execute, arguments);
        let reply = self
            .dom
            .qemu_agent_command(&cmd, self.timeout_secs, 0)
            .map_err(|e| {
                // libvirt reports "agent not configured" as OperationInvalid and
                // "not connected" as AgentUnresponsive; both mean "no agent".
                let m = e.message().to_owned();
                if m.contains("guest agent is not") || m.contains("agent is not connected") {
                    LabError::backend(
                        format!("the QEMU guest agent is not running in this VM ({m})"),
                        Some(agent::AGENT_HINT),
                    )
                } else {
                    from_virt(e, &format!("run {execute} in the guest"))
                }
            })?;
        agent::parse_reply(execute, &reply)
    }
}

fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn random_password() -> String {
    // VNC passwords are limited to 8 characters.
    uuid::Uuid::new_v4().simple().to_string()[..8].to_owned()
}

impl LibvirtProvider {
    /// Connect to `uri` (e.g. `qemu:///system`) and detect UEFI firmware.
    pub async fn connect(uri: &str, cfg: LibvirtConfig) -> LabResult<Self> {
        if cfg.name_prefix.is_empty() {
            return Err(LabError::invalid(
                "name_prefix must not be empty",
                Some("Set a prefix such as 'tl-' so Testlab can tell its machines apart."),
            ));
        }
        if cfg.instance_id.trim().is_empty() {
            return Err(LabError::invalid(
                "instance_id must not be empty",
                Some("labd passes the instance id stored in its database; set one in tests."),
            ));
        }
        if !cfg.machines_dir.is_absolute() || cfg.machines_dir.parent().is_none() {
            return Err(LabError::invalid(
                format!(
                    "machines_dir must be an absolute directory, got {}",
                    cfg.machines_dir.display()
                ),
                Some("Use something like /srv/testlab/machines."),
            ));
        }
        let uri = uri.to_owned();
        tokio::task::spawn_blocking(move || {
            // Don't let libvirt print every error to stderr; we report them ourselves.
            virt::error::clear_error_callback();
            std::fs::create_dir_all(&cfg.machines_dir).map_err(|e| {
                LabError::backend(
                    format!("can't create {}: {e}", cfg.machines_dir.display()),
                    Some("Create the machines directory and make it writable by labd."),
                )
            })?;
            let conn = open(&uri)?;
            let mut firmware = FirmwareSet::detect();
            if let Some(dir) = &cfg.secure_boot_keys_dir {
                let (fw, err) = firmware.with_testlab_keys(dir);
                firmware = fw;
                if let Some(e) = err {
                    tracing::warn!(
                        error = %e,
                        "couldn't make a Secure Boot template with Microsoft's keys; new Windows machines boot in Secure Boot setup mode"
                    );
                }
            }
            if let Some(s) = &firmware.secure {
                tracing::info!(
                    vars = %s.vars_template.display(),
                    microsoft_keys = s.enrolled_keys,
                    made_by_testlab = s.generated_keys,
                    "Secure Boot firmware"
                );
            }
            if firmware.uefi.is_none() || firmware.secure.is_none() {
                tracing::warn!(
                    ?firmware,
                    "UEFI firmware incomplete; some templates will fail"
                );
            }
            Ok(LibvirtProvider {
                inner: Arc::new(Inner {
                    uri,
                    cfg,
                    firmware,
                    conn: Mutex::new(Some(conn)),
                }),
            })
        })
        .await
        .map_err(join_err)?
    }

    pub fn config(&self) -> &LibvirtConfig {
        &self.inner.cfg
    }

    pub fn firmware(&self) -> &FirmwareSet {
        &self.inner.firmware
    }

    /// Press keys on a running machine's virtual keyboard (Linux evdev key codes, e.g.
    /// 28 = Enter, 57 = Space). Used to get past "Press any key to boot from CD" prompts.
    /// Only for this labd's own domains (name prefix and instance id).
    pub async fn send_key(&self, name: &str, keycodes: &[u32]) -> LabResult<()> {
        let mut codes = keycodes.to_vec();
        self.on_running(name, Access::Destroy, move |_, dom| {
            dom.send_key(
                sys::VIR_KEYCODE_SET_LINUX,
                50,
                codes.as_mut_ptr(),
                codes.len() as i32,
                0,
            )
            .map_err(|e| from_virt(e, "press a key in the machine"))
        })
        .await
    }

    /// Where the per-machine directory (disk, NVRAM) of domain `name` lives.
    pub fn machine_dir(&self, name: &str) -> PathBuf {
        self.inner.machine_dir(name)
    }

    async fn blocking<T, F>(&self, f: F) -> LabResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Inner, &Connect) -> LabResult<T> + Send + 'static,
    {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let conn = inner.conn()?;
            f(&inner, &conn)
        })
        .await
        .map_err(join_err)?
    }

    /// Run `f` on a running domain (looked up by name, checked for `access`).
    async fn on_running<T, F>(&self, name: &str, access: Access, f: F) -> LabResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Inner, &Domain) -> LabResult<T> + Send + 'static,
    {
        let name = name.to_owned();
        self.blocking(move |inner, conn| {
            let dom = lookup_for(inner, conn, &name, access)?;
            if !is_active(&dom, &name)? {
                return Err(not_running(&name));
            }
            f(inner, &dom)
        })
        .await
    }
}

/// Define [`netcond::ISOLATED_FILTER`] unless libvirt already has it exactly so.
fn ensure_isolated_filter(conn: &Connect) -> LabResult<()> {
    let want = netcond::isolated_filter_xml();
    let existing = conn
        .list_all_nw_filters(0)
        .map_err(|e| from_virt(e, "list the network filters"))?
        .into_iter()
        .find(|f| f.name().ok().as_deref() == Some(netcond::ISOLATED_FILTER));
    if let Some(f) = existing {
        // Same rules (libvirt adds a <uuid> and reformats): nothing to do.
        let have = f.xml_desc(0).unwrap_or_default();
        let norm = |x: &str| -> String {
            x.lines()
                .map(str::trim)
                .filter(|l| !l.starts_with("<uuid>") && !l.starts_with("<!--"))
                .collect::<Vec<_>>()
                .join("")
                .replace('"', "'")
        };
        if norm(&have) == norm(&want) {
            return Ok(());
        }
    }
    let c = std::ffi::CString::new(want)
        .map_err(|_| LabError::backend("the network filter has a NUL byte", None))?;
    // SAFETY: the connection pointer is valid for this call; libvirt copies the XML. The
    // returned filter object is freed right away (dropping the wrapper unrefs it).
    let ptr = unsafe { sys::virNWFilterDefineXML(conn.as_ptr(), c.as_ptr()) };
    if ptr.is_null() {
        let e = virt::error::Error::last_error();
        return Err(LabError::backend(
            format!(
                "couldn't define the network filter {}: {}",
                netcond::ISOLATED_FILTER,
                e.message()
            ),
            Some("Isolated machines need libvirt's network filter driver (nwfilter) on the host."),
        ));
    }
    // SAFETY: `ptr` is a new reference returned by libvirt; the wrapper frees it on drop.
    drop(unsafe { virt::nwfilter::NWFilter::from_ptr(ptr) });
    Ok(())
}

/// See [`Provider::apply_network`] and [`netcond`].
fn apply_network_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
    plan: &lab_core::NetworkPlan,
) -> LabResult<lab_core::NicInfo> {
    let dom = lookup_for(inner, conn, name, Access::Use)?;
    if class_of(inner, &dom, name)? != DomainClass::Ours {
        return Err(LabError::forbidden(
            format!("'{name}' wasn't created by this Testlab, so its network is left alone"),
            None,
        ));
    }
    let read = |flags| {
        dom.xml_desc(flags)
            .map_err(|e| from_virt(e, &format!("read the definition of '{name}'")))
    };
    let inactive = read(sys::VIR_DOMAIN_XML_INACTIVE)?;
    let active = is_active(&dom, name)?;
    let config_nic = netcond::nics(&inactive)?
        .into_iter()
        .next()
        .ok_or_else(|| LabError::invalid(format!("'{name}' has no network card"), None))?;
    if plan.isolate_peers.is_some() {
        ensure_isolated_filter(conn)?;
    }
    let peers = plan.isolate_peers.as_deref();
    let update = |xml: &str, flags: u32, what: &str| {
        dom.update_device_flags(xml, flags)
            .map_err(|e| from_virt(e, &format!("change the network of '{name}' ({what})")))
    };
    // The definition first, so the next start has it; then the running machine.
    let new_config = netcond::rewrite_interface(&config_nic.xml, plan.link_up, peers)?;
    if new_config != config_nic.xml {
        update(&new_config, sys::VIR_DOMAIN_AFFECT_CONFIG, "definition")?;
    }
    let mut info = lab_core::NicInfo {
        mac: config_nic.mac.clone(),
        tap: None,
    };
    if !active {
        return Ok(info);
    }
    let live = netcond::nics(&read(0)?)?
        .into_iter()
        .next()
        .ok_or_else(|| LabError::invalid(format!("'{name}' has no network card"), None))?;
    let new_live = netcond::rewrite_interface(&live.xml, plan.link_up, peers)?;
    if new_live != live.xml {
        update(&new_live, sys::VIR_DOMAIN_AFFECT_LIVE, "running machine")?;
    }
    info.mac = live.mac.clone().or(info.mac);
    if let Some(tap) = live.tap {
        // Nothing to shape: only clear when something is there (a fresh tap after a boot
        // has nothing, and reading needs no privilege).
        let clear_needed = plan.shaping.is_some()
            || netcond::show_qdiscs(&inner.cfg.tc_command, &tap)
                .map(|q| netcond::has_shaping(&q))
                .unwrap_or(true);
        if clear_needed {
            let cmds = netcond::tc_commands(&tap, plan.shaping.as_ref())?;
            netcond::run_tc(&inner.cfg.tc_command, &cmds)?;
        }
        info.tap = Some(tap);
    } else if plan.shaping.is_some() {
        return Err(LabError::backend(
            format!("'{name}' has no host network device to slow down"),
            None,
        ));
    }
    Ok(info)
}

fn join_err(e: tokio::task::JoinError) -> LabError {
    LabError::backend(format!("libvirt worker thread failed: {e}"), None)
}

fn create_blocking(inner: &Inner, conn: &Connect, spec: &CreateSpec) -> LabResult<String> {
    let cfg = &inner.cfg;
    let name = &spec.backend_name;
    guard::validate_new_name(name, &cfg.name_prefix)?;
    if spec.os == OsFamily::MacOs {
        return Err(plan::macos_unsupported());
    }
    if conn.lookup_domain_by_name(name).is_ok() {
        return Err(LabError::invalid(
            format!("a machine called '{name}' already exists"),
            Some("Pick another name."),
        ));
    }

    let network = if spec.network.trim().is_empty() {
        cfg.default_network.clone()
    } else {
        spec.network.clone()
    };
    match conn.lookup_network_by_name(&network) {
        Ok(n) if n.is_active().unwrap_or(false) => {}
        Ok(_) => {
            return Err(LabError::invalid(
                format!("the libvirt network '{network}' is not running"),
                Some(&format!(
                    "Start it on the host: `virsh -c qemu:///system net-start {network}` \
                     (and `net-autostart {network}` so it survives reboots)."
                )),
            ));
        }
        Err(_) => {
            return Err(LabError::invalid(
                format!("there is no libvirt network called '{network}'"),
                Some("Pick an existing network (`virsh -c qemu:///system net-list --all`)."),
            ));
        }
    }

    let existing_file = |p: &str, what: &str| -> LabResult<PathBuf> {
        let path = Path::new(p);
        match path.canonicalize() {
            Ok(c) if c.is_file() => Ok(c),
            _ => Err(LabError::invalid(
                format!("{what} {p} does not exist on the host"),
                Some("Download it again from the Images page, or pick another one."),
            )),
        }
    };
    let base = spec
        .base_image
        .as_deref()
        .map(|b| existing_file(b, "base image"))
        .transpose()?;
    let media = spec
        .install_media
        .iter()
        .map(|m| existing_file(m, "install medium"))
        .collect::<LabResult<Vec<_>>>()?;

    let mdir = inner.machine_dir(name);
    let p = plan::plan(plan::PlanInputs {
        spec,
        network,
        firmware: &inner.firmware,
        machine_dir: &mdir,
        render_node: cfg.render_node.clone(),
        created: now_rfc3339(),
        uuid: uuid::Uuid::new_v4(),
        console_password: random_password(),
        base_image: base.clone(),
        install_media: media,
        instance: cfg.instance_id.clone(),
    })?;
    // A base inside machines_dir would be another machine's disk, which `delete` of that
    // machine would remove and break this clone. Golden images must live elsewhere.
    let machines_root = cfg
        .machines_dir
        .canonicalize()
        .unwrap_or_else(|_| cfg.machines_dir.clone());
    if let Some(b) = &base
        && b.starts_with(&machines_root)
    {
        return Err(LabError::invalid(
            "the base image can't be inside the machines directory",
            Some("Use a golden image from the images folder, not another machine's disk."),
        ));
    }

    std::fs::create_dir_all(&cfg.machines_dir).map_err(|e| {
        LabError::backend(
            format!("can't create {}: {e}", cfg.machines_dir.display()),
            Some("Make the machines directory writable by labd."),
        )
    })?;
    if let Err(e) = std::fs::create_dir(&mdir) {
        return Err(if e.kind() == std::io::ErrorKind::AlreadyExists {
            LabError::invalid(
                format!(
                    "leftover files from an earlier machine exist in {}",
                    mdir.display()
                ),
                Some("Ask an admin to remove that folder, or pick another name."),
            )
        } else {
            LabError::backend(format!("can't create {}: {e}", mdir.display()), None)
        });
    }

    let build = || -> LabResult<()> {
        match &base {
            Some(b) => {
                let info = disk::info(b)?;
                let want = spec.resources.disk_gib.saturating_mul(1 << 30);
                let grow = (want > info.virtual_size).then_some(want);
                disk::create_overlay(b, &info.format, &p.disk_path, grow)?;
            }
            None => disk::create_blank(&p.disk_path, spec.resources.disk_gib)?,
        }
        disk::convert_to_qcow2(
            &p.firmware.vars_template,
            &p.firmware.vars_format,
            &p.nvram_path,
        )?;
        let xml = xml::render_domain(&p);
        tracing::debug!(%name, "defining domain:\n{xml}");
        conn.define_domain_xml_flags(&xml, sys::VIR_DOMAIN_DEFINE_VALIDATE)
            .map_err(|e| from_virt(e, &format!("define '{name}'")))?;
        Ok(())
    };
    if let Err(e) = build() {
        // Roll back only what we just created inside the fresh machine directory.
        for f in [&p.disk_path, &p.nvram_path] {
            let _ = std::fs::remove_file(f);
        }
        let _ = std::fs::remove_dir(&mdir);
        return Err(e);
    }
    tracing::info!(%name, os = ?spec.os, "created machine");
    Ok(name.clone())
}

fn delete_blocking(inner: &Inner, conn: &Connect, name: &str, keep_tpm: bool) -> LabResult<()> {
    let dom = lookup_for(inner, conn, name, Access::Destroy)?;
    let mdir = inner.machine_dir(name);

    // Collect every file the domain references (live + persistent XML + snapshots).
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut protected: Vec<PathBuf> = Vec::new();
    for flags in [0, sys::VIR_DOMAIN_XML_INACTIVE] {
        let f = facts(&dom, flags, name)?;
        for d in f.disks.iter().filter(|d| d.device == "disk") {
            candidates.extend(d.source.iter().cloned());
            candidates.extend(d.backing.iter().cloned());
        }
        candidates.extend(f.nvram.iter().cloned());
        if let Some(b) = f.testlab.as_ref().and_then(|t| t.base.clone()) {
            protected.push(PathBuf::from(b));
        }
    }
    if let Ok(snaps) = dom.list_all_snapshots(0) {
        for s in snaps {
            if let Ok(x) = s.xml_desc(0)
                && let Ok(sf) = inspect::parse_snapshot(&x)
            {
                candidates.extend(sf.files);
            }
        }
    }

    if is_active(&dom, name)? {
        dom.destroy()
            .map_err(|e| from_virt(e, &format!("power off '{name}'")))?;
    }
    let flags = sys::VIR_DOMAIN_UNDEFINE_MANAGED_SAVE
        | sys::VIR_DOMAIN_UNDEFINE_SNAPSHOTS_METADATA
        | sys::VIR_DOMAIN_UNDEFINE_CHECKPOINTS_METADATA
        | sys::VIR_DOMAIN_UNDEFINE_NVRAM
        // An archived machine keeps its TPM state on this host (BitLocker, Windows Hello
        // keys), so it comes back exactly as it was; see `storage::discard_blocking`.
        | if keep_tpm {
            sys::VIR_DOMAIN_UNDEFINE_KEEP_TPM
        } else {
            sys::VIR_DOMAIN_UNDEFINE_TPM
        };
    dom.undefine_flags(flags)
        .map_err(|e| from_virt(e, &format!("remove '{name}'")))?;

    for f in guard::deletable_files(&candidates, &mdir, &protected) {
        match std::fs::remove_file(&f) {
            Ok(()) => tracing::info!(file = %f.display(), "deleted"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(LabError::backend(
                    format!(
                        "machine removed, but {} could not be deleted: {e}",
                        f.display()
                    ),
                    Some("Ask an admin to delete the file manually."),
                ));
            }
        }
    }
    let _ = std::fs::remove_dir(mdir.join("snapshots"));
    if mdir.exists()
        && let Err(e) = std::fs::remove_dir(&mdir)
    {
        tracing::warn!(dir = %mdir.display(), "machine directory not empty after delete: {e}");
    }
    tracing::info!(%name, "deleted machine");
    Ok(())
}

fn snapshot_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
    snap: &str,
    description: &str,
) -> LabResult<()> {
    guard::validate_snapshot_name(snap)?;
    let dom = lookup_for(inner, conn, name, Access::Use)?;
    if Domain::lookup_snapshot_by_name(&dom, snap, 0).is_ok() {
        return Err(LabError::invalid(
            format!("'{name}' already has a snapshot called '{snap}'"),
            Some("Pick another name, or delete the old snapshot first."),
        ));
    }
    let active = is_active(&dom, name)?;
    let f = facts(&dom, 0, name)?;
    let what = format!("snapshot '{name}'");
    if f.supports_internal_snapshots() {
        let xml = xml::render_internal_snapshot(snap, description);
        dom.create_snapshot_xml(&xml, 0)
            .map_err(|e| from_virt(e, &what))?;
        return Ok(());
    }
    // External fallback (imported domains with raw NVRAM / non-qcow2 disks).
    let dir = inner.machine_dir(name).join("snapshots");
    std::fs::create_dir_all(&dir)
        .map_err(|e| LabError::backend(format!("can't create {}: {e}", dir.display()), None))?;
    let disks: Vec<xml::ExternalDisk> = f
        .disks
        .iter()
        .filter(|d| !d.target.is_empty())
        .map(|d| {
            if d.device == "disk" && !d.readonly && d.source.is_some() {
                xml::ExternalDisk::Overlay {
                    target: d.target.clone(),
                    file: dir.join(format!("{snap}-{}.qcow2", d.target)),
                }
            } else {
                xml::ExternalDisk::Skip {
                    target: d.target.clone(),
                }
            }
        })
        .collect();
    let mem = dir.join(format!("{snap}.mem"));
    let xml = xml::render_external_snapshot(snap, description, active.then_some(&*mem), &disks);
    let mut flags = sys::VIR_DOMAIN_SNAPSHOT_CREATE_ATOMIC;
    if !active {
        flags |= sys::VIR_DOMAIN_SNAPSHOT_CREATE_DISK_ONLY;
    }
    dom.create_snapshot_xml(&xml, flags)
        .map_err(|e| from_virt(e, &what))?;
    Ok(())
}

#[async_trait]
impl Provider for LibvirtProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Libvirt
    }

    async fn list(&self) -> LabResult<Vec<DiscoveredMachine>> {
        self.blocking(|inner, conn| {
            let doms = conn
                .list_all_domains(0)
                .map_err(|e| from_virt(e, "list machines"))?;
            let mut out = Vec::with_capacity(doms.len());
            for dom in doms {
                let Ok(name) = dom.name() else { continue };
                let f = match facts(&dom, 0, &name) {
                    Ok(f) => f,
                    Err(e) => {
                        tracing::warn!(%name, "skipping domain: {e}");
                        continue;
                    }
                };
                let ownership = match guard::classify(
                    &name,
                    f.testlab.as_ref(),
                    &inner.cfg.name_prefix,
                    &inner.cfg.instance_id,
                ) {
                    DomainClass::Ours => Ownership::Ours,
                    DomainClass::Legacy => Ownership::Legacy,
                    DomainClass::PreExisting => Ownership::Unmanaged,
                    // Another labd's machine: not ours to show, adopt or touch.
                    DomainClass::Foreign { .. } => continue,
                };
                let state = domain_state(&dom, &name).unwrap_or(MachineState::Unknown);
                let blocks: Vec<(u64, u64)> = f
                    .disks
                    .iter()
                    .filter(|d| d.device == "disk")
                    .filter_map(|d| block_info(&dom, &d.target))
                    .collect();
                let disk_bytes: u64 = blocks.iter().map(|b| b.0).sum();
                let used: u64 = blocks.iter().map(|b| b.1).sum();
                out.push(DiscoveredMachine {
                    state,
                    resources: Resources {
                        vcpus: f.vcpus,
                        memory_mib: f.memory_mib,
                        disk_gib: disk_bytes.div_ceil(1 << 30),
                    },
                    os_hint: Some(f.os_hint()),
                    managed: ownership != Ownership::Unmanaged,
                    ownership,
                    disk_used_bytes: (!blocks.is_empty()).then_some(used),
                    backend_ref: name,
                });
            }
            out.sort_by(|a, b| a.backend_ref.cmp(&b.backend_ref));
            Ok(out)
        })
        .await
    }

    async fn state(&self, backend_ref: &str) -> LabResult<MachineState> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| {
            domain_state(&lookup_for(inner, conn, &name, Access::Read)?, &name)
        })
        .await
    }

    async fn create(&self, spec: &CreateSpec) -> LabResult<String> {
        let spec = spec.clone();
        self.blocking(move |inner, conn| create_blocking(inner, conn, &spec))
            .await
    }

    async fn start(&self, backend_ref: &str) -> LabResult<()> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| {
            let dom = lookup_for(inner, conn, &name, Access::Use)?;
            if is_active(&dom, &name)? {
                return Ok(());
            }
            dom.create().map(|_| ()).map_err(|e| {
                let m = e.message().to_owned();
                if m.contains("Cannot allocate memory") || m.contains("cannot set up guest memory")
                {
                    LabError::Capacity {
                        message: format!("not enough free memory to start '{name}'"),
                        hint: Some("Stop another machine or pick a smaller size.".into()),
                    }
                } else {
                    from_virt(e, &format!("start '{name}'"))
                }
            })
        })
        .await
    }

    async fn stop(&self, backend_ref: &str, force: bool) -> LabResult<()> {
        let name = backend_ref.to_owned();
        let requested = self
            .blocking({
                let name = name.clone();
                move |inner, conn| {
                    let dom = lookup_for(inner, conn, &name, Access::Use)?;
                    if !is_active(&dom, &name)? {
                        return Ok(false);
                    }
                    if force {
                        dom.destroy()
                            .map_err(|e| from_virt(e, &format!("power off '{name}'")))?;
                        return Ok(false);
                    }
                    dom.shutdown()
                        .map_err(|e| from_virt(e, &format!("shut down '{name}'")))?;
                    Ok(true)
                }
            })
            .await?;
        if !requested {
            return Ok(());
        }
        let deadline = tokio::time::Instant::now() + self.inner.cfg.shutdown_timeout;
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let n = name.clone();
            let active = self
                .blocking(move |_, conn| is_active(&lookup(conn, &n)?, &n))
                .await?;
            if !active {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(LabError::backend(
                    format!(
                        "'{name}' did not shut down within {}s",
                        self.inner.cfg.shutdown_timeout.as_secs()
                    ),
                    Some(
                        "The guest ignored the shutdown request (it may be busy, or have no \
                         ACPI/agent support). Use Force stop to power it off.",
                    ),
                ));
            }
        }
    }

    async fn reboot(&self, backend_ref: &str) -> LabResult<()> {
        let name = backend_ref.to_owned();
        self.on_running(backend_ref, Access::Use, move |_, dom| {
            dom.reboot(0)
                .map_err(|e| from_virt(e, &format!("reboot '{name}'")))
        })
        .await
    }

    async fn delete(&self, backend_ref: &str) -> LabResult<()> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| delete_blocking(inner, conn, &name, false))
            .await
    }

    async fn snapshots(&self, backend_ref: &str) -> LabResult<Vec<Snapshot>> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| {
            let dom = lookup_for(inner, conn, &name, Access::Read)?;
            let snaps = dom
                .list_all_snapshots(0)
                .map_err(|e| from_virt(e, &format!("list snapshots of '{name}'")))?;
            let mut out = Vec::with_capacity(snaps.len());
            for s in snaps {
                let xml = s
                    .xml_desc(0)
                    .map_err(|e| from_virt(e, &format!("read a snapshot of '{name}'")))?;
                let f = inspect::parse_snapshot(&xml)?;
                // External snapshots have their own files; internal ones live inside the
                // qcow2 and libvirt can't say how big they are.
                let size_bytes = (!f.files.is_empty()).then(|| {
                    f.files
                        .iter()
                        .filter_map(|p| std::fs::metadata(p).ok())
                        .map(|m| m.len())
                        .sum()
                });
                out.push(Snapshot {
                    created_by: None,
                    size_bytes,
                    is_current: s.is_current(0).unwrap_or(false),
                    name: f.name,
                    description: f.description,
                    created_at: time::OffsetDateTime::from_unix_timestamp(f.creation_time)
                        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH),
                });
            }
            out.sort_by_key(|s| s.created_at);
            Ok(out)
        })
        .await
    }

    async fn snapshot(&self, backend_ref: &str, name: &str, description: &str) -> LabResult<()> {
        let (dom, snap, desc) = (
            backend_ref.to_owned(),
            name.to_owned(),
            description.to_owned(),
        );
        self.blocking(move |inner, conn| snapshot_blocking(inner, conn, &dom, &snap, &desc))
            .await
    }

    async fn revert(&self, backend_ref: &str, name: &str) -> LabResult<()> {
        let (dname, snap) = (backend_ref.to_owned(), name.to_owned());
        self.blocking(move |inner, conn| {
            let dom = lookup_for(inner, conn, &dname, Access::Use)?;
            let s = find_snapshot(&dom, &dname, &snap)?;
            let what = format!("revert '{dname}' to '{snap}'");
            let mut flags = 0;
            let mut collisions = 0;
            loop {
                match s.revert(flags) {
                    Ok(()) => break,
                    Err(e)
                        if flags == 0
                            && e.code() == Enum::Known(ErrorNumber::SnapshotRevertRisky) =>
                    {
                        tracing::warn!(%dname, %snap, "risky revert, forcing: {}", e.message());
                        flags = sys::VIR_DOMAIN_SNAPSHOT_REVERT_FORCE;
                    }
                    // Reverting to an external snapshot creates `<disk>.<unix seconds>`
                    // overlays; two reverts within one second collide. Wait and retry.
                    Err(e)
                        if collisions < 3
                            && e.message().contains("external snapshot file")
                            && e.message().contains("already exists") =>
                    {
                        collisions += 1;
                        std::thread::sleep(Duration::from_millis(1100));
                    }
                    Err(e) => return Err(from_virt(e, &what)),
                }
            }
            // A snapshot taken before this labd claimed the machine brings back a
            // definition without our instance id: stamp it again.
            if class_of(inner, &dom, &dname)? == DomainClass::Legacy {
                stamp(inner, &dom, &dname)?;
            }
            Ok(())
        })
        .await
    }

    async fn delete_snapshot(&self, backend_ref: &str, name: &str) -> LabResult<()> {
        let (dname, snap) = (backend_ref.to_owned(), name.to_owned());
        self.blocking(move |inner, conn| {
            let dom = lookup_for(inner, conn, &dname, Access::Use)?;
            find_snapshot(&dom, &dname, &snap)?
                .delete(0)
                .map_err(|e| from_virt(e, &format!("delete snapshot '{snap}' of '{dname}'")))
        })
        .await
    }

    async fn consoles(&self, backend_ref: &str) -> LabResult<Vec<ConsoleEndpoint>> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| {
            let dom = lookup_for(inner, conn, &name, Access::Use)?;
            if !is_active(&dom, &name)? {
                return Ok(vec![]);
            }
            let f = facts(&dom, sys::VIR_DOMAIN_XML_SECURE, &name)?;
            let mut out = inspect::graphics_endpoints(&f);
            out.extend(inspect::network_endpoints(
                &f.os_hint(),
                guest_ip(&dom).as_deref(),
            ));
            Ok(out)
        })
        .await
    }

    async fn ip_address(&self, backend_ref: &str) -> LabResult<Option<String>> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| {
            Ok(guest_ip(&lookup_for(inner, conn, &name, Access::Read)?))
        })
        .await
    }

    async fn exec(
        &self,
        backend_ref: &str,
        program: &str,
        args: &[String],
        timeout: Option<Duration>,
    ) -> LabResult<ExecOutput> {
        let (program, args) = (program.to_owned(), args.to_vec());
        self.on_running(backend_ref, Access::Use, move |inner, dom| {
            let t = DomainAgent {
                dom,
                timeout_secs: inner.cfg.agent_timeout.as_secs().max(1) as i32,
            };
            agent::exec(
                &t,
                &program,
                &args,
                timeout.unwrap_or(inner.cfg.exec_timeout),
                Duration::from_millis(200),
            )
        })
        .await
    }

    async fn push_file(&self, backend_ref: &str, local: &Path, guest_path: &str) -> LabResult<u64> {
        let (local, guest_path) = (local.to_owned(), guest_path.to_owned());
        self.on_running(backend_ref, Access::Use, move |inner, dom| {
            let t = DomainAgent {
                dom,
                timeout_secs: inner.cfg.agent_timeout.as_secs().max(1) as i32,
            };
            agent::push(&t, &local, &guest_path)
        })
        .await
    }

    async fn pull_file(&self, backend_ref: &str, guest_path: &str, local: &Path) -> LabResult<u64> {
        let (local, guest_path) = (local.to_owned(), guest_path.to_owned());
        self.on_running(backend_ref, Access::Use, move |inner, dom| {
            let t = DomainAgent {
                dom,
                timeout_secs: inner.cfg.agent_timeout.as_secs().max(1) as i32,
            };
            agent::pull(&t, &guest_path, &local)
        })
        .await
    }

    async fn nic(&self, backend_ref: &str) -> LabResult<lab_core::NicInfo> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| {
            let dom = lookup_for(inner, conn, &name, Access::Read)?;
            let xml = dom
                .xml_desc(0)
                .map_err(|e| from_virt(e, &format!("read the definition of '{name}'")))?;
            let active = is_active(&dom, &name)?;
            Ok(netcond::nics(&xml)?
                .into_iter()
                .next()
                .map(|n| lab_core::NicInfo {
                    mac: n.mac,
                    tap: n.tap.filter(|_| active),
                })
                .unwrap_or_default())
        })
        .await
    }

    async fn apply_network(
        &self,
        backend_ref: &str,
        plan: &lab_core::NetworkPlan,
    ) -> LabResult<lab_core::NicInfo> {
        let (name, plan) = (backend_ref.to_owned(), plan.clone());
        self.blocking(move |inner, conn| apply_network_blocking(inner, conn, &name, &plan))
            .await
    }

    async fn claim(&self, backend_ref: &str) -> LabResult<()> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| {
            let dom = lookup(conn, &name)?;
            match class_of(inner, &dom, &name)? {
                DomainClass::Ours => Ok(()),
                DomainClass::Legacy => {
                    stamp(inner, &dom, &name)?;
                    if class_of(inner, &dom, &name)? != DomainClass::Ours {
                        return Err(LabError::backend(
                            format!(
                                "'{name}' still lacks this labd's instance id after claiming it"
                            ),
                            Some("Check the domain's <metadata> with `virsh dumpxml`."),
                        ));
                    }
                    tracing::info!(%name, instance = %inner.cfg.instance_id, "claimed legacy Testlab machine");
                    Ok(())
                }
                c @ DomainClass::Foreign { .. } => guard::ensure_access(&name, &c, Access::Use),
                DomainClass::PreExisting => Err(LabError::invalid(
                    format!("'{name}' was not created by Testlab, so it can't be claimed"),
                    None,
                )),
            }
        })
        .await
    }

    async fn export_size(&self, backend_ref: &str) -> LabResult<u64> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| storage::export_size_blocking(inner, conn, &name))
            .await
    }

    async fn export(
        &self,
        backend_ref: &str,
        dest: &Path,
        progress: lab_core::ProgressFn<'_>,
    ) -> LabResult<lab_core::MachineExport> {
        // The callback borrows from the caller, so report through a channel from the
        // blocking thread instead of moving it there.
        let (tx, mut rx) = tokio::sync::watch::channel(0f32);
        let (name, dest) = (backend_ref.to_owned(), dest.to_owned());
        let work = self.blocking(move |inner, conn| {
            storage::export_blocking(inner, conn, &name, &dest, &move |p| {
                let _ = tx.send(p);
            })
        });
        with_progress(work, &mut rx, progress).await
    }

    async fn flatten_disk(
        &self,
        backend_ref: &str,
        dest: &Path,
        progress: lab_core::ProgressFn<'_>,
    ) -> LabResult<u64> {
        let (tx, mut rx) = tokio::sync::watch::channel(0f32);
        let (name, dest) = (backend_ref.to_owned(), dest.to_owned());
        let work = self.blocking(move |inner, conn| {
            storage::flatten_disk_blocking(inner, conn, &name, &dest, &move |p| {
                let _ = tx.send(p);
            })
        });
        with_progress(work, &mut rx, progress).await
    }

    async fn remove_exported(&self, backend_ref: &str) -> LabResult<()> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| delete_blocking(inner, conn, &name, true))
            .await
    }

    async fn import_export(
        &self,
        src: &Path,
        export: &lab_core::MachineExport,
        base_image: Option<&str>,
        progress: lab_core::ProgressFn<'_>,
    ) -> LabResult<String> {
        let (tx, mut rx) = tokio::sync::watch::channel(0f32);
        let (src, export, base) = (
            src.to_owned(),
            export.clone(),
            base_image.map(str::to_owned),
        );
        let work = self.blocking(move |inner, conn| {
            storage::import_blocking(inner, conn, &src, &export, base.as_deref(), &move |p| {
                let _ = tx.send(p);
            })
        });
        with_progress(work, &mut rx, progress).await
    }

    async fn discard_export(&self, export: &lab_core::MachineExport) -> LabResult<()> {
        let export = export.clone();
        self.blocking(move |inner, conn| storage::discard_blocking(inner, conn, &export))
            .await
    }
}

/// Await `work`, forwarding progress values from `rx` to `progress` as they arrive.
async fn with_progress<T>(
    work: impl std::future::Future<Output = LabResult<T>>,
    rx: &mut tokio::sync::watch::Receiver<f32>,
    progress: lab_core::ProgressFn<'_>,
) -> LabResult<T> {
    tokio::pin!(work);
    let mut open = true;
    loop {
        tokio::select! {
            r = &mut work => return r,
            changed = rx.changed(), if open => match changed {
                Ok(()) => progress(*rx.borrow_and_update()),
                Err(_) => open = false,
            },
        }
    }
}

fn find_snapshot(
    dom: &Domain,
    dname: &str,
    snap: &str,
) -> LabResult<virt::domain_snapshot::DomainSnapshot> {
    Domain::lookup_snapshot_by_name(dom, snap, 0).map_err(|e| {
        if e.code() == Enum::Known(ErrorNumber::NoDomainSnapshot) {
            LabError::not_found(format!("snapshot '{snap}' of '{dname}'"))
        } else {
            from_virt(e, &format!("find snapshot '{snap}' of '{dname}'"))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use virt::domain::{DomainShutoffReason, DomainShutoffReasonEnum};

    #[test]
    fn state_mapping() {
        use Enum::Known as k;
        use virt::domain::DomainRunningReason as RR;
        assert_eq!(
            map_state(
                k(DomainState::Running),
                k(DomainStateReason::Running(k(RR::Booted)))
            ),
            MachineState::Running
        );
        assert_eq!(
            map_state(k(DomainState::Blocked), Enum::Unknown(0)),
            MachineState::Running
        );
        let shutoff: DomainShutoffReasonEnum = k(DomainShutoffReason::Destroyed);
        assert_eq!(
            map_state(
                k(DomainState::Shutoff),
                k(DomainStateReason::Shutoff(shutoff))
            ),
            MachineState::Stopped
        );
        assert_eq!(
            map_state(
                k(DomainState::Paused),
                k(DomainStateReason::Paused(k(DomainPausedReason::User)))
            ),
            MachineState::Paused
        );
        assert_eq!(
            map_state(
                k(DomainState::Paused),
                k(DomainStateReason::Paused(k(DomainPausedReason::StartingUp)))
            ),
            MachineState::Starting
        );
        assert_eq!(
            map_state(k(DomainState::Shutdown), Enum::Unknown(0)),
            MachineState::Stopping
        );
        assert_eq!(
            map_state(k(DomainState::Crashed), Enum::Unknown(0)),
            MachineState::Error
        );
        assert_eq!(
            map_state(k(DomainState::PMSuspended), Enum::Unknown(0)),
            MachineState::Paused
        );
        assert_eq!(
            map_state(k(DomainState::NoState), Enum::Unknown(0)),
            MachineState::Unknown
        );
        assert_eq!(
            map_state(Enum::Unknown(99), Enum::Unknown(0)),
            MachineState::Unknown
        );
    }

    #[test]
    fn config_defaults() {
        let c = LibvirtConfig::new("/srv/testlab/machines");
        assert_eq!(c.default_network, "default");
        assert_eq!(c.name_prefix, "tl-");
    }

    #[test]
    fn passwords_are_vnc_sized() {
        let p = random_password();
        assert_eq!(p.len(), 8);
        assert_ne!(p, random_password());
    }

    #[tokio::test]
    async fn connect_rejects_bad_config() {
        // No instance id: refused (a labd must know which domains are its own).
        let e = LibvirtProvider::connect("test:///default", LibvirtConfig::new("/tmp/x"))
            .await
            .err()
            .unwrap();
        assert!(e.to_string().contains("instance_id"), "{e}");
        let mut c = LibvirtConfig::new("relative/dir");
        c.instance_id = "test-instance".into();
        assert_eq!(
            LibvirtProvider::connect("test:///default", c.clone())
                .await
                .err()
                .unwrap()
                .code(),
            "invalid"
        );
        c.machines_dir = "/tmp/x".into();
        c.name_prefix = String::new();
        assert!(
            LibvirtProvider::connect("test:///default", c)
                .await
                .is_err()
        );
    }
}
