//! Cirrus Labs Tart CLI runner and Apple Silicon macOS implementation.

mod guest;
mod lifecycle;
mod parse;
mod process;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lab_core::{DiscoveredMachine, ExecOutput, MachineState, OsFamily, Ownership, Resources};

pub use parse::{
    SNAP_SEPARATOR, TartGetInfo, TartListEntry, is_snapshot_clone, is_vm_limit_error,
    parse_vnc_url_line, snap_vm_name, validate_safe_ident, validate_vm_ident,
};
pub use process::{ProcessTartCli, SupervisedRun, TartCli};

use parse::{is_not_found_stderr, map_tart_state};
use process::{VmMetadata, VncRuntime};
pub(crate) use process::{create_private_file, ensure_private_dir, open_regular_nofollow_sync};

use crate::node::config::{NetworkMode, NodeConfig, VncMode};
use crate::{ConsoleInfo, MAX_MACOS_CONCURRENT_VMS, RpcError, lock_unpoison};

/// What a Tart provider call is about to do to a VM (ADR-0003).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Read-only inspection (state, snapshots list, IP, guest ping).
    Read,
    /// Mutate or interact with a VM without deleting it (start, stop, hibernate, reboot,
    /// snapshots, consoles, exec, file transfer, resize, screenshot, input, clone source).
    Use,
    /// Destructively delete a VM and its associated APFS snapshot clones.
    Destroy,
}

/// Ownership classification of a local Tart VM relative to this `labd_instance_id` (ADR-0003).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VmOwnership {
    /// Owned by this `labd` instance (`meta.instance_id == labd_instance_id`).
    Ours,
    /// Owned by a different `labd` instance (`meta.instance_id != labd_instance_id`).
    Foreign { instance_id: String },
    /// Pre-existing local Tart VM with no Testlab ownership metadata sidecar (or absent VM).
    Unmanaged,
}

/// Enforce ADR-0003 instance-ownership access rules for a local Tart VM.
///
/// - `Ours`: `Read`, `Use`, `Destroy` are all permitted.
/// - `Foreign`: all access is refused with `Forbidden`.
/// - `Unmanaged`: `Read` is permitted (for discovery/inspection); `Use` and `Destroy` are refused
///   with `Forbidden` so pre-existing user VMs can never be mutated or destroyed.
pub fn ensure_tart_access(
    backend_ref: &str,
    ownership: &VmOwnership,
    access: Access,
) -> Result<(), RpcError> {
    match (ownership, access) {
        (VmOwnership::Ours, _) | (VmOwnership::Unmanaged, Access::Read) => Ok(()),
        (VmOwnership::Foreign { instance_id }, _) => Err(RpcError::forbidden(
            format!(
                "'{backend_ref}' is not accessible to this Testlab instance: owned by another labd ({instance_id})"
            ),
            Some("Manage the machine from the controller instance that created it."),
        )),
        (VmOwnership::Unmanaged, Access::Use | Access::Destroy) => Err(RpcError::forbidden(
            format!(
                "'{backend_ref}' is not accessible to this Testlab instance: unmanaged local Tart VM"
            ),
            Some("Only Tart VMs created by this Testlab instance may be modified or deleted."),
        )),
    }
}

/// Concrete Tart CLI runner orchestrating VMs, ADR-0003 ownership sidecars, VNC supervision,
/// APFS snapshots, and VirtioFS staging over a minimal [`TartCli`] seam.
pub struct RealTartRunner {
    cli: Arc<dyn TartCli>,
    data_dir: PathBuf,
    display: String,
    vnc_mode: VncMode,
    network_mode: NetworkMode,
    suspendable: bool,
    tart_home: Option<PathBuf>,
    running: Arc<Mutex<HashMap<String, VncRuntime>>>,
    next_run_id: AtomicU64,
}

impl RealTartRunner {
    /// Construct a [`RealTartRunner`] backed by real OS `tart` subprocesses ([`ProcessTartCli`]).
    pub fn new(config: &NodeConfig) -> Self {
        Self::with_cli(config, Arc::new(ProcessTartCli::new(&config.tart_bin)))
    }

    /// Construct a [`RealTartRunner`] backed by an injected [`TartCli`] (for deterministic tests).
    pub fn with_cli(config: &NodeConfig, cli: Arc<dyn TartCli>) -> Self {
        Self {
            cli,
            data_dir: config.data_dir.clone(),
            display: config.display.clone(),
            vnc_mode: config.vnc_mode,
            network_mode: config.network_mode,
            suspendable: config.suspendable,
            tart_home: None,
            running: Arc::new(Mutex::new(HashMap::new())),
            next_run_id: AtomicU64::new(1),
        }
    }

