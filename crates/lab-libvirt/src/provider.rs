//! Async [`Provider`] implementation backed by libvirt/KVM.
//!
//! [`LibvirtProvider`] wraps a shared [`Inner`] connection state and dispatches blocking
//! libvirt FFI calls onto [`tokio::task::spawn_blocking`], delegating domain lifecycle,
//! snapshots, network conditions, guest-agent commands, and archive/storage operations to
//! their respective modules.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use lab_core::{
    ArchiveProvider, BatteryConfig, BatteryProvider, CdromSlot, CloneSpec, ConsoleEndpoint,
    CreateSpec, CuaProvider, DiscoveredMachine, DisplayGeometry, DomainSample, ExecOutput,
    GuestActRequest, GuestActResponse, GuestProvider, KeyChordStep, LabError, LabResult,
    MachineOpsProvider, MachineState, MediaProvider, MouseStep, NetworkProvider, OsFamily,
    Ownership, Provider, ProviderKind, Resources, Snapshot, SnapshotProvider, ThermalConfig,
    ThermalProvider,
};
use virt::connect::Connect;
use virt::domain::Domain;
use virt::sys;

use crate::LibvirtConfig;
use crate::agent;
use crate::battery;
use crate::clone;
use crate::connection::{
    Inner, block_info, class_of, facts, guest_ip, has_managed_save, hibernated_conflict, is_active,
    join_err, lookup, lookup_for, lookup_for_with_facts, not_running, open, stamp,
};
use crate::error::from_virt;
use crate::firmware::FirmwareSet;
use crate::guard::{self, Access, DomainClass};
use crate::inspect;
use crate::lifecycle;
use crate::media;
use crate::netcond;
use crate::qga::DomainAgent;
use crate::settle;
use crate::snapshots;
use crate::state::domain_state;
use crate::stats;
use crate::storage;
use crate::thermal;
use crate::wifi;

/// Default libvirt QEMU directory for managed-save (hibernation) memory images.
const LIBVIRT_SAVE_DIR: &str = "/var/lib/libvirt/qemu/save";
/// Extra free space required above a VM's RAM so hibernation never fills the host root disk
/// (matches Testlab's standard 2 GiB storage safety margin).
const SAVE_SPACE_MARGIN_BYTES: u64 = 2 << 30;

/// Probe available bytes on `dir`, walking up ancestors only on `ENOENT`.
///
/// Any permission or other error returns `None` so callers fall through to libvirt rather
/// than misreporting free space from a parent filesystem (e.g. when `save` is bind-mounted).
fn probe_avail_bytes(dir: &Path) -> Option<(PathBuf, u64)> {
    match lab_node_proto::fsutil::probe_disk_space(dir) {
        Ok(space) => Some((space.probed_path, space.available_bytes)),
        Err(e) => {
            tracing::debug!(
                path = %dir.display(),
                error = %e,
                "skipping hibernate save-dir free-space preflight"
            );
            None
        }
    }
}

/// Best-effort free-space preflight before `virDomainManagedSave`.
fn check_save_space(save_dir: &Path, name: &str, memory_kib: u64) -> LabResult<()> {
    if memory_kib == 0 {
        return Ok(());
    }
    let Some((probed, avail)) = probe_avail_bytes(save_dir) else {
        return Ok(());
    };
    let ram_bytes = memory_kib.saturating_mul(1024);
    let required = ram_bytes.saturating_add(SAVE_SPACE_MARGIN_BYTES);
    if avail < required {
        return Err(LabError::Capacity {
            message: format!(
                "not enough disk space to hibernate '{name}' ({:.1} GiB free in {}, need ~{:.1} GiB)",
                avail as f64 / (1u64 << 30) as f64,
                probed.display(),
                required as f64 / (1u64 << 30) as f64,
            ),
            hint: Some(
                "Free disk space on the host (libvirt saves memory under /var/lib/libvirt/qemu/save), or stop the machine instead."
                    .into(),
            ),
        });
    }
    Ok(())
}

