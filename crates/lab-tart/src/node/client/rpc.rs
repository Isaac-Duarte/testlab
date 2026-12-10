//! RPC dispatcher mapping [`NodeRpcOp`] requests to [`TartRunner`] calls.

use crate::node::runner::TartRunner;
use crate::protocol::{NodeRpcOp, NodeRpcResult, RpcError};

pub(super) async fn dispatch_rpc(
    runner: &dyn TartRunner,
    labd_instance_id: &str,
    effective_max_vms: u32,
    op: NodeRpcOp,
) -> Result<NodeRpcResult, RpcError> {
    match op {
        NodeRpcOp::List => runner
            .list(labd_instance_id)
            .await
            .map(NodeRpcResult::Machines),
        NodeRpcOp::State { backend_ref } => runner
            .state(&backend_ref)
            .await
            .map(NodeRpcResult::MachineState),
        NodeRpcOp::Create { spec } => runner
            .create(&spec, labd_instance_id)
            .await
            .map(NodeRpcResult::String),
        NodeRpcOp::Clone { spec } => runner
            .clone_machine(&spec, labd_instance_id)
            .await
            .map(NodeRpcResult::String),
        NodeRpcOp::Start { backend_ref } => runner
            .start(&backend_ref, effective_max_vms)
            .await
            .map(|()| NodeRpcResult::Unit),
        NodeRpcOp::Stop {
            backend_ref,
            force,
            timeout_secs,
        } => runner
            .stop(&backend_ref, force, timeout_secs)
            .await
            .map(|()| NodeRpcResult::Unit),
        NodeRpcOp::Hibernate { backend_ref } => runner
            .hibernate(&backend_ref)
            .await
            .map(|()| NodeRpcResult::Unit),
        NodeRpcOp::DiscardSavedState { backend_ref } => runner
            .discard_saved_state(&backend_ref)
            .await
            .map(|()| NodeRpcResult::Unit),
        NodeRpcOp::Reboot { backend_ref } => runner
            .reboot(&backend_ref)
            .await
            .map(|()| NodeRpcResult::Unit),
        NodeRpcOp::Delete { backend_ref } => runner
            .delete(&backend_ref)
            .await
            .map(|()| NodeRpcResult::Unit),
        NodeRpcOp::Snapshots { backend_ref } => runner
            .snapshots(&backend_ref)
            .await
            .map(NodeRpcResult::Snapshots),
        NodeRpcOp::Snapshot {
            backend_ref,
            name,
            description,
        } => runner
            .snapshot(&backend_ref, &name, &description)
            .await
            .map(|()| NodeRpcResult::Unit),
        NodeRpcOp::Revert { backend_ref, name } => runner
            .revert(&backend_ref, &name)
            .await
            .map(|()| NodeRpcResult::Unit),
        NodeRpcOp::DeleteSnapshot { backend_ref, name } => runner
            .delete_snapshot(&backend_ref, &name)
            .await
            .map(|()| NodeRpcResult::Unit),
        NodeRpcOp::ConsoleInfo { backend_ref } => runner
            .console_info(&backend_ref)
            .await
            .map(NodeRpcResult::Console),
        NodeRpcOp::IpAddress { backend_ref } => runner
            .ip_address(&backend_ref)
            .await
            .map(NodeRpcResult::OptString),
        NodeRpcOp::GuestPing { backend_ref } => runner
            .guest_ping(&backend_ref)
            .await
            .map(NodeRpcResult::Bool),
        NodeRpcOp::Exec {
            backend_ref,
            program,
            args,
            timeout_secs,
        } => runner
            .exec(&backend_ref, &program, &args, timeout_secs)
            .await
            .map(NodeRpcResult::Exec),
        NodeRpcOp::Screenshot { backend_ref } => runner
            .screenshot(&backend_ref)
            .await
            .map(NodeRpcResult::Bytes),
        NodeRpcOp::Resize {
            backend_ref,
            resources,
        } => runner
            .resize(&backend_ref, &resources)
            .await
            .map(|()| NodeRpcResult::Unit),
    }
}
