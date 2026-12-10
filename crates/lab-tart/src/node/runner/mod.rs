//! Cirrus Labs Tart CLI runner trait and Apple Silicon macOS implementation.

mod guest;
mod parse;
mod process;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use lab_core::{
    CreateSpec, DiscoveredMachine, ExecOutput, MachineState, OsFamily, Ownership, Resources,
    Snapshot,
};
use time::OffsetDateTime;
use tokio::process::Command;

pub use parse::{
    SNAP_SEPARATOR, TartGetInfo, TartListEntry, is_snapshot_clone, is_vm_limit_error,
    parse_vnc_url_line, snap_vm_name, validate_safe_ident,
};

use parse::map_tart_state;
use process::{VmMetadata, VncRuntime};
pub(crate) use process::{create_private_file, ensure_private_dir};

use crate::hub::lock_unpoison;
use crate::node::config::{NetworkMode, NodeConfig, VncMode};
use crate::protocol::{ConsoleInfo, MAX_MACOS_CONCURRENT_VMS, RpcError};

/// Abstraction over local Tart operations so [`crate::node::client`] is fully unit-testable on Linux.
#[async_trait]
pub trait TartRunner: Send + Sync {
    async fn list(&self, labd_instance_id: &str) -> Result<Vec<DiscoveredMachine>, RpcError>;
    async fn cached_oci_images(&self) -> Vec<String>;
    async fn running_vm_count(&self) -> u32;
    async fn state(&self, backend_ref: &str) -> Result<MachineState, RpcError>;
    async fn create(&self, spec: &CreateSpec, labd_instance_id: &str) -> Result<String, RpcError>;
    async fn start(&self, backend_ref: &str, max_vms: u32) -> Result<(), RpcError>;
    async fn stop(&self, backend_ref: &str, force: bool, timeout_secs: u64)
    -> Result<(), RpcError>;
    async fn reboot(&self, backend_ref: &str) -> Result<(), RpcError>;
    async fn delete(&self, backend_ref: &str) -> Result<(), RpcError>;
    async fn snapshots(&self, backend_ref: &str) -> Result<Vec<Snapshot>, RpcError>;
    async fn snapshot(
        &self,
        backend_ref: &str,
        name: &str,
        description: &str,
    ) -> Result<(), RpcError>;
    async fn revert(&self, backend_ref: &str, name: &str) -> Result<(), RpcError>;
    async fn delete_snapshot(&self, backend_ref: &str, name: &str) -> Result<(), RpcError>;
    async fn console_info(&self, backend_ref: &str) -> Result<ConsoleInfo, RpcError>;
    async fn vnc_endpoint(&self, backend_ref: &str) -> Result<SocketAddr, RpcError>;
    async fn ip_address(&self, backend_ref: &str) -> Result<Option<String>, RpcError>;
    async fn guest_ping(&self, backend_ref: &str) -> Result<bool, RpcError>;
    async fn exec(
        &self,
        backend_ref: &str,
        program: &str,
        args: &[String],
        timeout_secs: u64,
    ) -> Result<ExecOutput, RpcError>;
    async fn push_staged_file(
        &self,
        backend_ref: &str,
        staged_host_path: &Path,
        guest_path: &str,
    ) -> Result<u64, RpcError>;
    async fn pull_to_staged_file(
        &self,
        backend_ref: &str,
        guest_path: &str,
        staged_host_path: &Path,
    ) -> Result<u64, RpcError>;
    fn staging_dir(&self, backend_ref: &str) -> PathBuf;
    fn checked_staging_dir(&self, backend_ref: &str) -> Result<PathBuf, RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        Ok(self.staging_dir(backend_ref))
    }
    async fn screenshot(&self, backend_ref: &str) -> Result<Vec<u8>, RpcError>;
    async fn resize(&self, backend_ref: &str, resources: &Resources) -> Result<(), RpcError>;
    async fn pre_pull(&self, oci_image: &str) -> Result<(), RpcError>;
}