/// libvirt/KVM [`Provider`]. Cheap to clone; all clones share one connection.
#[derive(Clone)]
pub struct LibvirtProvider {
    inner: Arc<Inner>,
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
        let rt_handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            // Suppress libvirt's default stderr error printer; errors are surfaced via LabError.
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
            Ok(Self {
                inner: Arc::new(Inner {
                    uri,
                    cfg,
                    firmware,
                    conn: Mutex::new(Some(conn)),
                    rfb_pool: Arc::new(lab_rfb::RfbSessionPool::with_timeout(
                        settle::RFB_CONNECT_TIMEOUT,
                    )),
                    thermal: Arc::new(thermal::server::ThermalBmcManager::new(rt_handle.clone())),
                    battery: Arc::new(battery::server::BatteryAcpiManager::new(rt_handle)),
                    known_wifi_ports: Mutex::new(std::collections::BTreeSet::new()),
                }),
            })
        })
        .await
        .map_err(|e| join_err(&e))?
    }

    /// Return the configuration this provider was created with.
    pub fn config(&self) -> &LibvirtConfig {
        &self.inner.cfg
    }

    /// Return the UEFI/Secure Boot firmware set discovered at startup.
    pub fn firmware(&self) -> &FirmwareSet {
        &self.inner.firmware
    }

    /// Press keys on a running machine's virtual keyboard (Linux evdev key codes, e.g.
    /// 28 = Enter, 57 = Space). Used to get past "Press any key to boot from CD" prompts.
    /// Restricted to domains owned by this instance (`Access::Destroy`).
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
            .map_err(|e| from_virt(&e, "press a key in the machine"))
        })
        .await
    }

    /// Per-machine directory (`<machines_dir>/<name>/`) for disk and NVRAM files.
    pub fn machine_dir(&self, name: &str) -> PathBuf {
        self.inner.machine_dir(name)
    }

    /// Return host paths of all ISOs currently attached to any domain's CD-ROM drives (live or
    /// persistent) so worker artifact cache LRU eviction never deletes mounted media.
    pub fn attached_media_paths(&self) -> Vec<PathBuf> {
        let Ok(conn) = self.inner.conn() else {
            return Vec::new();
        };
        media::attached_media_paths_blocking(&conn)
    }

    /// Resolve the authoritative console TCP target for `(backend_ref, protocol)` directly from
    /// libvirt after enforcing ADR-0003 [`guard::ensure_access`] with [`Access::Use`].
    ///
    /// Never trusts controller-supplied addresses (zero-SSRF invariant): `Vnc` and `Spice` must
    /// bind loopback, while `Rdp` (`3389`) and `Ssh` (`22`) resolve strictly from the domain's
    /// live guest IP.
    pub async fn resolve_console_addr(
        &self,
        backend_ref: &str,
        protocol: lab_core::ConsoleProtocol,
    ) -> LabResult<std::net::SocketAddr> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| {
            let (dom, _, f) =
                lookup_for_with_facts(inner, conn, &name, Access::Use, sys::VIR_DOMAIN_XML_SECURE)?;
            if !is_active(&dom, &name)? {
                return Err(not_running(&name));
            }
            let ip = match protocol {
                lab_core::ConsoleProtocol::Rdp | lab_core::ConsoleProtocol::Ssh => guest_ip(&dom),
                lab_core::ConsoleProtocol::Vnc
                | lab_core::ConsoleProtocol::Spice
                | lab_core::ConsoleProtocol::Webrtc => None,
            };
            crate::node_probe::resolve_console_target(&name, &f, ip.as_deref(), protocol)
        })
        .await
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
        .map_err(|e| join_err(&e))?
    }

    /// Run `f` on a running domain after verifying `access`.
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

