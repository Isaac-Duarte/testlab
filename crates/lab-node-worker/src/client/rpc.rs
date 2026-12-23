//! Worker-side [`NodeRpcOp`] dispatcher translating Protocol v2 RPCs onto any [`Provider`] +
//! [`NodeHooks`], streaming progress via [`RpcContext`] without ever logging secrets or argv.

use std::time::Duration;

use lab_core::Provider;

use super::{DoctorHook, NodeHooks, RpcContext, UpdateHook};
use lab_node_proto::protocol::{ImageRef, NodeRpcOp, NodeRpcResult, RpcError};

macro_rules! rpc_map {
    ($fut:expr, Unit) => {
        $fut.await
            .map(|()| NodeRpcResult::Unit)
            .map_err(RpcError::from)
    };
    ($fut:expr, $variant:ident) => {
        $fut.await
            .map(NodeRpcResult::$variant)
            .map_err(RpcError::from)
    };
}

macro_rules! sub_rpc {
    ($provider:expr, $req:ident, $method:ident ( $($arg:expr),* ), $res:ident) => {
        rpc_map!($provider.$req().map_err(RpcError::from)?.$method($($arg),*), $res)
    };
}

pub(super) async fn dispatch_rpc(
    provider: &dyn Provider,
    hooks: &dyn NodeHooks,
    doctor_hook: Option<&dyn DoctorHook>,
    update_hook: Option<&dyn UpdateHook>,
    op: NodeRpcOp,
    ctx: &RpcContext,
) -> Result<NodeRpcResult, RpcError> {
    match op {
        NodeRpcOp::List => rpc_map!(provider.list(), Machines),
        NodeRpcOp::State { backend_ref } => rpc_map!(provider.state(&backend_ref), MachineState),
        NodeRpcOp::Claim { backend_ref } => rpc_map!(provider.claim(&backend_ref), Unit),
        NodeRpcOp::DomainStats => rpc_map!(provider.domain_stats(), DomainStats),

        NodeRpcOp::Create { spec } => {
            if let Some(created) = hooks.create_remote(&spec, ctx).await? {
                return Ok(NodeRpcResult::String(created));
            }
            let local_spec = spec.try_into_local_create_spec()?;
            rpc_map!(provider.create(&local_spec), String)
        }
        NodeRpcOp::Clone { spec } => {
            let progress_ctx = ctx.clone();
            let progress_cb = move |p: f32| progress_ctx.try_progress(p);
            sub_rpc!(
                provider,
                require_machine_ops,
                clone_machine(&spec, &progress_cb),
                String
            )
        }
        NodeRpcOp::Start { backend_ref } => rpc_map!(provider.start(&backend_ref), Unit),
        NodeRpcOp::Stop {
            backend_ref, force, ..
        } => {
            rpc_map!(provider.stop(&backend_ref, force), Unit)
        }
        NodeRpcOp::Hibernate { backend_ref } => {
            sub_rpc!(provider, require_machine_ops, hibernate(&backend_ref), Unit)
        }
        NodeRpcOp::Reboot { backend_ref } => rpc_map!(provider.reboot(&backend_ref), Unit),
        NodeRpcOp::Delete { backend_ref } => rpc_map!(provider.delete(&backend_ref), Unit),
        NodeRpcOp::Resize {
            backend_ref,
            resources,
        } => {
            sub_rpc!(
                provider,
                require_machine_ops,
                resize(&backend_ref, &resources),
                Unit
            )
        }

        NodeRpcOp::Snapshots { backend_ref } => {
            sub_rpc!(
                provider,
                require_snapshots,
                snapshots(&backend_ref),
                Snapshots
            )
        }
        NodeRpcOp::Snapshot {
            backend_ref,
            name,
            description,
        } => {
            sub_rpc!(
                provider,
                require_snapshots,
                snapshot(&backend_ref, &name, &description),
                Unit
            )
        }
        NodeRpcOp::Revert { backend_ref, name } => {
            sub_rpc!(
                provider,
                require_snapshots,
                revert(&backend_ref, &name),
                Unit
            )
        }
        NodeRpcOp::DeleteSnapshot { backend_ref, name } => {
            sub_rpc!(
                provider,
                require_snapshots,
                delete_snapshot(&backend_ref, &name),
                Unit
            )
        }

        NodeRpcOp::IpAddress { backend_ref } => {
            rpc_map!(provider.ip_address(&backend_ref), OptString)
        }
        NodeRpcOp::GuestPing { backend_ref } => {
            sub_rpc!(provider, require_guest, guest_ping(&backend_ref), Bool)
        }
        NodeRpcOp::SyncTime { backend_ref } => {
            sub_rpc!(provider, require_guest, sync_time(&backend_ref), Unit)
        }
        NodeRpcOp::Exec {
            backend_ref,
            program,
            args,
            timeout_secs,
        } => {
            let timeout = (timeout_secs > 0).then(|| Duration::from_secs(timeout_secs));
            sub_rpc!(
                provider,
                require_guest,
                exec(&backend_ref, &program, &args, timeout),
                Exec
            )
        }
        NodeRpcOp::SendKey {
            backend_ref,
            keycodes,
        } => {
            sub_rpc!(
                provider,
                require_cua,
                send_key(&backend_ref, &keycodes),
                Unit
            )
        }
        NodeRpcOp::SendKeySequence {
            backend_ref,
            steps,
            default_delay_ms,
        } => {
            sub_rpc!(
                provider,
                require_cua,
                send_key_sequence(&backend_ref, &steps, default_delay_ms),
                Unit
            )
        }
        NodeRpcOp::SendMouseSequence { backend_ref, steps } => {
            sub_rpc!(
                provider,
                require_cua,
                send_mouse_sequence(&backend_ref, &steps),
                Unit
            )
        }
        NodeRpcOp::DisplayGeometry { backend_ref } => {
            sub_rpc!(
                provider,
                require_cua,
                display_geometry(&backend_ref),
                DisplayGeometry
            )
        }
        NodeRpcOp::ReleaseAllInputs { backend_ref } => {
            sub_rpc!(
                provider,
                require_cua,
                release_all_inputs(&backend_ref),
                Unit
            )
        }
        NodeRpcOp::ExecuteGuestAct { backend_ref, req } => {
            sub_rpc!(
                provider,
                require_cua,
                execute_guest_act(&backend_ref, &req),
                GuestAct
            )
        }

        NodeRpcOp::Consoles { backend_ref } => rpc_map!(provider.consoles(&backend_ref), Consoles),
        NodeRpcOp::Nic { backend_ref } => {
            sub_rpc!(provider, require_network, nic(&backend_ref), Nic)
        }
        NodeRpcOp::ApplyNetwork { backend_ref, plan } => {
            rpc_map!(provider.apply_network_or_normal(&backend_ref, &plan), Nic)
        }

        NodeRpcOp::ListMedia { backend_ref } => {
            sub_rpc!(
                provider,
                require_media,
                list_media(&backend_ref),
                MediaSlots
            )
        }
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
            sub_rpc!(
                provider,
                require_media,
                attach_media(&backend_ref, iso_path, target_dev.as_deref()),
                MediaSlot
            )
        }
        NodeRpcOp::EjectMedia {
            backend_ref,
            target_dev,
        } => {
            sub_rpc!(
                provider,
                require_media,
                eject_media(&backend_ref, target_dev.as_deref()),
                MediaSlot
            )
        }
        NodeRpcOp::ThermalState { backend_ref } => {
            let thermal = provider.require_thermal().map_err(RpcError::from)?;
            let (hardware_attached, config) = thermal
                .thermal_state(&backend_ref)
                .await
                .map_err(RpcError::from)?;
            Ok(NodeRpcResult::ThermalState {
                hardware_attached,
                config,
            })
        }
        NodeRpcOp::ApplyThermal {
            backend_ref,
            config,
        } => {
            sub_rpc!(
                provider,
                require_thermal,
                apply_thermal(&backend_ref, &config),
                Bool
            )
        }
        NodeRpcOp::BatteryState { backend_ref } => {
            let battery = provider.require_battery().map_err(RpcError::from)?;
            let (hardware_attached, config) = battery
                .battery_state(&backend_ref)
                .await
                .map_err(RpcError::from)?;
            Ok(NodeRpcResult::BatteryState {
                hardware_attached,
                config,
            })
        }
        NodeRpcOp::ApplyBattery {
            backend_ref,
            config,
        } => {
            sub_rpc!(
                provider,
                require_battery,
                apply_battery(&backend_ref, &config),
                Bool
            )
        }
        NodeRpcOp::ListWifiAdapters => {
            sub_rpc!(provider, require_wifi, list_wifi_adapters(), WifiAdapters)
        }
        NodeRpcOp::WifiState { backend_ref } => {
            sub_rpc!(
                provider,
                require_wifi,
                wifi_state(&backend_ref),
                WifiAttachment
            )
        }
        NodeRpcOp::AttachWifi {
            backend_ref,
            adapter_id,
            expected_vendor_id,
            expected_product_id,
        } => {
            sub_rpc!(
                provider,
                require_wifi,
                attach_wifi(
                    &backend_ref,
                    &adapter_id,
                    expected_vendor_id.as_deref(),
                    expected_product_id.as_deref()
                ),
                WifiAttached
            )
        }
        NodeRpcOp::DetachWifi { backend_ref } => {
            sub_rpc!(provider, require_wifi, detach_wifi(&backend_ref), Unit)
        }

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
        NodeRpcOp::Doctor => {
            let res = match doctor_hook {
                Some(h) => h.doctor(ctx).await,
                None => hooks.doctor(ctx).await,
            };
            res.map(NodeRpcResult::Doctor)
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
        NodeRpcOp::ExportSize { backend_ref } => {
            sub_rpc!(provider, require_archive, export_size(&backend_ref), U64)
        }
        NodeRpcOp::RemoveExported { backend_ref } => {
            sub_rpc!(
                provider,
                require_archive,
                remove_exported(&backend_ref),
                Unit
            )
        }
        NodeRpcOp::DiscardExport { export } => match provider.as_archive() {
            Some(arch) => rpc_map!(arch.discard_export(&export), Unit),
            None => Ok(NodeRpcResult::Unit),
        },

        NodeRpcOp::StageUpdate {
            update_id,
            target_version,
            retry_failed,
        } => {
            let res = match update_hook {
                Some(u) => {
                    u.stage_update(update_id, &target_version, retry_failed, ctx)
                        .await
                }
                None => {
                    hooks
                        .stage_update(update_id, &target_version, retry_failed, ctx)
                        .await
                }
            };
            res.map(NodeRpcResult::UpdateStaged)
        }
        NodeRpcOp::ApplyUpdate {
            update_id,
            target_version,
            expected_sha256,
            restart_delay_ms,
        } => {
            let res = match update_hook {
                Some(u) => {
                    u.apply_update(
                        update_id,
                        &target_version,
                        &expected_sha256,
                        restart_delay_ms,
                        ctx,
                    )
                    .await
                }
                None => {
                    hooks
                        .apply_update(
                            update_id,
                            &target_version,
                            &expected_sha256,
                            restart_delay_ms,
                            ctx,
                        )
                        .await
                }
            };
            res.map(NodeRpcResult::UpdateApplying)
        }
        NodeRpcOp::ConfirmUpdate { update_id } => {
            match update_hook {
                Some(u) => u.confirm_update(update_id, ctx).await?,
                None => hooks.confirm_update(update_id, ctx).await?,
            }
            Ok(NodeRpcResult::Unit)
        }
        NodeRpcOp::RollbackUpdate { update_id, reason } => {
            match update_hook {
                Some(u) => u.rollback_update(update_id, &reason, ctx).await?,
                None => hooks.rollback_update(update_id, &reason, ctx).await?,
            }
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
    impl DoctorHook for TestDoctorHook {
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
            Arc::new(lab_node_proto::DefaultNodeHooks),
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

        // 1. NodeRpcOp::Doctor dispatches directly to standalone DoctorHook.
        let doc_res = dispatch_rpc(
            provider.as_ref(),
            &hooks,
            Some(&TestDoctorHook),
            None,
            NodeRpcOp::Doctor,
            &ctx,
        )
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
            Some(&TestDoctorHook),
            None,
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