/// Real Tart CLI runner executing `tart` subprocesses on Apple Silicon macOS.
pub struct RealTartRunner {
    tart_bin: String,
    data_dir: PathBuf,
    display: String,
    vnc_mode: VncMode,
    network_mode: NetworkMode,
    running: Arc<Mutex<HashMap<String, VncRuntime>>>,
}

impl RealTartRunner {
    /// Construct a [`RealTartRunner`] from validated [`NodeConfig`].
    pub fn new(config: &NodeConfig) -> Self {
        Self {
            tart_bin: config.tart_bin.clone(),
            data_dir: config.data_dir.clone(),
            display: config.display.clone(),
            vnc_mode: config.vnc_mode,
            network_mode: config.network_mode,
            running: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

#[async_trait]
impl TartRunner for RealTartRunner {
    async fn list(&self, labd_instance_id: &str) -> Result<Vec<DiscoveredMachine>, RpcError> {
        let entries = self.tart_list_raw().await?;
        let mut out = Vec::new();

        for entry in entries {
            if entry.source != "local" || is_snapshot_clone(&entry.name) {
                continue;
            }
            let ownership = match self.read_meta(&entry.name) {
                Some(meta) if meta.instance_id == labd_instance_id => Ownership::Ours,
                Some(_) => {
                    // Owned by a different labd instance (ADR-0003): omit completely.
                    continue;
                }
                None => Ownership::Unmanaged,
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

    async fn cached_oci_images(&self) -> Vec<String> {
        let Ok(entries) = self.tart_list_raw().await else {
            return Vec::new();
        };
        entries
            .into_iter()
            .filter(|e| e.source == "oci")
            .map(|e| e.name)
            .collect()
    }

    async fn running_vm_count(&self) -> u32 {
        let Ok(entries) = self.tart_list_raw().await else {
            return lock_unpoison(&self.running).len() as u32;
        };
        entries
            .into_iter()
            .filter(|e| {
                e.source == "local"
                    && !is_snapshot_clone(&e.name)
                    && (e.running || e.state.eq_ignore_ascii_case("running"))
            })
            .count() as u32
    }

    async fn state(&self, backend_ref: &str) -> Result<MachineState, RpcError> {
        let info = self.tart_get(backend_ref).await?;
        Ok(map_tart_state(&info.state, info.running))
    }

    async fn create(&self, spec: &CreateSpec, labd_instance_id: &str) -> Result<String, RpcError> {
        validate_safe_ident(&spec.backend_name, "backend_name")?;
        let base_image = spec.base_image.as_deref().ok_or_else(|| {
            RpcError::invalid(
                "Tart machine creation requires a base OCI image reference",
                Some("Set `source.oci` on the catalog entry (e.g. ghcr.io/cirruslabs/macos-tahoe-base:latest)."),
            )
        })?;

        let clone_out = self
            .run_tart(
                &[
                    "clone".into(),
                    base_image.to_owned(),
                    spec.backend_name.clone(),
                ],
                Duration::from_mins(25),
            )
            .await?;
        if clone_out.exit_code != 0 {
            return Err(RpcError::backend(
                format!(
                    "`tart clone {base_image} {}` failed: {}",
                    spec.backend_name,
                    clone_out.stderr.trim()
                ),
                Some(
                    "Ensure the Mac node has internet access or pre-pull the OCI image with `tart pull`.",
                ),
            ));
        }

        let current_disk_gb = self
            .tart_get(&spec.backend_name)
            .await
            .map_or(0, |info| info.disk_gb);

        let mut set_args = vec![
            "set".to_owned(),
            spec.backend_name.clone(),
            "--cpu".to_owned(),
            spec.resources.vcpus.to_string(),
            "--memory".to_owned(),
            spec.resources.memory_mib.to_string(),
            "--display".to_owned(),
            self.display.clone(),
        ];
        if spec.resources.disk_gib > current_disk_gb {
            set_args.push("--disk-size".to_owned());
            set_args.push(spec.resources.disk_gib.to_string());
        }
        let set_out = self.run_tart(&set_args, Duration::from_secs(60)).await?;
        if set_out.exit_code != 0 {
            let _ = self
                .run_tart(
                    &["delete".into(), spec.backend_name.clone()],
                    Duration::from_secs(30),
                )
                .await;
            return Err(RpcError::backend(
                format!(
                    "`tart set {}` failed: {}",
                    spec.backend_name,
                    set_out.stderr.trim()
                ),
                None,
            ));
        }

        self.write_meta(
            &spec.backend_name,
            &VmMetadata {
                instance_id: labd_instance_id.to_owned(),
                oci_image: Some(base_image.to_owned()),
                created_at: OffsetDateTime::now_utc(),
            },
        )?;
        Ok(spec.backend_name.clone())
    }

    async fn start(&self, backend_ref: &str, max_vms: u32) -> Result<(), RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        let info = self.tart_get(backend_ref).await?;
        if map_tart_state(&info.state, info.running) == MachineState::Running {
            return Ok(());
        }

        let effective_max = max_vms.clamp(1, MAX_MACOS_CONCURRENT_VMS);
        let active = self.running_vm_count().await;
        if active >= effective_max {
            return Err(RpcError::capacity(
                format!(
                    "the Mac node is at its limit of {effective_max} concurrent macOS VM(s) ({active} already running)"
                ),
                Some("Stop a running macOS machine first."),
            ));
        }

        let runtime = self.spawn_supervised_run(backend_ref).await?;
        lock_unpoison(&self.running).insert(backend_ref.to_owned(), runtime);
        Ok(())
    }

    async fn stop(
        &self,
        backend_ref: &str,
        force: bool,
        timeout_secs: u64,
    ) -> Result<(), RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        let timeout = if force { 1 } else { timeout_secs.max(1) };
        let out = self
            .run_tart(
                &[
                    "stop".into(),
                    "--timeout".into(),
                    timeout.to_string(),
                    backend_ref.to_owned(),
                ],
                Duration::from_secs(timeout.saturating_add(15)),
            )
            .await?;

        let removed = lock_unpoison(&self.running).remove(backend_ref);
        if force
            && let Some(rt) = removed
            && let Some(pid) = rt.child_pid
        {
            let _ = Command::new("kill")
                .args(["-9", &pid.to_string()])
                .status()
                .await;
        }
        if let Ok(dir) = self.checked_staging_dir(backend_ref) {
            let _ = tokio::fs::remove_dir_all(dir).await;
        }

        if out.exit_code != 0 {
            if let Ok(st) = self.state(backend_ref).await
                && st == MachineState::Stopped
            {
                return Ok(());
            }
            return Err(RpcError::backend(
                format!("`tart stop {backend_ref}` failed: {}", out.stderr.trim()),
                Some("Try Force stop."),
            ));
        }
        Ok(())
    }

    async fn reboot(&self, backend_ref: &str) -> Result<(), RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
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
        self.start(backend_ref, MAX_MACOS_CONCURRENT_VMS).await
    }

    async fn delete(&self, backend_ref: &str) -> Result<(), RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        if let Ok(st) = self.state(backend_ref).await
            && st != MachineState::Stopped
        {
            let _ = self.stop(backend_ref, true, 5).await;
        }

        // Remove any APFS copy-on-write snapshot clones associated with this VM.
        if let Ok(entries) = self.tart_list_raw().await {
            let prefix = format!("{backend_ref}{SNAP_SEPARATOR}");
            for e in entries {
                if e.source == "local" && e.name.starts_with(&prefix) {
                    let _ = self
                        .run_tart(&["delete".into(), e.name], Duration::from_secs(30))
                        .await;
                }
            }
        }

        let out = self
            .run_tart(
                &["delete".into(), backend_ref.to_owned()],
                Duration::from_secs(60),
            )
            .await?;
        let _ = tokio::fs::remove_file(self.meta_path(backend_ref)).await;
        let _ = tokio::fs::remove_dir_all(self.snap_dir(backend_ref)).await;
        if let Ok(dir) = self.checked_staging_dir(backend_ref) {
            let _ = tokio::fs::remove_dir_all(dir).await;
        }

        if out.exit_code != 0 {
            let msg = out.stderr.trim();
            if msg.to_ascii_lowercase().contains("does not exist")
                || msg.to_ascii_lowercase().contains("not found")
            {
                return Err(RpcError::not_found(backend_ref));
            }
            return Err(RpcError::backend(
                format!("`tart delete {backend_ref}` failed: {msg}"),
                None,
            ));
        }
        Ok(())
    }

    async fn snapshots(&self, backend_ref: &str) -> Result<Vec<Snapshot>, RpcError> {
        self.snapshots_impl(backend_ref).await
    }

    async fn snapshot(
        &self,
        backend_ref: &str,
        name: &str,
        description: &str,
    ) -> Result<(), RpcError> {
        self.snapshot_impl(backend_ref, name, description).await
    }

    async fn revert(&self, backend_ref: &str, name: &str) -> Result<(), RpcError> {
        self.revert_impl(backend_ref, name).await
    }

    async fn delete_snapshot(&self, backend_ref: &str, name: &str) -> Result<(), RpcError> {
        self.delete_snapshot_impl(backend_ref, name).await
    }

    async fn console_info(&self, backend_ref: &str) -> Result<ConsoleInfo, RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        let map = lock_unpoison(&self.running);
        match map.get(backend_ref) {
            Some(rt) => Ok(ConsoleInfo {
                available: true,
                password: Some(rt.password.clone()),
            }),
            None => Ok(ConsoleInfo {
                available: false,
                password: None,
            }),
        }
    }

    async fn vnc_endpoint(&self, backend_ref: &str) -> Result<SocketAddr, RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        let port = lock_unpoison(&self.running)
            .get(backend_ref)
            .map(|r| r.port)
            .ok_or_else(|| {
                RpcError::conflict(
                    format!("{backend_ref} has no active VNC listener"),
                    Some(
                        "Restart the macOS machine so lab-tart-node can supervise its VNC server.",
                    ),
                )
            })?;
        Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
    }