#[async_trait]
impl Provider for LibvirtProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Libvirt
    }

    async fn list(&self) -> LabResult<Vec<DiscoveredMachine>> {
        self.blocking(|inner, conn| {
            let doms = conn
                .list_all_domains(0)
                .map_err(|e| from_virt(&e, "list machines"))?;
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
                    // Another instance's machine: hidden so two instances never collide.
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
        self.blocking(move |inner, conn| lifecycle::create_blocking(inner, conn, &spec))
            .await
    }

    async fn start(&self, backend_ref: &str) -> LabResult<()> {
        self.inner.rfb_pool.invalidate_sync(backend_ref);
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| {
            let dom = lookup_for(inner, conn, &name, Access::Use)?;
            if is_active(&dom, &name)? {
                return Ok(());
            }
            let dom = thermal::ensure_bmc_for_start(inner, conn, dom, &name)?;
            let dom = battery::ensure_battery_for_start(inner, conn, dom, &name)?;
            dom.create().map_err(|e| {
                let m = e.message().to_owned();
                if m.contains("Cannot allocate memory") || m.contains("cannot set up guest memory")
                {
                    LabError::Capacity {
                        message: format!("not enough free memory to start '{name}'"),
                        hint: Some("Stop another machine or pick a smaller size.".into()),
                    }
                } else {
                    from_virt(&e, &format!("start '{name}'"))
                }
            })
        })
        .await
    }

    async fn stop(&self, backend_ref: &str, force: bool) -> LabResult<()> {
        self.inner.rfb_pool.invalidate_sync(backend_ref);
        let name = backend_ref.to_owned();
        let requested = self
            .blocking({
                let name = name.clone();
                move |inner, conn| {
                    let dom = lookup_for(inner, conn, &name, Access::Use)?;
                    if !is_active(&dom, &name)? {
                        if has_managed_save(&dom) {
                            if force {
                                dom.managed_save_remove(0).map_err(|e| {
                                    from_virt(&e, &format!("discard saved state of '{name}'"))
                                })?;
                                inner.battery.suspend(&name);
                                return Ok(false);
                            }
                            return Err(hibernated_conflict(
                                &name,
                                "Start it to resume, or use Force stop to discard its saved state.",
                            ));
                        }
                        inner.battery.suspend(&name);
                        return Ok(false);
                    }
                    if force {
                        dom.destroy()
                            .map_err(|e| from_virt(&e, &format!("power off '{name}'")))?;
                        inner.battery.suspend(&name);
                        return Ok(false);
                    }
                    dom.shutdown()
                        .map_err(|e| from_virt(&e, &format!("shut down '{name}'")))?;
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
                self.inner.battery.suspend(&name);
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
        self.inner.rfb_pool.invalidate_sync(backend_ref);
        let name = backend_ref.to_owned();
        self.on_running(backend_ref, Access::Use, move |_, dom| {
            dom.reboot(0)
                .map_err(|e| from_virt(&e, &format!("reboot '{name}'")))
        })
        .await
    }

    async fn delete(&self, backend_ref: &str) -> LabResult<()> {
        self.inner.rfb_pool.invalidate_sync(backend_ref);
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| lifecycle::delete_blocking(inner, conn, &name, false))
            .await
    }

    async fn consoles(&self, backend_ref: &str) -> LabResult<Vec<ConsoleEndpoint>> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| {
            let (dom, _, f) =
                lookup_for_with_facts(inner, conn, &name, Access::Use, sys::VIR_DOMAIN_XML_SECURE)?;
            if !is_active(&dom, &name)? {
                return Ok(vec![]);
            }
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

    async fn domain_stats(&self) -> LabResult<HashMap<String, DomainSample>> {
        self.blocking(stats::collect_blocking).await
    }

    fn as_snapshots(&self) -> Option<&dyn SnapshotProvider> {
        Some(self)
    }

    fn as_machine_ops(&self) -> Option<&dyn MachineOpsProvider> {
        Some(self)
    }

    fn as_guest(&self) -> Option<&dyn GuestProvider> {
        Some(self)
    }

    fn as_cua(&self) -> Option<&dyn CuaProvider> {
        Some(self)
    }

    fn as_archive(&self) -> Option<&dyn ArchiveProvider> {
        Some(self)
    }

    fn as_network(&self) -> Option<&dyn NetworkProvider> {
        Some(self)
    }

    fn as_media(&self) -> Option<&dyn MediaProvider> {
        Some(self)
    }

    fn as_thermal(&self) -> Option<&dyn ThermalProvider> {
        Some(self)
    }

    fn as_battery(&self) -> Option<&dyn BatteryProvider> {
        Some(self)
    }

    fn as_wifi(&self) -> Option<&dyn lab_core::WifiProvider> {
        Some(self)
    }
}

#[async_trait]
impl SnapshotProvider for LibvirtProvider {
    async fn snapshots(&self, backend_ref: &str) -> LabResult<Vec<Snapshot>> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| snapshots::list_blocking(inner, conn, &name))
            .await
    }

    async fn snapshot(&self, backend_ref: &str, name: &str, description: &str) -> LabResult<()> {
        let (dom, snap, desc) = (
            backend_ref.to_owned(),
            name.to_owned(),
            description.to_owned(),
        );
        self.blocking(move |inner, conn| {
            snapshots::create_blocking(inner, conn, &dom, &snap, &desc)
        })
        .await
    }

    async fn revert(&self, backend_ref: &str, name: &str) -> LabResult<()> {
        self.inner.rfb_pool.invalidate_sync(backend_ref);
        let (dname, snap) = (backend_ref.to_owned(), name.to_owned());
        self.blocking(move |inner, conn| snapshots::revert_blocking(inner, conn, &dname, &snap))
            .await
    }

    async fn delete_snapshot(&self, backend_ref: &str, name: &str) -> LabResult<()> {
        let (dname, snap) = (backend_ref.to_owned(), name.to_owned());
        self.blocking(move |inner, conn| snapshots::delete_blocking(inner, conn, &dname, &snap))
            .await
    }
}

#[async_trait]
impl MachineOpsProvider for LibvirtProvider {
    async fn hibernate(&self, backend_ref: &str) -> LabResult<()> {
        self.inner.rfb_pool.invalidate_sync(backend_ref);
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| {
            let dom = lookup_for(inner, conn, &name, Access::Use)?;
            if !is_active(&dom, &name)? {
                if has_managed_save(&dom) {
                    return Ok(());
                }
                return Err(not_running(&name));
            }
            if inner.uri.starts_with("qemu:///")
                && let Ok(info) = dom.info()
            {
                check_save_space(Path::new(LIBVIRT_SAVE_DIR), &name, info.memory)?;
            }
            dom.managed_save(0).map_err(|e| {
                let m = e.message();
                if m.contains("No space left on device") || m.contains("ENOSPC") {
                    LabError::Capacity {
                        message: format!("not enough disk space to hibernate '{name}'"),
                        hint: Some(
                            "Free disk space on the host (libvirt saves memory under /var/lib/libvirt/qemu/save), or stop the machine instead."
                                .into(),
                        ),
                    }
                } else {
                    from_virt(&e, &format!("hibernate '{name}'"))
                }
            })
        })
        .await
    }

    async fn resize(&self, backend_ref: &str, resources: &Resources) -> LabResult<()> {
        self.inner.rfb_pool.invalidate_sync(backend_ref);
        let name = backend_ref.to_owned();
        let resources = resources.clone();
        self.blocking(move |inner, conn| lifecycle::resize_blocking(inner, conn, &name, &resources))
            .await
    }

    async fn clone_machine(
        &self,
        spec: &CloneSpec,
        progress: lab_core::ProgressFn<'_>,
    ) -> LabResult<String> {
        let (tx, mut rx) = tokio::sync::watch::channel(0f32);
        let spec = spec.clone();
        let work = self.blocking(move |inner, conn| {
            clone::clone_blocking(inner, conn, &spec, &move |p| {
                let _ = tx.send(p);
            })
        });
        with_progress(work, &mut rx, progress).await
    }
}

