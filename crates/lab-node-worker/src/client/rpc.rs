//! Worker-side [`NodeRpcOp`] dispatcher translating Protocol v2 RPCs onto any [`Provider`] +
//! [`NodeHooks`], streaming progress via [`RpcContext`] without ever logging secrets or argv.

use std::time::Duration;

use lab_core::Provider;

use super::{NodeHooks, RpcContext};
use lab_node_proto::protocol::{ImageRef, NodeRpcOp, NodeRpcResult, RpcError};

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
                .require_machine_ops()
                .map_err(RpcError::from)?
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
            .require_machine_ops()
            .map_err(RpcError::from)?
            .hibernate(&backend_ref)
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
            .require_machine_ops()
            .map_err(RpcError::from)?
            .resize(&backend_ref, &resources)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),

        NodeRpcOp::Snapshots { backend_ref } => provider
            .require_snapshots()
            .map_err(RpcError::from)?
            .snapshots(&backend_ref)
            .await
            .map(NodeRpcResult::Snapshots)
            .map_err(RpcError::from),
        NodeRpcOp::Snapshot {
            backend_ref,
            name,
            description,
        } => provider
            .require_snapshots()
            .map_err(RpcError::from)?
            .snapshot(&backend_ref, &name, &description)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::Revert { backend_ref, name } => provider
            .require_snapshots()
            .map_err(RpcError::from)?
            .revert(&backend_ref, &name)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::DeleteSnapshot { backend_ref, name } => provider
            .require_snapshots()
            .map_err(RpcError::from)?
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
            .require_guest()
            .map_err(RpcError::from)?
            .guest_ping(&backend_ref)
            .await
            .map(NodeRpcResult::Bool)
            .map_err(RpcError::from),
        NodeRpcOp::SyncTime { backend_ref } => provider
            .require_guest()
            .map_err(RpcError::from)?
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
                .require_guest()
                .map_err(RpcError::from)?
                .exec(&backend_ref, &program, &args, timeout)
                .await
                .map(NodeRpcResult::Exec)
                .map_err(RpcError::from)
        }
        NodeRpcOp::Screenshot { backend_ref } => provider
            .require_cua()
            .map_err(RpcError::from)?
            .screenshot(&backend_ref)
            .await
            .map(NodeRpcResult::Bytes)
            .map_err(RpcError::from),
        NodeRpcOp::SendKey {
            backend_ref,
            keycodes,
        } => provider
            .require_cua()
            .map_err(RpcError::from)?
            .send_key(&backend_ref, &keycodes)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::SendKeySequence {
            backend_ref,
            steps,
            default_delay_ms,
        } => provider
            .require_cua()
            .map_err(RpcError::from)?
            .send_key_sequence(&backend_ref, &steps, default_delay_ms)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::SendMouseSequence { backend_ref, steps } => provider
            .require_cua()
            .map_err(RpcError::from)?
            .send_mouse_sequence(&backend_ref, &steps)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::DisplayGeometry { backend_ref } => provider
            .require_cua()
            .map_err(RpcError::from)?
            .display_geometry(&backend_ref)
            .await
            .map(NodeRpcResult::DisplayGeometry)
            .map_err(RpcError::from),
        NodeRpcOp::ReleaseAllInputs { backend_ref } => provider
            .require_cua()
            .map_err(RpcError::from)?
            .release_all_inputs(&backend_ref)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::ExecuteGuestAct { backend_ref, req } => provider
            .require_cua()
            .map_err(RpcError::from)?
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
            .require_network()
            .map_err(RpcError::from)?
            .nic(&backend_ref)
            .await
            .map(NodeRpcResult::Nic)
            .map_err(RpcError::from),
        NodeRpcOp::ApplyNetwork { backend_ref, plan } => provider
            .apply_network_or_normal(&backend_ref, &plan)
            .await
            .map(NodeRpcResult::Nic)
            .map_err(RpcError::from),

        NodeRpcOp::ListMedia { backend_ref } => provider
            .require_media()
            .map_err(RpcError::from)?
            .list_media(&backend_ref)
            .await
            .map(NodeRpcResult::MediaSlots)
            .map_err(RpcError::from),
        NodeRpcOp::AttachMedia {
            backend_ref,
            media,
            target_dev,
        } => {
            if let Some(slot) = hooks
                .attach_media_remote(&backend_ref, &media, target_dev.as_deref(), ctx)
                .await?
            {
                return Ok(NodeRpcResult::MediaSlot(slot));
            }
            let iso_path = match &media {
                ImageRef::LocalPath { path } => path.as_str(),
                ImageRef::Oci { .. } => {
                    return Err(RpcError::unsupported(
                        "Attaching an OCI image as optical media",
                        Some("Attach an ISO artifact or local ISO file instead."),
                    ));
                }
                ImageRef::Artifact { sha256, .. } => {
                    return Err(RpcError::unsupported(
                        format!("Resolving content-addressed ISO media {sha256}"),
                        Some("Configure a node artifact cache handler for ImageRef::Artifact."),
                    ));
                }
            };
            provider
                .require_media()
                .map_err(RpcError::from)?
                .attach_media(&backend_ref, iso_path, target_dev.as_deref())
                .await
                .map(NodeRpcResult::MediaSlot)
                .map_err(RpcError::from)
        }
        NodeRpcOp::EjectMedia {
            backend_ref,
            target_dev,
        } => provider
            .require_media()
            .map_err(RpcError::from)?
            .eject_media(&backend_ref, target_dev.as_deref())
            .await
            .map(NodeRpcResult::MediaSlot)
            .map_err(RpcError::from),

        NodeRpcOp::EnsureImage { image } => {
            hooks.ensure_image(&image, ctx).await?;
            Ok(NodeRpcResult::Unit)
        }
        NodeRpcOp::EvictImage { sha256 } => hooks
            .evict_image(&sha256, ctx)
            .await
            .map(NodeRpcResult::Bool),
        NodeRpcOp::EvictCache {
            sha256s,
            all_unused,
        } => hooks
            .evict_cache(&sha256s, all_unused, ctx)
            .await
            .map(NodeRpcResult::EvictCache),
        NodeRpcOp::Doctor => hooks.doctor(ctx).await.map(NodeRpcResult::Doctor),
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
            .require_archive()
            .map_err(RpcError::from)?
            .export_size(&backend_ref)
            .await
            .map(NodeRpcResult::U64)
            .map_err(RpcError::from),
        NodeRpcOp::RemoveExported { backend_ref } => provider
            .require_archive()
            .map_err(RpcError::from)?
            .remove_exported(&backend_ref)
            .await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from),
        NodeRpcOp::DiscardExport { export } => match provider.as_archive() {
            Some(arch) => arch
                .discard_export(&export)
                .await
                .map(|()| NodeRpcResult::Unit)
                .map_err(RpcError::from),
            None => Ok(NodeRpcResult::Unit),
        },

        NodeRpcOp::StageUpdate {
            update_id,
            target_version,
            retry_failed,
        } => hooks
            .stage_update(update_id, &target_version, retry_failed, ctx)
            .await
            .map(NodeRpcResult::UpdateStaged),
        NodeRpcOp::ApplyUpdate {
            update_id,
            target_version,
            expected_sha256,
            restart_delay_ms,
        } => hooks
            .apply_update(
                update_id,
                &target_version,
                &expected_sha256,
                restart_delay_ms,
                ctx,
            )
            .await
            .map(NodeRpcResult::UpdateApplying),
        NodeRpcOp::ConfirmUpdate { update_id } => {
            hooks.confirm_update(update_id, ctx).await?;
            Ok(NodeRpcResult::Unit)
        }
        NodeRpcOp::RollbackUpdate { update_id, reason } => {
            hooks.rollback_update(update_id, &reason, ctx).await?;
            Ok(NodeRpcResult::Unit)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use async_trait::async_trait;
    use lab_core::doctor::{CheckResult, Status};
    use lab_core::{
        ConsoleEndpoint, CreateSpec, DiscoveredMachine, LabError, LabResult, MachineState,
        NodeDoctorResponse, Provider, ProviderKind,
    };
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::artifacts::ArtifactNodeHooks;
    use crate::cache::{
        ArtifactCacheConfig, ArtifactClientConfig, ArtifactHttpClients, NodeArtifactCache,
    };

    struct DummyProvider;

    #[async_trait]
    impl Provider for DummyProvider {
        fn kind(&self) -> ProviderKind {
            ProviderKind::Libvirt
        }
        async fn list(&self) -> LabResult<Vec<DiscoveredMachine>> {
            Ok(Vec::new())
        }
        async fn state(&self, _r: &str) -> LabResult<MachineState> {
            Ok(MachineState::Stopped)
        }
        async fn create(&self, _spec: &CreateSpec) -> LabResult<String> {
            Err(LabError::unsupported("create"))
        }
        async fn start(&self, _r: &str) -> LabResult<()> {
            Err(LabError::unsupported("start"))
        }
        async fn stop(&self, _r: &str, _f: bool) -> LabResult<()> {
            Err(LabError::unsupported("stop"))
        }
        async fn reboot(&self, _r: &str) -> LabResult<()> {
            Err(LabError::unsupported("reboot"))
        }
        async fn delete(&self, _r: &str) -> LabResult<()> {
            Err(LabError::unsupported("delete"))
        }
        async fn consoles(&self, _r: &str) -> LabResult<Vec<ConsoleEndpoint>> {
            Ok(Vec::new())
        }
        async fn ip_address(&self, _r: &str) -> LabResult<Option<String>> {
            Ok(None)
        }
    }

    struct TestDoctorHook;

    #[async_trait]
    impl NodeHooks for TestDoctorHook {
        async fn doctor(&self, _ctx: &RpcContext) -> Result<NodeDoctorResponse, RpcError> {
            Ok(NodeDoctorResponse::from_checks(
                "node-test-1",
                vec![CheckResult {
                    id: "kvm".into(),
                    title: "KVM".into(),
                    status: Status::Pass,
                    detail: "/dev/kvm accessible".into(),
                    fix: None,
                }],
                time::OffsetDateTime::now_utc(),
            ))
        }
    }

    #[tokio::test]
    async fn dispatch_rpc_handles_doctor_and_evict_cache_through_artifact_hooks() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = Arc::new(NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path())));
        std::fs::create_dir_all(cache.cache_dir()).unwrap();

        let sha_unused = "a".repeat(64);
        let sha_in_use = "b".repeat(64);
        let p_unused = cache.artifact_path(&sha_unused, "qcow2").unwrap();
        let p_in_use = cache.artifact_path(&sha_in_use, "qcow2").unwrap();
        std::fs::write(&p_unused, [1u8; 4096]).unwrap();
        std::fs::write(&p_in_use, [2u8; 8192]).unwrap();

        let in_use_path = p_in_use.clone();
        let scanner = Arc::new(move || {
            let mut paths = HashSet::new();
            paths.insert(in_use_path.clone());
            Ok((paths, HashSet::new()))
        });
        let mut client_cfg = ArtifactClientConfig::new("http://127.0.0.1:9", "labnode_tok");
        client_cfg.insecure_http = true;
        let clients = Arc::new(ArtifactHttpClients::new(client_cfg).unwrap());

        let provider: Arc<dyn Provider> = Arc::new(DummyProvider);
        let hooks = ArtifactNodeHooks::new(
            Arc::new(TestDoctorHook),
            provider.clone(),
            clients,
            cache,
            tmp.path().join("machines"),
            tmp.path().join("staging"),
            None,
            scanner,
        );

        let (tx, _rx) = mpsc::channel(8);
        let ctx = RpcContext::new(1, tx, CancellationToken::new());

        // 1. NodeRpcOp::Doctor forwards through ArtifactNodeHooks to inner hook.
        let doc_res = dispatch_rpc(provider.as_ref(), &hooks, NodeRpcOp::Doctor, &ctx)
            .await
            .unwrap();
        match doc_res {
            NodeRpcResult::Doctor(resp) => {
                assert_eq!(resp.node_id, "node-test-1");
                assert_eq!(resp.exit_code, 0);
                assert_eq!(resp.checks.len(), 1);
                assert_eq!(resp.checks[0].id, "kvm");
            }
            other => panic!("expected Doctor result, got {other:?}"),
        }

        // 2. NodeRpcOp::EvictCache evicts unused digest and preserves in-use backing file.
        let evict_res = dispatch_rpc(
            provider.as_ref(),
            &hooks,
            NodeRpcOp::EvictCache {
                sha256s: Vec::new(),
                all_unused: true,
            },
            &ctx,
        )
        .await
        .unwrap();
        match evict_res {
            NodeRpcResult::EvictCache(resp) => {
                assert_eq!(resp.evicted, vec![sha_unused]);
                assert_eq!(resp.skipped_in_use, vec![sha_in_use]);
                assert_eq!(resp.freed_bytes, 4096);
            }
            other => panic!("expected EvictCache result, got {other:?}"),
        }
        assert!(!p_unused.exists());
        assert!(p_in_use.exists());
    }
}
