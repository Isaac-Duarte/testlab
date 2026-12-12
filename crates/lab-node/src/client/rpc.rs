//! Worker-side [`NodeRpcOp`] dispatcher translating Protocol v2 RPCs onto any [`Provider`] +
//! [`NodeHooks`], streaming progress via [`RpcContext`] without ever logging secrets or argv.

use std::time::Duration;

use lab_core::Provider;

use super::{NodeHooks, RpcContext};
use crate::protocol::{NodeRpcOp, NodeRpcResult, RpcError};

pub(super) async fn dispatch_rpc(
    provider: &dyn Provider,
    hooks: &dyn NodeHooks,
    op: NodeRpcOp,
    ctx: &RpcContext,
) -> Result<NodeRpcResult, RpcError> {
    match op {
        NodeRpcOp::List => provider
            .list()
            .await
            .map(NodeRpcResult::Machines)
            .map_err(RpcError::from),
        NodeRpcOp::State { backend_ref } => provider
            .state(&backend_ref)
            .await
            .map(NodeRpcResult::MachineState)
            .map_err(RpcError::from),
        NodeRpcOp::Claim { backend_ref } => provider
            .claim(&backend_ref)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::DomainStats => provider
            .domain_stats()
            .await
            .map(NodeRpcResult::DomainStats)
            .map_err(RpcError::from),

        NodeRpcOp::Create { spec } => {
            if let Some(created) = hooks.create_remote(&spec, ctx).await? {
                return Ok(NodeRpcResult::String(created));
            }
            let local_spec = spec.try_into_local_create_spec()?;
            provider
                .create(&local_spec)
                .await
                .map(NodeRpcResult::String)
                .map_err(RpcError::from)
        }
        NodeRpcOp::Clone { spec } => {
            let progress_ctx = ctx.clone();
            let progress_cb = move |p: f32| {
                progress_ctx.try_progress(p);
            };
            provider
                .clone_machine(&spec, &progress_cb)
                .await
                .map(NodeRpcResult::String)
                .map_err(RpcError::from)
        }
        NodeRpcOp::Start { backend_ref } => provider
            .start(&backend_ref)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::Stop {
            backend_ref, force, ..
        } => provider
            .stop(&backend_ref, force)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::Hibernate { backend_ref } => provider
            .hibernate(&backend_ref)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::DiscardSavedState { backend_ref } => provider
            .discard_saved_state(&backend_ref)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::Reboot { backend_ref } => provider
            .reboot(&backend_ref)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::Delete { backend_ref } => provider
            .delete(&backend_ref)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::Resize {
            backend_ref,
            resources,
        } => provider
            .resize(&backend_ref, &resources)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),

        NodeRpcOp::Snapshots { backend_ref } => provider
            .snapshots(&backend_ref)
            .await
            .map(NodeRpcResult::Snapshots)
            .map_err(RpcError::from),
        NodeRpcOp::Snapshot {
            backend_ref,
            name,
            description,
        } => provider
            .snapshot(&backend_ref, &name, &description)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::Revert { backend_ref, name } => provider
            .revert(&backend_ref, &name)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::DeleteSnapshot { backend_ref, name } => provider
            .delete_snapshot(&backend_ref, &name)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),

        NodeRpcOp::IpAddress { backend_ref } => provider
            .ip_address(&backend_ref)
            .await
            .map(NodeRpcResult::OptString)
            .map_err(RpcError::from),
        NodeRpcOp::GuestPing { backend_ref } => provider
            .guest_ping(&backend_ref)
            .await
            .map(NodeRpcResult::Bool)
            .map_err(RpcError::from),
        NodeRpcOp::SyncTime { backend_ref } => provider
            .sync_time(&backend_ref)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::Exec {
            backend_ref,
            program,
            args,
            timeout_secs,
        } => {
            let timeout = (timeout_secs > 0).then(|| Duration::from_secs(timeout_secs));
            provider
                .exec(&backend_ref, &program, &args, timeout)
                .await
                .map(NodeRpcResult::Exec)
                .map_err(RpcError::from)
        }
        NodeRpcOp::Screenshot { backend_ref } => provider
            .screenshot(&backend_ref)
            .await
            .map(NodeRpcResult::Bytes)
            .map_err(RpcError::from),
        NodeRpcOp::SendKey {
            backend_ref,
            keycodes,
        } => provider
            .send_key(&backend_ref, &keycodes)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::SendMouse {
            backend_ref,
            events,
        } => provider
            .send_mouse(&backend_ref, &events)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::SendKeySequence {
            backend_ref,
            steps,
            default_delay_ms,
        } => provider
            .send_key_sequence(&backend_ref, &steps, default_delay_ms)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::SendMouseSequence { backend_ref, steps } => provider
            .send_mouse_sequence(&backend_ref, &steps)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::DisplayGeometry { backend_ref } => provider
            .display_geometry(&backend_ref)
            .await
            .map(NodeRpcResult::DisplayGeometry)
            .map_err(RpcError::from),
        NodeRpcOp::ReleaseAllInputs { backend_ref } => provider
            .release_all_inputs(&backend_ref)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::ExecuteGuestAct { backend_ref, req } => provider
            .execute_guest_act(&backend_ref, &req)
            .await
            .map(NodeRpcResult::GuestAct)
            .map_err(RpcError::from),

        NodeRpcOp::Consoles { backend_ref } => provider
            .consoles(&backend_ref)
            .await
            .map(NodeRpcResult::Consoles)
            .map_err(RpcError::from),

        NodeRpcOp::Nic { backend_ref } => provider
            .nic(&backend_ref)
            .await
            .map(NodeRpcResult::Nic)
            .map_err(RpcError::from),
        NodeRpcOp::ApplyNetwork { backend_ref, plan } => provider
            .apply_network(&backend_ref, &plan)
            .await
            .map(NodeRpcResult::Nic)
            .map_err(RpcError::from),

        NodeRpcOp::EnsureImage { image } => {
            hooks.ensure_image(&image, ctx).await?;
            Ok(NodeRpcResult::Unit)
        }
        NodeRpcOp::FlattenAndUpload {
            backend_ref,
            upload,
        } => hooks
            .flatten_and_upload(&backend_ref, &upload, ctx)
            .await
            .map(NodeRpcResult::Uploaded),
        NodeRpcOp::ExportAndUpload {
            backend_ref,
            upload,
        } => hooks
            .export_and_upload(&backend_ref, &upload, ctx)
            .await
            .map(NodeRpcResult::Uploaded),
        NodeRpcOp::ImportFromArtifact {
            export,
            artifact,
            base_image,
        } => hooks
            .import_from_artifact(&export, &artifact, base_image.as_ref(), ctx)
            .await
            .map(NodeRpcResult::String),
        NodeRpcOp::ExportSize { backend_ref } => provider
            .export_size(&backend_ref)
            .await
            .map(NodeRpcResult::U64)
            .map_err(RpcError::from),
        NodeRpcOp::RemoveExported { backend_ref } => provider
            .remove_exported(&backend_ref)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::DiscardExport { export } => provider
            .discard_export(&export)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
    }
}