#[async_trait]
impl GuestProvider for LibvirtProvider {
    async fn guest_ping(&self, backend_ref: &str) -> LabResult<bool> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| {
            let dom = lookup_for(inner, conn, &name, Access::Read)?;
            if !is_active(&dom, &name)? {
                return Ok(false);
            }
            let t = DomainAgent {
                dom: &dom,
                timeout_secs: 3,
            };
            Ok(agent::ping(&t))
        })
        .await
    }

    async fn sync_time(&self, backend_ref: &str) -> LabResult<()> {
        let name = backend_ref.to_owned();
        self.on_running(backend_ref, Access::Use, move |_, dom| {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| {
                    LabError::backend(format!("host clock is before Unix epoch: {e}"), None)
                })?;
            let seconds = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
            let subsec_nanos = now.subsec_nanos();
            let nseconds = i32::try_from(subsec_nanos).unwrap_or(0);
            match dom.set_time(seconds, nseconds, 0) {
                Ok(()) => Ok(()),
                Err(virt_err) => {
                    let is_linux = dom
                        .xml_desc(sys::VIR_DOMAIN_XML_INACTIVE)
                        .ok()
                        .and_then(|xml| inspect::parse_domain(&xml).ok())
                        .is_some_and(|facts| facts.os_hint() == OsFamily::Linux);
                    if is_linux {
                        tracing::debug!(
                            domain = %name,
                            error = %virt_err,
                            "guest-set-time failed on Linux guest; falling back to `date -u -s`"
                        );
                        let t = DomainAgent {
                            dom,
                            timeout_secs: 10,
                        };
                        if let Err(fallback_err) =
                            agent::sync_linux_clock_via_exec(&t, seconds, subsec_nanos)
                        {
                            tracing::debug!(
                                domain = %name,
                                error = %fallback_err,
                                "Linux `date -u -s` clock sync fallback also failed"
                            );
                            return Err(from_virt(
                                &virt_err,
                                &format!("sync guest clock on '{name}'"),
                            ));
                        }
                        return Ok(());
                    }
                    Err(from_virt(
                        &virt_err,
                        &format!("sync guest clock on '{name}'"),
                    ))
                }
            }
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
}

#[async_trait]
impl CuaProvider for LibvirtProvider {
    async fn screenshot(&self, backend_ref: &str) -> LabResult<Vec<u8>> {
        let target = self.resolve_vnc(backend_ref, Access::Use).await?;
        self.inner
            .rfb_pool
            .capture_png(backend_ref, target.addr, target.password.as_deref())
            .await
    }

    async fn send_key(&self, backend_ref: &str, keycodes: &[u32]) -> LabResult<()> {
        Self::send_key(self, backend_ref, keycodes).await
    }

    async fn send_key_sequence(
        &self,
        backend_ref: &str,
        steps: &[KeyChordStep],
        default_delay_ms: u32,
    ) -> LabResult<()> {
        let target = self.resolve_vnc(backend_ref, Access::Destroy).await?;
        self.inner
            .rfb_pool
            .send_key_sequence(
                backend_ref,
                target.addr,
                target.password.as_deref(),
                steps,
                settle::DEFAULT_KEY_HOLD,
                Duration::from_millis(u64::from(default_delay_ms)),
            )
            .await
    }

    async fn send_mouse_sequence(&self, backend_ref: &str, steps: &[MouseStep]) -> LabResult<()> {
        let target = self.resolve_vnc(backend_ref, Access::Destroy).await?;
        self.inner
            .rfb_pool
            .send_mouse_sequence(backend_ref, target.addr, target.password.as_deref(), steps)
            .await
    }

    async fn display_geometry(&self, backend_ref: &str) -> LabResult<DisplayGeometry> {
        let target = self.resolve_vnc(backend_ref, Access::Use).await?;
        settle::display_geometry_with_rfb(self, backend_ref, Some(target), &self.inner.rfb_pool)
            .await
    }

    async fn release_all_inputs(&self, backend_ref: &str) -> LabResult<()> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| {
            let (_, class, _) = lookup_for_with_facts(inner, conn, &name, Access::Destroy, 0)?;
            if class != DomainClass::Ours {
                return Err(LabError::forbidden(
                    format!(
                        "'{name}' wasn't created by this Testlab, so input can't be sent to it"
                    ),
                    None,
                ));
            }
            Ok(())
        })
        .await?;
        self.inner.rfb_pool.release_all_inputs(backend_ref).await
    }

    async fn execute_guest_act(
        &self,
        backend_ref: &str,
        req: &GuestActRequest,
    ) -> LabResult<GuestActResponse> {
        let target = self.resolve_vnc(backend_ref, Access::Destroy).await?;
        settle::execute_guest_act_with_rfb(
            self,
            backend_ref,
            req,
            Some(target),
            &self.inner.rfb_pool,
        )
        .await
    }
}