    /// Override Tart's VM home directory instead of reading `$TART_HOME` / `$HOME/.tart`
    /// (useful in deterministic tests).
    #[must_use]
    pub fn with_tart_home(mut self, tart_home: PathBuf) -> Self {
        self.tart_home = Some(tart_home);
        self
    }

    /// Resolve the configured or environment Tart home directory (`$TART_HOME` / `$HOME/.tart`).
    pub fn resolved_tart_home(&self) -> Option<PathBuf> {
        self.tart_home
            .clone()
            .or_else(crate::node::config::resolve_tart_home_env)
    }

    /// Classify ADR-0003 ownership of `backend_ref` for `labd_instance_id` in O(1) by reading
    /// `<data_dir>/meta/<backend_ref>.json` (fail-closed on I/O or JSON parse errors).
    pub async fn vm_ownership(
        &self,
        backend_ref: &str,
        labd_instance_id: &str,
    ) -> Result<VmOwnership, RpcError> {
        validate_vm_ident(backend_ref, "VM name")?;
        Ok(match self.read_meta(backend_ref).await? {
            Some(meta) if meta.instance_id == labd_instance_id => VmOwnership::Ours,
            Some(meta) => VmOwnership::Foreign {
                instance_id: meta.instance_id,
            },
            None => VmOwnership::Unmanaged,
        })
    }

    /// Single canonical ADR-0003 ownership check: validates `backend_ref`, reads its metadata
    /// sidecar fail-closed, and enforces [`ensure_tart_access`].
    pub async fn ensure_access(
        &self,
        backend_ref: &str,
        labd_instance_id: &str,
        access: Access,
    ) -> Result<(), RpcError> {
        self.ensure_access_meta(backend_ref, labd_instance_id, access)
            .await
            .map(|_| ())
    }

    async fn ensure_access_meta(
        &self,
        backend_ref: &str,
        labd_instance_id: &str,
        access: Access,
    ) -> Result<Option<VmMetadata>, RpcError> {
        validate_vm_ident(backend_ref, "VM name")?;
        let meta = self.read_meta(backend_ref).await?;
        let ownership = match &meta {
            Some(m) if m.instance_id == labd_instance_id => VmOwnership::Ours,
            Some(m) => VmOwnership::Foreign {
                instance_id: m.instance_id.clone(),
            },
            None => VmOwnership::Unmanaged,
        };
        ensure_tart_access(backend_ref, &ownership, access)?;
        Ok(meta)
    }

    /// Discover all local non-snapshot Tart VMs visible to `labd_instance_id` (ADR-0003).
    pub async fn list(&self, labd_instance_id: &str) -> Result<Vec<DiscoveredMachine>, RpcError> {
        let entries = self.tart_list_raw().await?;
        let mut out = Vec::new();

        for entry in entries {
            if entry.source != "local" || is_snapshot_clone(&entry.name) {
                continue;
            }
            let ownership = match self.read_meta(&entry.name).await {
                Ok(Some(meta)) if meta.instance_id == labd_instance_id => Ownership::Ours,
                Ok(Some(_)) => continue,
                Ok(None) => Ownership::Unmanaged,
                Err(err) => {
                    // ADR-0003 fail-closed: never downgrade corrupt/unreadable metadata to Unmanaged.
                    tracing::error!(
                        vm = %entry.name,
                        error = %err.message,
                        "skipping Tart VM with unreadable or corrupt ownership metadata"
                    );
                    continue;
                }
            };

            let (resources, state, os_hint, disk_used_bytes) =
                if let Ok(info) = self.tart_get(&entry.name).await {
                    let disk_bytes = info
                        .size_gb
                        .or(entry.size_gb)
                        .map(|g| (g.max(0.0) * (1u64 << 30) as f64) as u64);
                    let os = if info.os.eq_ignore_ascii_case("linux") {
                        Some(OsFamily::Linux)
                    } else {
                        Some(OsFamily::MacOs)
                    };
                    (
                        Resources {
                            vcpus: info.cpu.max(1),
                            memory_mib: info.memory_mib.max(512),
                            disk_gib: info.disk_gb.max(1),
                        },
                        map_tart_state(&info.state, info.running),
                        os,
                        disk_bytes,
                    )
                } else {
                    (
                        Resources {
                            vcpus: 4,
                            memory_mib: 8192,
                            disk_gib: entry.disk_gb.max(50),
                        },
                        map_tart_state(&entry.state, entry.running),
                        Some(OsFamily::MacOs),
                        entry
                            .size_gb
                            .map(|g| (g.max(0.0) * (1u64 << 30) as f64) as u64),
                    )
                };

            out.push(DiscoveredMachine {
                backend_ref: entry.name,
                state,
                resources,
                os_hint,
                managed: ownership == Ownership::Ours,
                ownership,
                disk_used_bytes,
            });
        }
        Ok(out)
    }