    async fn ip_address(&self, backend_ref: &str) -> Result<Option<String>, RpcError> {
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

    async fn guest_ping(&self, backend_ref: &str) -> Result<bool, RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        match self.exec(backend_ref, "/usr/bin/true", &[], 5).await {
            Ok(out) => Ok(out.exit_code == 0),
            Err(_) => Ok(false),
        }
    }

    async fn exec(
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

    async fn push_staged_file(
        &self,
        backend_ref: &str,
        staged_host_path: &Path,
        guest_path: &str,
    ) -> Result<u64, RpcError> {
        self.push_staged_file_impl(backend_ref, staged_host_path, guest_path)
            .await
    }

    async fn pull_to_staged_file(
        &self,
        backend_ref: &str,
        guest_path: &str,
        staged_host_path: &Path,
    ) -> Result<u64, RpcError> {
        self.pull_to_staged_file_impl(backend_ref, guest_path, staged_host_path)
            .await
    }

    fn staging_dir(&self, backend_ref: &str) -> PathBuf {
        self.data_dir.join("xfer").join(backend_ref)
    }

    async fn screenshot(&self, backend_ref: &str) -> Result<Vec<u8>, RpcError> {
        self.screenshot_impl(backend_ref).await
    }

    async fn resize(&self, backend_ref: &str, resources: &Resources) -> Result<(), RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        let info = self.tart_get(backend_ref).await?;
        if map_tart_state(&info.state, info.running) != MachineState::Stopped {
            return Err(RpcError::conflict(
                format!("{backend_ref} must be stopped before resizing"),
                Some("Stop it first."),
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

    async fn pre_pull(&self, oci_image: &str) -> Result<(), RpcError> {
        let out = self
            .run_tart(
                &["pull".into(), oci_image.to_owned()],
                Duration::from_mins(30),
            )
            .await?;
        if out.exit_code != 0 {
            return Err(RpcError::backend(
                format!("`tart pull {oci_image}` failed: {}", out.stderr.trim()),
                None,
            ));
        }
        Ok(())
    }
}