impl LibvirtProvider {
    async fn resolve_vnc(
        &self,
        backend_ref: &str,
        access: Access,
    ) -> LabResult<settle::LoopbackVncTarget> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| {
            settle::resolve_loopback_vnc_required_blocking(inner, conn, &name, access)
        })
        .await
    }
}

#[async_trait]
impl NetworkProvider for LibvirtProvider {
    async fn nic(&self, backend_ref: &str) -> LabResult<lab_core::NicInfo> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| {
            let dom = lookup_for(inner, conn, &name, Access::Read)?;
            let xml = dom
                .xml_desc(0)
                .map_err(|e| from_virt(&e, &format!("read the definition of '{name}'")))?;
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
        self.blocking(move |inner, conn| netcond::apply_network_blocking(inner, conn, &name, &plan))
            .await
    }
}

#[async_trait]
impl MediaProvider for LibvirtProvider {
    async fn list_media(&self, backend_ref: &str) -> LabResult<Vec<CdromSlot>> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| media::list_media_blocking(inner, conn, &name))
            .await
    }

    async fn attach_media(
        &self,
        backend_ref: &str,
        iso_path: &str,
        target_dev: Option<&str>,
    ) -> LabResult<CdromSlot> {
        let (name, iso, dev) = (
            backend_ref.to_owned(),
            iso_path.to_owned(),
            target_dev.map(str::to_owned),
        );
        self.blocking(move |inner, conn| {
            media::attach_media_blocking(inner, conn, &name, &iso, dev.as_deref())
        })
        .await
    }

    async fn eject_media(
        &self,
        backend_ref: &str,
        target_dev: Option<&str>,
    ) -> LabResult<CdromSlot> {
        let (name, dev) = (backend_ref.to_owned(), target_dev.map(str::to_owned));
        self.blocking(move |inner, conn| {
            media::eject_media_blocking(inner, conn, &name, dev.as_deref())
        })
        .await
    }
}

