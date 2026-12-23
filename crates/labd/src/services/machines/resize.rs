//! Machine CPU/RAM/disk resize service and optional stop → resize → start → expand job runner.

use std::sync::Arc;
use std::time::Duration;

use lab_core::{
    Job, JobKind, LabError, LabResult, Machine, MachineState, Provider, ResizeMachineRequest,
    Resources,
};
use uuid::Uuid;

use super::admission::{
    check_disk_quota, check_group_disk_quota, check_group_running_quota_n, check_minimum,
    check_running_quota,
};
use super::scheduler;
use super::{
    AuditedJobSpec, FORCE_STOP_HINT, audited_job, emit_machine, load_manageable, node_for_machine,
    not_archived, not_while_transient, refresh_state, set_state,
};
use crate::auth::CurrentUser;
use crate::db;
use crate::jobs::JobCtx;
use crate::state::AppState;

pub async fn resize_machine(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &ResizeMachineRequest,
) -> LabResult<Job> {
    let m = load_manageable(st, user, id, "resize this machine").await?;
    not_archived(&m)?;
    if m.imported {
        return Err(LabError::forbidden(
            "Imported machines can't be resized from Testlab",
            Some("Resize it on the host with virt-manager or virsh."),
        ));
    }
    st.jobs.ensure_idle(id)?;
    not_while_transient(&m)?;

    let target = Resources {
        vcpus: req.vcpus.unwrap_or(m.resources.vcpus),
        memory_mib: req.memory_mib.unwrap_or(m.resources.memory_mib),
        disk_gib: req.disk_gib.unwrap_or(m.resources.disk_gib),
    };
    if target == m.resources {
        return Err(LabError::invalid(
            "Nothing to change",
            Some("Pick a different CPU, memory, or disk size."),
        ));
    }
    if !(1..=64).contains(&target.vcpus) {
        return Err(LabError::invalid("vCPUs must be between 1 and 64", None).on_field("vcpus"));
    }
    if !(512..=262_144).contains(&target.memory_mib) {
        return Err(
            LabError::invalid("Memory must be between 512 MiB and 256 GiB", None)
                .on_field("memory_mib"),
        );
    }
    if !(8..=4096).contains(&target.disk_gib) {
        return Err(
            LabError::invalid("Disk must be between 8 GiB and 4 TiB", None).on_field("disk_gib"),
        );
    }
    if target.disk_gib < m.resources.disk_gib {
        return Err(LabError::invalid(
            format!(
                "Disk size can only grow (currently {} GiB, asked for {} GiB)",
                m.resources.disk_gib, target.disk_gib
            ),
            Some("Keep the disk at its current size or make it larger."),
        )
        .on_field("disk_gib"));
    }
    check_minimum(&m.os_variant, &target)?;

    let node = node_for_machine(st, &m).await?;
    let provider = node.provider();
    let disk_grew = target.disk_gib > m.resources.disk_gib;
    let restart = match m.state {
        MachineState::Stopped => false,
        MachineState::Running => {
            if !req.restart {
                return Err(LabError::conflict(
                    "This machine is running",
                    Some("Stop it first, or choose Stop, resize & start (restart: true)."),
                ));
            }
            true
        }
        MachineState::Hibernated => {
            return Err(LabError::conflict(
                format!("{} is hibernated", m.name),
                Some(
                    "Resume and stop it, or use Force stop to discard its saved state before resizing.",
                ),
            ));
        }
        _ => {
            return Err(LabError::conflict(
                format!("{} must be stopped before resizing", m.name),
                Some("Stop the machine first."),
            ));
        }
    };

    if disk_grew || restart {
        let _placement = st.scheduler_lock.lock().await;
        let owner = db::get_user(&st.db, m.owner_id)
            .await?
            .ok_or_else(|| LabError::not_found("The machine's owner"))?;
        let owned = db::list_owned_machines(&st.db, owner.id).await?;
        if disk_grew {
            let delta = Resources {
                disk_gib: target.disk_gib - m.resources.disk_gib,
                ..target.clone()
            };
            check_disk_quota(&owner, user, &owned, &delta)?;
            if let Some(gid) = m.group_id {
                check_group_disk_quota(&st.db, gid, target.disk_gib, Some(m.id)).await?;
            }
        }
        if restart {
            check_running_quota(&owner, user, &owned, Some(m.id), &target)?;
            if let Some(gid) = m.group_id {
                check_group_running_quota_n(&st.db, gid, Some(m.id), &target, 1).await?;
            }
            if target.memory_mib > m.resources.memory_mib {
                scheduler::admit_node(
                    st,
                    &node,
                    target.memory_mib - m.resources.memory_mib,
                    0,
                    0,
                    Some(m.id),
                )
                .await?;
            }
        }
    }

    let prev_pending = db::get_disk_expand_pending(&st.db, id).await?;
    let needs_expand = disk_grew || prev_pending;
    let steps = if restart {
        let mut s = vec![
            "Stopping machine".to_owned(),
            "Resizing machine".to_owned(),
            "Starting machine".to_owned(),
        ];
        if needs_expand {
            s.push("Expanding disk".to_owned());
        }
        s
    } else {
        vec!["Resizing machine".to_owned()]
    };

    let detail = serde_json::json!({
        "from": {
            "vcpus": m.resources.vcpus,
            "memory_mib": m.resources.memory_mib,
            "disk_gib": m.resources.disk_gib,
        },
        "to": {
            "vcpus": target.vcpus,
            "memory_mib": target.memory_mib,
            "disk_gib": target.disk_gib,
        },
        "restart": req.restart,
    });

    let (st2, m2) = (st.clone(), m.clone());
    let stop_limit = Duration::from_secs(st.config.stop_timeout_secs);
    audited_job(
        st,
        user,
        AuditedJobSpec {
            kind: JobKind::ResizeMachine,
            machine: &m,
            message: format!("Waiting to resize {}", m.name),
            steps,
            action: "machine.resize",
            detail,
        },
        move |ctx| {
            run_resize(
                st2,
                ctx,
                provider,
                m2,
                target,
                restart,
                needs_expand,
                stop_limit,
            )
        },
    )
    .await
}