    /// Probe `(running_vm_count, cached_oci_images)` in a single `tart list --format json` call.
    pub async fn inventory_summary(&self) -> (u32, Vec<String>) {
        let Ok(entries) = self.tart_list_raw().await else {
            let count = u32::try_from(lock_unpoison(&self.running).len()).unwrap_or(u32::MAX);
            return (count, Vec::new());
        };
        let mut running = 0u32;
        let mut cached_oci = Vec::new();
        for e in entries {
            if e.source == "oci" {
                cached_oci.push(e.name);
            } else if e.source == "local"
                && !is_snapshot_clone(&e.name)
                && (e.running || e.state.eq_ignore_ascii_case("running"))
            {
                running = running.saturating_add(1);
            }
        }
        (running, cached_oci)
    }

    /// Count currently running non-snapshot local Tart VMs.
    pub async fn running_vm_count(&self) -> u32 {
        self.inventory_summary().await.0
    }

    /// Query the live [`MachineState`] of a local Tart VM.
    pub async fn state(&self, backend_ref: &str) -> Result<MachineState, RpcError> {
        validate_vm_ident(backend_ref, "VM name")?;
        let info = self.tart_get(backend_ref).await?;
        Ok(map_tart_state(&info.state, info.running))
    }

    /// Boot a stopped or hibernated Tart VM under VNC supervision, enforcing `max_vms` (`1..=2`).
    pub async fn start(&self, backend_ref: &str, max_vms: u32) -> Result<(), RpcError> {
        validate_vm_ident(backend_ref, "VM name")?;
        let info = self.tart_get(backend_ref).await?;
        if map_tart_state(&info.state, info.running) == MachineState::Running {
            return Ok(());
        }

        let effective_max = max_vms.clamp(1, MAX_MACOS_CONCURRENT_VMS);
        let active = self.running_vm_count().await;
        if active >= effective_max {
            return Err(RpcError::capacity(
                format!(
                    "the Mac node is at its limit of {effective_max} concurrent macOS VM(s) ({active} already running; Apple Virtualization.framework hard cap is {MAX_MACOS_CONCURRENT_VMS})"
                ),
                Some("Stop or hibernate a running macOS machine first."),
            ));
        }

        let runtime = self.spawn_supervised_run(backend_ref).await?;
        lock_unpoison(&self.running).insert(backend_ref.to_owned(), runtime);
        Ok(())
    }

    /// Gracefully reboot a running Tart VM, falling back to stop + start (honoring `max_vms`) if
    /// guest `shutdown -r` fails.
    pub async fn reboot(&self, backend_ref: &str, max_vms: u32) -> Result<(), RpcError> {
        validate_vm_ident(backend_ref, "VM name")?;
        if self.state(backend_ref).await? != MachineState::Running {
            return Err(RpcError::conflict(
                format!("'{backend_ref}' is not running"),
                Some("Start the machine before rebooting it."),
            ));
        }
        let out = self
            .exec(
                backend_ref,
                "sudo",
                &["shutdown".into(), "-r".into(), "now".into()],
                15,
            )
            .await;
        if let Ok(r) = out
            && r.exit_code == 0
        {
            return Ok(());
        }
        self.stop(backend_ref, false, 30).await?;
        self.start(backend_ref, max_vms).await
    }

    /// Delete a Testlab-managed Tart VM, preserving ownership metadata and snapshots if
    /// `tart delete` fails.
    pub async fn delete(&self, backend_ref: &str) -> Result<(), RpcError> {
        validate_vm_ident(backend_ref, "VM name")?;
        if self.read_meta(backend_ref).await?.is_none() {
            return Err(RpcError::forbidden(
                format!("'{backend_ref}' is not managed by Testlab and will not be deleted"),
                Some("Only Tart VMs created by Testlab may be deleted."),
            ));
        }
        if let Ok(st) = self.state(backend_ref).await
            && st != MachineState::Stopped
        {
            self.stop(backend_ref, true, 5).await?;
        }

        // Delete the primary VM FIRST and verify `tart delete` succeeds BEFORE wiping ownership
        // metadata or APFS snapshots, so a failed `tart delete` never strands an unmanaged VM.
        let out = self
            .run_tart(
                &["delete".into(), backend_ref.to_owned()],
                Duration::from_secs(60),
            )
            .await?;
        let mut not_found_err = None;
        if out.exit_code != 0 {
            let msg = out.stderr.trim();
            if is_not_found_stderr(msg) {
                not_found_err = Some(RpcError::not_found(backend_ref));
            } else {
                return Err(RpcError::backend(
                    format!("`tart delete {backend_ref}` failed: {msg}"),
                    None,
                ));
            }
        }

        // Now that the primary VM is gone, remove its APFS snapshot clones and local metadata.
        if let Ok(entries) = self.tart_list_raw().await {
            let prefix = format!("{backend_ref}{SNAP_SEPARATOR}");
            for e in entries {
                if e.source == "local" && e.name.starts_with(&prefix) {
                    self.delete_best_effort(&e.name).await;
                }
            }
        }
        let _ = tokio::fs::remove_file(self.meta_path(backend_ref)).await;
        let _ = tokio::fs::remove_dir_all(self.snap_dir(backend_ref)).await;
        self.cleanup_staging(backend_ref).await;

        if let Some(err) = not_found_err {
            return Err(err);
        }
        Ok(())
    }