#[async_trait]
impl ThermalProvider for LibvirtProvider {
    async fn thermal_state(&self, backend_ref: &str) -> LabResult<(bool, Option<ThermalConfig>)> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| thermal::thermal_state_blocking(inner, conn, &name))
            .await
    }

    async fn apply_thermal(&self, backend_ref: &str, config: &ThermalConfig) -> LabResult<bool> {
        let (name, config) = (backend_ref.to_owned(), config.clone());
        self.blocking(move |inner, conn| {
            thermal::apply_thermal_blocking(inner, conn, &name, &config)
        })
        .await
    }
}

#[async_trait]
impl BatteryProvider for LibvirtProvider {
    async fn battery_state(&self, backend_ref: &str) -> LabResult<(bool, Option<BatteryConfig>)> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| battery::battery_state_blocking(inner, conn, &name))
            .await
    }

    async fn apply_battery(&self, backend_ref: &str, config: &BatteryConfig) -> LabResult<bool> {
        let (name, config) = (backend_ref.to_owned(), config.clone());
        self.blocking(move |inner, conn| {
            battery::apply_battery_blocking(inner, conn, &name, &config)
        })
        .await
    }
}

#[async_trait]
impl lab_core::WifiProvider for LibvirtProvider {
    async fn list_wifi_adapters(&self) -> LabResult<Vec<lab_core::HostWifiAdapter>> {
        self.blocking(|inner, conn| Ok(wifi::list_wifi_adapters_blocking(inner, conn)))
            .await
    }