/// Resize a machine's resources; when `restart` is true, gracefully stop first, resize,
/// start again, and expand the guest filesystem if the virtual disk grew (or was pending).
#[expect(
    clippy::too_many_arguments,
    reason = "internal job runner carrying validated resize inputs"
)]
async fn run_resize(
    st: AppState,
    ctx: JobCtx,
    provider: Arc<dyn Provider>,
    m: Machine,
    target: Resources,
    restart: bool,
    needs_expand: bool,
    stop_limit: Duration,
) -> LabResult<()> {
    if !restart {
        ctx.step(0, Some(0.2)).await?;
        let res = match provider.require_machine_ops() {
            Ok(ops) => ops.resize(&m.backend_ref, &target).await,
            Err(e) => Err(e),
        };
        if let Err(e) = res {
            let _ = refresh_state(&st, &provider, &m, m.state).await;
            return Err(e);
        }
        db::update_machine_resources(&st.db, m.id, &target, needs_expand).await?;
        st.ui_epochs.invalidate(m.id);
        st.display_geometry_cache.invalidate(m.id);
        emit_machine(&st, m.id).await?;
        return ctx.update(format!("Resized {}", m.name), Some(1.0)).await;
    }

    // Step 0: graceful stop.
    ctx.step(0, Some(0.1)).await?;
    set_state(&st, m.id, MachineState::Stopping, m.ip_address.as_deref()).await?;
    let stop_res =
        match tokio::time::timeout(stop_limit, provider.stop(&m.backend_ref, false)).await {
            Ok(r) => r,
            Err(_) => Err(LabError::conflict(
                format!(
                    "{} didn't shut down within {}s",
                    m.name,
                    stop_limit.as_secs()
                ),
                Some(FORCE_STOP_HINT),
            )),
        };
    let now = refresh_state(&st, &provider, &m, MachineState::Unknown).await?;
    st.ui_epochs.invalidate(m.id);
    st.display_geometry_cache.invalidate(m.id);
    match stop_res {
        Ok(()) => {}
        Err(e) if now.state != MachineState::Stopped => {
            return Err(LabError::Conflict {
                message: e.to_string(),
                hint: Some(FORCE_STOP_HINT.into()),
            });
        }
        Err(e) => return Err(e),
    }

    // Step 1: apply new resources on the stopped VM and persist them.
    ctx.step(1, None).await?;
    let res = match provider.require_machine_ops() {
        Ok(ops) => ops.resize(&m.backend_ref, &target).await,
        Err(e) => Err(e),
    };
    if let Err(e) = res {
        let _ = refresh_state(&st, &provider, &m, MachineState::Stopped).await;
        return Err(e);
    }
    db::update_machine_resources(&st.db, m.id, &target, needs_expand).await?;
    emit_machine(&st, m.id).await?;

    // Step 2: re-admit under scheduler_lock, start the VM back up, reapply network conditions,
    // and wait for the guest agent. Both remote worker heartbeats (`running_vms` / `mem_avail`)
    // and local probes may still reflect the pre-stop snapshot right after Step 0, so re-verify
    // the positive RAM delta in-place (`add_slots = 0`) while holding `scheduler_lock` around
    // the transition to `Starting`.
    ctx.step(2, None).await?;
    {
        let _placement = st.scheduler_lock.lock().await;
        if target.memory_mib > m.resources.memory_mib {
            let node = node_for_machine(&st, &m).await?;
            scheduler::admit_node(
                &st,
                &node,
                target.memory_mib - m.resources.memory_mib,
                0,
                0,
                Some(m.id),
            )
            .await?;
        }
        set_state(&st, m.id, MachineState::Starting, None).await?;
    }
    if let Err(e) = crate::wifi::sync_machine_strict(&st, m.id, Some(&ctx)).await {
        let _ = refresh_state(&st, &provider, &m, MachineState::Stopped).await;
        return Err(e);
    }
    if let Err(e) = provider.start(&m.backend_ref).await {
        let _ = refresh_state(&st, &provider, &m, MachineState::Stopped).await;
        return Err(e);
    }
    refresh_state(&st, &provider, &m, MachineState::Running).await?;
    crate::netcond::after_boot(&st, m.id, Some(&ctx), false).await;
    crate::battery::sync_machine(&st, m.id, Some(&ctx)).await;
    let _ = crate::packs::store::clear_deferred_start_for_machine(&st.db, m.id).await?;
    let ready_limit = Duration::from_secs(st.config.ready_timeout_secs);
    if !ready_limit.is_zero() && crate::guest::expects_agent(&st, &m).await {
        let took = crate::guest::wait_up(&ctx, &provider, &m, ready_limit, None, 0.7).await?;
        let _ = refresh_state(&st, &provider, &m, MachineState::Running).await;
        ctx.log(format!(
            "{} answered after {} s",
            crate::guest::os_word(m.os),
            took.as_secs()
        ))
        .await?;
        crate::packs::health::after_boot(&st, &provider, m.id).await;
    }

    // Step 3 (when disk grew or expansion was pending): expand guest partition & filesystem.
    if needs_expand {
        ctx.step(3, None).await?;
        if crate::guest::expand_disk(&ctx, &provider, &m).await? {
            db::set_disk_expand_pending(&st.db, m.id, false).await?;
        }
    }

    ctx.update(format!("Resized and restarted {}", m.name), Some(1.0))
        .await
}