    /// Atomically snapshot the supervised VNC `(SocketAddr, password)` if the VM is running.
    pub(crate) fn active_vnc(
        &self,
        backend_ref: &str,
    ) -> Result<Option<(SocketAddr, String)>, RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        let map = lock_unpoison(&self.running);
        Ok(map
            .get(backend_ref)
            .map(|rt| (rt.addr, rt.password.clone())))
    }

    /// Local VNC console availability and passphrase for a supervised VM.
    pub fn console_info(&self, backend_ref: &str) -> Result<ConsoleInfo, RpcError> {
        Ok(match self.active_vnc(backend_ref)? {
            Some((_, password)) => ConsoleInfo {
                available: true,
                password: Some(password),
            },
            None => ConsoleInfo {
                available: false,
                password: None,
            },
        })
    }

    /// Loopback VNC listener socket address for a supervised VM.
    pub fn vnc_endpoint(&self, backend_ref: &str) -> Result<SocketAddr, RpcError> {
        self.active_vnc(backend_ref)?
            .map(|(addr, _)| addr)
            .ok_or_else(|| {
                RpcError::conflict(
                    format!("{backend_ref} has no active VNC listener"),
                    Some("Restart the macOS machine so lab-node can supervise its VNC server."),
                )
            })
    }

    /// Query the live guest IP address via `tart ip --wait 2`.
    pub async fn ip_address(&self, backend_ref: &str) -> Result<Option<String>, RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        let out = self
            .run_tart(
                &[
                    "ip".into(),
                    "--wait".into(),
                    "2".into(),
                    backend_ref.to_owned(),
                ],
                Duration::from_secs(10),
            )
            .await?;
        if out.exit_code != 0 {
            return Ok(None);
        }
        let ip = out.stdout.trim();
        Ok((!ip.is_empty()).then(|| ip.to_owned()))
    }

    /// Probe whether the Tart guest agent is responsive via `/usr/bin/true`.
    pub async fn guest_ping(&self, backend_ref: &str) -> Result<bool, RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        match self.exec(backend_ref, "/usr/bin/true", &[], 5).await {
            Ok(out) => Ok(out.exit_code == 0),
            Err(_) => Ok(false),
        }
    }

    /// Execute a command inside the guest via `tart exec`.
    pub async fn exec(
        &self,
        backend_ref: &str,
        program: &str,
        args: &[String],
        timeout_secs: u64,
    ) -> Result<ExecOutput, RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        let mut cmd_args = Vec::with_capacity(args.len() + 3);
        cmd_args.push("exec".to_owned());
        cmd_args.push(backend_ref.to_owned());
        cmd_args.push(program.to_owned());
        cmd_args.extend(args.iter().cloned());
        self.run_tart(&cmd_args, Duration::from_secs(timeout_secs.max(1)))
            .await
    }

    /// Per-VM VirtioFS staging directory (`<data_dir>/xfer/<backend_ref>`).
    pub fn staging_dir(&self, backend_ref: &str) -> PathBuf {
        self.data_dir.join("xfer").join(backend_ref)
    }

    /// Validated per-VM VirtioFS staging directory (rejects path traversal and unsafe idents).
    pub fn checked_staging_dir(&self, backend_ref: &str) -> Result<PathBuf, RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        Ok(self.staging_dir(backend_ref))
    }

    /// Resize a stopped Tart VM's CPU, memory, and (non-shrinking) disk size.
    pub async fn resize(&self, backend_ref: &str, resources: &Resources) -> Result<(), RpcError> {
        validate_vm_ident(backend_ref, "VM name")?;
        let info = self.tart_get(backend_ref).await?;
        let st = map_tart_state(&info.state, info.running);
        if st == MachineState::Hibernated {
            return Err(RpcError::conflict(
                format!("{backend_ref} is hibernated"),
                Some("Resume it or use Force stop to discard its saved state before resizing."),
            ));
        }
        if st != MachineState::Stopped {
            return Err(RpcError::conflict(
                format!("{backend_ref} must be stopped before resizing"),
                Some("Stop it first."),
            ));
        }
        if resources.vcpus == 0 || resources.memory_mib == 0 {
            return Err(RpcError::invalid(
                "vcpus and memory_mib must both be greater than zero",
                None,
            ));
        }
        if resources.disk_gib > 0 && resources.disk_gib < info.disk_gb {
            return Err(RpcError::invalid(
                format!(
                    "Cannot shrink disk of '{backend_ref}' from {} GiB to {} GiB",
                    info.disk_gb, resources.disk_gib
                ),
                Some("Tart virtual disks can only be grown, not shrunk."),
            ));
        }
        let mut args = vec![
            "set".to_owned(),
            backend_ref.to_owned(),
            "--cpu".to_owned(),
            resources.vcpus.to_string(),
            "--memory".to_owned(),
            resources.memory_mib.to_string(),
        ];
        if resources.disk_gib > info.disk_gb {
            args.push("--disk-size".to_owned());
            args.push(resources.disk_gib.to_string());
        }
        let out = self.run_tart(&args, Duration::from_secs(60)).await?;
        if out.exit_code != 0 {
            return Err(RpcError::backend(
                format!("`tart set {backend_ref}` failed: {}", out.stderr.trim()),
                None,
            ));
        }
        Ok(())
    }

    /// Pre-pull an OCI base image into Tart's local cache.
    pub async fn pre_pull(&self, oci_image: &str) -> Result<(), RpcError> {
        let trimmed = oci_image.trim();
        if trimmed.is_empty()
            || trimmed.len() > 512
            || trimmed.starts_with('-')
            || trimmed
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
        {
            return Err(RpcError::invalid(
                format!("Invalid OCI image reference {oci_image:?}"),
                None,
            ));
        }
        let out = self
            .run_tart(
                &["pull".into(), trimmed.to_owned()],
                Duration::from_mins(30),
            )
            .await?;
        if out.exit_code != 0 {
            return Err(RpcError::backend(
                format!("`tart pull {trimmed}` failed: {}", out.stderr.trim()),
                None,
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn set_test_vnc(&self, backend_ref: &str, addr: Option<SocketAddr>, password: &str) {
        let mut map = lock_unpoison(&self.running);
        match addr {
            Some(addr) => {
                let (_tx, exit_rx) = tokio::sync::watch::channel(false);
                let run_id = self
                    .next_run_id
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                map.insert(
                    backend_ref.to_owned(),
                    VncRuntime {
                        run_id,
                        addr,
                        password: password.to_owned(),
                        kill_tx: None,
                        exit_rx,
                    },
                );
            }
            None => {
                map.remove(backend_ref);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn reboot_rejects_stopped_vm_and_resize_rejects_shrink_or_zero_and_pre_pull_rejects_flags()
     {
        let tmp = tempfile::tempdir().unwrap();
        let runner = process::tests::runner_for_script(
            tmp.path(),
            "fake-tart-validate.sh",
            "#!/bin/sh\n\
             case \"$1\" in\n\
               get)\n\
                 echo '{\"CPU\":4,\"Memory\":8192,\"Disk\":50,\"State\":\"stopped\",\"Running\":false,\"OS\":\"darwin\"}'\n\
                 exit 0\n\
                 ;;\n\
               *) exit 0 ;;\n\
             esac\n",
        );

        let reboot_err = runner.reboot("tl-stopped", 1).await.unwrap_err();
        assert_eq!(reboot_err.code, crate::RpcErrorCode::Conflict);

        let shrink_err = runner
            .resize(
                "tl-stopped",
                &Resources {
                    vcpus: 4,
                    memory_mib: 8192,
                    disk_gib: 30,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(shrink_err.code, crate::RpcErrorCode::Invalid);

        let zero_err = runner
            .resize(
                "tl-stopped",
                &Resources {
                    vcpus: 0,
                    memory_mib: 8192,
                    disk_gib: 50,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(zero_err.code, crate::RpcErrorCode::Invalid);

        for bad_oci in ["", "--insecure", "ghcr.io/foo bar:latest"] {
            let err = runner.pre_pull(bad_oci).await.unwrap_err();
            assert_eq!(err.code, crate::RpcErrorCode::Invalid);
        }
    }
}