    async fn wifi_state(
        &self,
        backend_ref: &str,
    ) -> LabResult<Option<lab_core::MachineWifiAttachment>> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| wifi::wifi_state_blocking(inner, conn, &name))
            .await
    }

    async fn attach_wifi(
        &self,
        backend_ref: &str,
        adapter_id: &str,
        expected_vendor_id: Option<&str>,
        expected_product_id: Option<&str>,
    ) -> LabResult<lab_core::MachineWifiAttachment> {
        let name = backend_ref.to_owned();
        let adapter_id = adapter_id.to_owned();
        let expected_vendor_id = expected_vendor_id.map(str::to_owned);
        let expected_product_id = expected_product_id.map(str::to_owned);
        self.blocking(move |inner, conn| {
            wifi::attach_wifi_blocking(
                inner,
                conn,
                &name,
                &adapter_id,
                expected_vendor_id.as_deref(),
                expected_product_id.as_deref(),
            )
        })
        .await
    }

    async fn detach_wifi(&self, backend_ref: &str) -> LabResult<()> {
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| wifi::detach_wifi_blocking(inner, conn, &name))
            .await
    }
}

#[async_trait]
impl ArchiveProvider for LibvirtProvider {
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
        self.inner.rfb_pool.invalidate_sync(backend_ref);
        let name = backend_ref.to_owned();
        self.blocking(move |inner, conn| lifecycle::delete_blocking(inner, conn, &name, true))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn connect_rejects_bad_config() {
        // Missing instance id is refused so a daemon always knows which domains are its own.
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

    #[test]
    fn save_space_preflight_checks_capacity_and_handles_missing_and_unreadable_dirs() {
        let dir = tempfile::tempdir().unwrap();
        // Zero memory skips the check.
        check_save_space(dir.path(), "tl-zero", 0).unwrap();

        // Impossibly huge RAM requirement returns LabError::Capacity.
        let err = check_save_space(dir.path(), "tl-huge", u64::MAX / 2048).unwrap_err();
        assert_eq!(err.code(), "capacity", "{err:?}");
        assert!(err.to_string().contains("not enough disk space"), "{err}");

        // Nonexistent leaf under an existing directory walks up on ENOENT.
        let missing = dir.path().join("does-not-exist").join("save");
        let err = check_save_space(&missing, "tl-huge", u64::MAX / 2048).unwrap_err();
        assert_eq!(err.code(), "capacity", "{err:?}");

        // Unreadable parent (EACCES) falls through to Ok(()) rather than spuriously failing
        // (skip assertion if running as root, which bypasses chmod 000).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = dir.path().join("locked");
            std::fs::create_dir(&locked).unwrap();
            let inner = locked.join("save");
            std::fs::create_dir(&inner).unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            let enforced = std::fs::read_dir(&locked).is_err();
            let res = check_save_space(&inner, "tl-locked", u64::MAX / 2048);
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            if enforced {
                assert!(
                    res.is_ok(),
                    "EACCES must fall through to libvirt, got {res:?}"
                );
            }
        }
    }
}
