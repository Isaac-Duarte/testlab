//! APFS copy-on-write cloning, VM hibernation (`tart suspend`), saved-state discard, and
//! hibernated-aware stop helpers for [`RealTartRunner`].

use std::time::Duration;

use lab_core::{CloneSpec, CreateSpec, MachineState};
use time::OffsetDateTime;

use super::parse::{
    is_snapshot_clone, map_tart_state, snap_vm_name, validate_safe_ident, validate_vm_ident,
};
use super::process::VmMetadata;
use super::{RealTartRunner, TartRunner as _};
use crate::{RpcError, RpcErrorCode, lock_unpoison};

/// How long `hibernate` waits for a supervised `tart run` child to exit after `tart suspend` succeeds.
const SUSPEND_CHILD_EXIT_TIMEOUT: Duration = Duration::from_secs(30);

impl RealTartRunner {
    pub(super) async fn create_impl(
        &self,
        spec: &CreateSpec,
        labd_instance_id: &str,
    ) -> Result<String, RpcError> {
        validate_safe_ident(&spec.backend_name, "backend_name")?;
        if is_snapshot_clone(&spec.backend_name) {
            return Err(RpcError::invalid(
                format!(
                    "VM name '{}' must not contain reserved snapshot separator",
                    spec.backend_name
                ),
                None,
            ));
        }
        let base_image = spec.base_image.as_deref().ok_or_else(|| {
            RpcError::invalid(
                "Tart machine creation requires a base OCI image reference",
                Some(
                    "Set `source.oci` on the catalog entry (e.g. ghcr.io/cirruslabs/macos-tahoe-base:latest).",
                ),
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
                cloned_from: None,
                cloned_from_snapshot: None,
                created_at: OffsetDateTime::now_utc(),
            },
        )?;
        Ok(spec.backend_name.clone())
    }

    /// Fork an independent APFS copy-on-write clone from a stopped golden/auth VM or an immutable
    /// offline snapshot (`<source>--snap--<name>`).
    ///
    /// Hygiene & invariants:
    /// - Enforces ADR-0003 instance isolation: refuses cloning a source VM owned by a different
    ///   `labd_instance_id` and rejects reserved `--snap--` identifiers.
    /// - Creates a **stopped** APFS copy-on-write clone (does not consume an Apple `Virtualization.framework`
    ///   running-VM slot; the host-wide cap of `MAX_MACOS_CONCURRENT_VMS = 2` concurrent running
    ///   macOS guests is enforced on `start()`).
    /// - Strips any stale `state.vzvmsave` file and randomizes the clone's MAC address via
    ///   `tart set <target> --random-mac` so parallel clones never collide on DHCP/ARP.
    /// - Writes an isolated atomic ownership sidecar at `<data_dir>/meta/<target>.json` without
    ///   sharing snapshot metadata (`snapshots/<ref>/`) or VirtioFS staging (`xfer/<ref>/`).
    pub(super) async fn clone_machine_impl(
        &self,
        spec: &CloneSpec,
        labd_instance_id: &str,
    ) -> Result<String, RpcError> {
        validate_safe_ident(&spec.source_backend_ref, "source VM name")?;
        validate_safe_ident(&spec.target_backend_name, "target VM name")?;
        if is_snapshot_clone(&spec.source_backend_ref)
            || is_snapshot_clone(&spec.target_backend_name)
        {
            return Err(RpcError::invalid(
                "Clone source and target VM names must not contain reserved snapshot separator",
                None,
            ));
        }
        if let Some(snap) = spec.snapshot.as_deref() {
            validate_safe_ident(snap, "snapshot name")?;
            if is_snapshot_clone(snap) {
                return Err(RpcError::invalid(
                    "Snapshot name must not contain reserved snapshot separator",
                    None,
                ));
            }
        }

        // ADR-0003 isolation: only clone VMs owned by this labd instance (fail-closed on corrupt meta).
        let src_meta = match self.read_meta(&spec.source_backend_ref).await? {
            Some(src_meta) if src_meta.instance_id == labd_instance_id => src_meta,
            Some(src_meta) => {
                return Err(RpcError::forbidden(
                    format!(
                        "'{}' is owned by another Testlab instance ({}) and cannot be cloned",
                        spec.source_backend_ref, src_meta.instance_id
                    ),
                    Some("Only VMs owned by this controller instance may be cloned."),
                ));
            }
            None => {
                return Err(RpcError::forbidden(
                    format!(
                        "'{}' is an unmanaged local Tart VM and cannot be cloned",
                        spec.source_backend_ref
                    ),
                    Some("Only VMs owned by this controller instance may be cloned."),
                ));
            }
        };

        let clone_source = if let Some(snap) = spec.snapshot.as_deref() {
            let snap_ref = snap_vm_name(&spec.source_backend_ref, snap);
            match self.tart_get(&snap_ref).await {
                Ok(_) => snap_ref,
                Err(err) if err.code == RpcErrorCode::NotFound => {
                    return Err(RpcError::not_found(format!(
                        "Snapshot {snap:?} for {}",
                        spec.source_backend_ref
                    )));
                }
                Err(err) => return Err(err),
            }
        } else {
            let info = self.tart_get(&spec.source_backend_ref).await?;
            match map_tart_state(&info.state, info.running) {
                MachineState::Stopped => spec.source_backend_ref.clone(),
                MachineState::Hibernated => {
                    return Err(RpcError::conflict(
                        format!(
                            "{} is hibernated and can't be cloned right now",
                            spec.source_backend_ref
                        ),
                        Some(
                            "Resume and stop it, use Force stop to discard its saved state, or clone from an offline snapshot.",
                        ),
                    ));
                }
                _ => {
                    return Err(RpcError::conflict(
                        format!("{} must be stopped before cloning", spec.source_backend_ref),
                        Some("Stop the macOS machine first, or clone from an offline snapshot."),
                    ));
                }
            }
        };

        let clone_out = self
            .run_tart(
                &[
                    "clone".into(),
                    clone_source.clone(),
                    spec.target_backend_name.clone(),
                ],
                Duration::from_secs(120),
            )
            .await?;
        if clone_out.exit_code != 0 {
            let msg = clone_out.stderr.trim();
            if msg.to_ascii_lowercase().contains("already exists") {
                return Err(RpcError::conflict(
                    format!("a VM called '{}' already exists", spec.target_backend_name),
                    Some("Pick another name."),
                ));
            }
            return Err(RpcError::backend(
                format!(
                    "`tart clone {clone_source} {}` failed: {msg}",
                    spec.target_backend_name
                ),
                None,
            ));
        }

        // Ensure the cloned target starts cleanly as Stopped with no inherited saved memory state.
        let _ = self
            .discard_saved_state_impl(&spec.target_backend_name)
            .await;

        // Always randomize the clone's MAC address (preventing DHCP/ARP collisions across
        // concurrent checkpoint clones) and apply any requested resource overrides.
        let mut set_args = vec![
            "set".to_owned(),
            spec.target_backend_name.clone(),
            "--random-mac".to_owned(),
        ];
        if let Some(res) = &spec.resources {
            let current_disk_gb = self
                .tart_get(&spec.target_backend_name)
                .await
                .map_or(0, |info| info.disk_gb);
            set_args.push("--cpu".to_owned());
            set_args.push(res.vcpus.to_string());
            set_args.push("--memory".to_owned());
            set_args.push(res.memory_mib.to_string());
            if res.disk_gib > current_disk_gb {
                set_args.push("--disk-size".to_owned());
                set_args.push(res.disk_gib.to_string());
            }
        }
        let mut set_out = self.run_tart(&set_args, Duration::from_secs(60)).await?;
        if set_out.exit_code != 0 && is_unknown_random_mac_flag(&set_out.stderr) {
            tracing::warn!(
                vm = %spec.target_backend_name,
                "installed tart CLI does not support `--random-mac`; continuing without explicit MAC randomization"
            );
            set_args.retain(|arg| arg != "--random-mac");
            if set_args.len() > 2 {
                set_out = self.run_tart(&set_args, Duration::from_secs(60)).await?;
            } else {
                set_out.exit_code = 0;
            }
        }
        if set_out.exit_code != 0 {
            let _ = self
                .run_tart(
                    &["delete".into(), spec.target_backend_name.clone()],
                    Duration::from_secs(30),
                )
                .await;
            return Err(RpcError::backend(
                format!(
                    "`tart set {}` failed: {}",
                    spec.target_backend_name,
                    set_out.stderr.trim()
                ),
                None,
            ));
        }

        let inherited_oci = src_meta.oci_image;
        if let Err(err) = self.write_meta(
            &spec.target_backend_name,
            &VmMetadata {
                instance_id: labd_instance_id.to_owned(),
                oci_image: inherited_oci,
                cloned_from: Some(spec.source_backend_ref.clone()),
                cloned_from_snapshot: spec.snapshot.clone(),
                created_at: OffsetDateTime::now_utc(),
            },
        ) {
            let _ = self
                .run_tart(
                    &["delete".into(), spec.target_backend_name.clone()],
                    Duration::from_secs(30),
                )
                .await;
            return Err(err);
        }

        Ok(spec.target_backend_name.clone())
    }

    pub(super) async fn stop_impl(
        &self,
        backend_ref: &str,
        force: bool,
        timeout_secs: u64,
    ) -> Result<(), RpcError> {
        validate_vm_ident(backend_ref, "VM name")?;

        if let Ok(st) = self.state(backend_ref).await {
            if st == MachineState::Hibernated {
                if !force {
                    return Err(RpcError::conflict(
                        format!("{backend_ref} is hibernated"),
                        Some("Start it to resume, or use Force stop to discard its saved state."),
                    ));
                }
                lock_unpoison(&self.running).remove(backend_ref);
                if let Ok(dir) = self.checked_staging_dir(backend_ref) {
                    let _ = tokio::fs::remove_dir_all(dir).await;
                }
                return self.discard_saved_state_impl(backend_ref).await;
            }
            if st == MachineState::Stopped {
                lock_unpoison(&self.running).remove(backend_ref);
                if let Ok(dir) = self.checked_staging_dir(backend_ref) {
                    let _ = tokio::fs::remove_dir_all(dir).await;
                }
                return Ok(());
            }
        }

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
            && let Some(mut rt) = removed
            && let Some(kill_tx) = rt.kill_tx.take()
        {
            // Signal `watch_child` to call `child.start_kill()` on its owned unreaped Child handle
            // instead of spawning `/bin/kill -9 <pid>` (eliminates PID-reuse race).
            let _ = kill_tx.send(());
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                rt.exit_rx.wait_for(|&exited| exited),
            )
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

    pub(super) async fn hibernate_impl(&self, backend_ref: &str) -> Result<(), RpcError> {
        validate_vm_ident(backend_ref, "VM name")?;
        if !self.suspendable {
            return Err(RpcError::unsupported(
                "Hibernating macOS VMs",
                Some("Enable suspendable = true in lab-tart-node.toml."),
            ));
        }

        let info = self.tart_get(backend_ref).await?;
        match map_tart_state(&info.state, info.running) {
            MachineState::Hibernated => return Ok(()),
            MachineState::Running => {}
            _ => {
                return Err(RpcError::conflict(
                    format!("{backend_ref} is not running"),
                    Some("Only running macOS machines can be hibernated."),
                ));
            }
        }

        let out = self
            .run_tart(
                &["suspend".into(), backend_ref.to_owned()],
                Duration::from_secs(120),
            )
            .await?;
        if out.exit_code != 0 {
            let msg = out.stderr.trim();
            let lower = msg.to_ascii_lowercase();
            if lower.contains("no space left") || lower.contains("enospc") {
                return Err(RpcError::capacity(
                    format!("not enough disk space to hibernate '{backend_ref}'"),
                    Some("Free disk space on the Mac node or stop the machine instead."),
                ));
            }
            let hint = if lower.contains("suspendable") {
                Some("Restart the macOS machine so it boots with `--suspendable` enabled.")
            } else {
                None
            };
            return Err(RpcError::backend(
                format!("`tart suspend {backend_ref}` failed: {msg}"),
                hint,
            ));
        }

        let removed = lock_unpoison(&self.running).remove(backend_ref);
        if let Some(mut rt) = removed {
            let _ = tokio::time::timeout(
                SUSPEND_CHILD_EXIT_TIMEOUT,
                rt.exit_rx.wait_for(|&exited| exited),
            )
            .await;
        }
        Ok(())
    }

    pub(super) async fn discard_saved_state_impl(&self, backend_ref: &str) -> Result<(), RpcError> {
        validate_vm_ident(backend_ref, "VM name")?;
        let state_file = self.saved_state_path(backend_ref)?;
        match tokio::fs::remove_file(&state_file).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(RpcError::backend(
                format!(
                    "Couldn't discard saved VM state {}: {e}",
                    state_file.display()
                ),
                None,
            )),
        }
    }
}

fn is_unknown_random_mac_flag(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("--random-mac")
        && (lower.contains("unknown option")
            || lower.contains("unexpected argument")
            || lower.contains("unrecognized option"))
}
