//! Optical media (CD-ROM ISO) listing, live/stopped attach/swap, and eject orchestration.

use lab_core::{
    AttachMediaRequest, AttachedMedia, EjectMediaRequest, ImageKind, ImageState, Job, JobKind,
    LabError, LabResult, Machine, MachineState, ProviderKind,
};
use uuid::Uuid;

use super::{audit, audit_submitted, emit_machine, load_usable, load_visible, node_for_machine};
use crate::auth::CurrentUser;
use crate::db;
use crate::images::{golden, store as image_store};
use crate::state::AppState;

fn ensure_media_supported(m: &Machine) -> LabResult<()> {
    if m.provider != ProviderKind::Libvirt {
        return Err(LabError::unsupported("Optical media (CD-ROM) management"));
    }
    if m.imported {
        return Err(LabError::forbidden(
            format!("{} wasn't created in Testlab", m.name),
            Some("Manage optical drives on imported machines directly on the host."),
        ));
    }
    if !matches!(m.state, MachineState::Running | MachineState::Stopped) {
        return Err(LabError::conflict(
            format!("{} is {}", m.name, db::enc(&m.state)?),
            Some("Wait for it to finish starting or stopping (or resume from hibernation) first."),
        ));
    }
    Ok(())
}

fn validate_target_dev(raw: Option<&str>) -> LabResult<Option<String>> {
    let Some(dev) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let ok =
        dev.len() <= 16 && dev.starts_with("sd") && dev.bytes().all(|b| b.is_ascii_alphanumeric());
    if !ok {
        return Err(LabError::invalid(
            format!("\"{dev}\" isn't a valid optical drive target"),
            Some(
                "Use a SATA device name like \"sda\" or \"sdb\", or omit it for the primary drive.",
            ),
        )
        .on_field("target_dev"));
    }
    Ok(Some(dev.to_owned()))
}

/// List library ISOs currently mounted on machine `id`.
pub async fn list_media(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
) -> LabResult<Vec<AttachedMedia>> {
    let m = load_visible(st, user, id).await?;
    user.check_machine_prefix(&m)?;
    db::list_machine_media(&st.db, m.id).await
}

/// Attach or swap a ready ISO image into a machine's virtual optical drive (`202 Job`).
pub async fn attach_media(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &AttachMediaRequest,
) -> LabResult<Job> {
    let m = load_usable(st, user, id).await?;
    super::not_archived(&m)?;
    ensure_media_supported(&m)?;
    let target_dev = validate_target_dev(req.target_dev.as_deref())?;
    let iso = image_store::get_image(&st.db, req.image_id)
        .await?
        .filter(|r| r.image.kind == ImageKind::Iso)
        .ok_or_else(|| LabError::not_found("That ISO image"))?;
    if iso.image.state != ImageState::Ready {
        return Err(LabError::invalid(
            format!("{} isn't ready yet", iso.image.name),
            Some("Wait for the ISO upload or checksum job to finish on the Images page."),
        )
        .on_field("image_id"));
    }
    st.jobs.ensure_idle(m.id)?;
    let node = node_for_machine(st, &m).await?;
    let provider = node.provider();
    provider.require_media()?;

    let steps = vec![format!("Attaching {} to {}", iso.image.name, m.name)];
    let st2 = st.clone();
    let m2 = m.clone();
    let iso2 = iso.clone();
    let target_dev2 = target_dev.clone();
    let job = st
        .jobs
        .submit_with_steps(
            JobKind::UpdateMedia,
            Some(m.id),
            user.0.id,
            format!("Waiting to attach {} to {}", iso.image.name, m.name),
            steps,
            move |ctx| async move {
                ctx.step(0, Some(0.05)).await?;
                let slot = if let Some(session) = node.v2_session() {
                    let remote = lab_node::RemoteProvider::new(
                        session,
                        node.kind,
                        st2.config.stop_timeout_secs,
                    );
                    let media_ref = golden::image_ref_for_record(&iso2);
                    let bridge = crate::artifacts::JobRpcBridge::start(&ctx, 0, 1);
                    let res = remote
                        .attach_media_remote(
                            &m2.backend_ref,
                            media_ref,
                            target_dev2.as_deref(),
                            bridge.options(),
                        )
                        .await;
                    bridge.finish().await;
                    res?
                } else {
                    provider
                        .require_media()?
                        .attach_media(&m2.backend_ref, &iso2.image.path, target_dev2.as_deref())
                        .await?
                };
                db::upsert_machine_media(
                    &st2.db,
                    m2.id,
                    &slot.target_dev,
                    iso2.image.id,
                    slot.boot_order,
                )
                .await?;
                emit_machine(&st2, m2.id).await?;
                ctx.update(
                    format!("Attached {} ({})", iso2.image.name, slot.target_dev),
                    Some(1.0),
                )
                .await
            },
        )
        .await?;

    audit_submitted(
        st,
        user,
        "machine.media.attach",
        &m,
        serde_json::json!({
            "image_id": iso.image.id,
            "image_name": iso.image.name,
            "target_dev": target_dev,
        }),
        job.id,
    )
    .await;
    Ok(job)
}

/// Eject an ISO from a machine's virtual optical drive (`200 Machine`).
pub async fn eject_media(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: Option<EjectMediaRequest>,
) -> LabResult<Machine> {
    let m = load_usable(st, user, id).await?;
    super::not_archived(&m)?;
    ensure_media_supported(&m)?;
    let target_dev = validate_target_dev(req.as_ref().and_then(|r| r.target_dev.as_deref()))?;
    st.jobs.ensure_idle(m.id)?;
    let node = node_for_machine(st, &m).await?;
    let provider = node.provider();
    let media = provider.require_media()?;

    let slot = media
        .eject_media(&m.backend_ref, target_dev.as_deref())
        .await?;
    db::delete_machine_media_slot(&st.db, m.id, &slot.target_dev).await?;
    emit_machine(st, m.id).await?;

    let mut updated = db::get_machine(&st.db, m.id)
        .await?
        .ok_or_else(|| LabError::not_found("That machine"))?;
    crate::lifecycle::decorate(st, &mut updated);

    audit(
        st,
        user,
        "machine.media.eject",
        &updated,
        serde_json::json!({ "target_dev": slot.target_dev }),
    )
    .await?;
    Ok(updated)
}
