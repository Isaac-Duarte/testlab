//! `lab-node run`: connects outbound to `labd` over Protocol v2 WebSocket and serves
//! platform-native KVM/libvirt (Linux) or Tart (macOS) RPCs and SSRF-safe console streams.
//!
//! Secret-scrubbing invariant (§8.2): never logs bearer tokens, exec args/env/payloads,
//! file-transfer payloads, or `SeedSpec` contents.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use async_trait::async_trait;
use lab_core::{
    CdromSlot, EvictCacheResponse, MachineExport, NodeDoctorResponse, OsFamily, Provider,
};
use lab_node_proto::protocol::{
    ArtifactRef, ImageRef, RemoteCreateSpec, RpcError, UploadGrant, UploadedArtifact,
};
use lab_node_proto::{ConsoleDialer, NodeHooks, NodeMetricsProbe, RpcContext, WelcomeInfo};
use lab_node_worker::artifacts::{ArtifactNodeHooks, BackingScanner, sweep_orphaned_staging};
use lab_node_worker::cache::{
    ArtifactCacheConfig, ArtifactClientConfig, ArtifactHttpClients, NodeArtifactCache,
};
use lab_node_worker::client::{NodeClient, NodeClientConfig};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

use crate::config::WorkerConfig;

/// [`NodeHooks`] wrapper that serves `NodeRpcOp::Doctor` by running this binary's platform
/// diagnostic suite ([`crate::doctor::collect_checks`]) while delegating all other hooks to
/// `inner`.
pub struct DoctorNodeHooks {
    inner: Arc<dyn NodeHooks>,
    node_id: String,
    data_dir: PathBuf,
}

impl DoctorNodeHooks {
    /// Wrap `inner` with live `lab-node doctor` execution for `node_id` rooted at `data_dir`.
    pub fn new(
        inner: Arc<dyn NodeHooks>,
        node_id: impl Into<String>,
        data_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            inner,
            node_id: node_id.into(),
            data_dir: data_dir.into(),
        }
    }
}

#[async_trait]
impl NodeHooks for DoctorNodeHooks {
    async fn on_welcome(&self, welcome: &WelcomeInfo) -> Result<(), RpcError> {
        self.inner.on_welcome(welcome).await
    }

    async fn create_remote(
        &self,
        spec: &RemoteCreateSpec,
        ctx: &RpcContext,
    ) -> Result<Option<String>, RpcError> {
        self.inner.create_remote(spec, ctx).await
    }

    async fn attach_media_remote(
        &self,
        backend_ref: &str,
        media: &ImageRef,
        target_dev: Option<&str>,
        ctx: &RpcContext,
    ) -> Result<Option<CdromSlot>, RpcError> {
        self.inner
            .attach_media_remote(backend_ref, media, target_dev, ctx)
            .await
    }

    async fn ensure_image(&self, image: &ImageRef, ctx: &RpcContext) -> Result<(), RpcError> {
        self.inner.ensure_image(image, ctx).await
    }

    async fn evict_image(&self, sha256: &str, ctx: &RpcContext) -> Result<bool, RpcError> {
        self.inner.evict_image(sha256, ctx).await
    }

    async fn doctor(&self, _ctx: &RpcContext) -> Result<NodeDoctorResponse, RpcError> {
        let checks = crate::doctor::collect_checks(&self.data_dir).await;
        Ok(NodeDoctorResponse::from_checks(
            &self.node_id,
            checks,
            OffsetDateTime::now_utc(),
        ))
    }

    async fn evict_cache(
        &self,
        sha256s: &[String],
        all_unused: bool,
        ctx: &RpcContext,
    ) -> Result<EvictCacheResponse, RpcError> {
        self.inner.evict_cache(sha256s, all_unused, ctx).await
    }

    async fn flatten_and_upload(
        &self,
        backend_ref: &str,
        upload: &UploadGrant,
        ctx: &RpcContext,
    ) -> Result<UploadedArtifact, RpcError> {
        self.inner
            .flatten_and_upload(backend_ref, upload, ctx)
            .await
    }

    async fn export_and_upload(
        &self,
        backend_ref: &str,
        upload: &UploadGrant,
        ctx: &RpcContext,
    ) -> Result<UploadedArtifact, RpcError> {
        self.inner.export_and_upload(backend_ref, upload, ctx).await
    }

    async fn import_from_artifact(
        &self,
        export: &MachineExport,
        artifact: &ArtifactRef,
        base_image: Option<&ImageRef>,
        ctx: &RpcContext,
    ) -> Result<String, RpcError> {
        self.inner
            .import_from_artifact(export, artifact, base_image, ctx)
            .await
    }
}

/// Platform-specific worker runtime components wired into [`NodeClient`].
pub struct PlatformRuntime {
    pub provider: Arc<dyn Provider>,
    pub metrics: Arc<dyn NodeMetricsProbe>,
    pub console_dialer: Arc<dyn ConsoleDialer>,
    pub hooks: Arc<dyn NodeHooks>,
    pub backing_scanner: BackingScanner,
    pub supported_os: Vec<OsFamily>,
}

/// Construct the platform-native provider, metrics probe, SSRF-safe console dialer, and
/// ADR-0003 `Welcome` gating hooks for this host OS.
pub fn build_platform_runtime(cfg: &WorkerConfig) -> PlatformRuntime {
    #[cfg(target_os = "linux")]
    {
        let mut lv_cfg = lab_libvirt::LibvirtConfig::new(cfg.data_dir.join("machines"));
        lv_cfg.default_network.clone_from(&cfg.default_network);
        lv_cfg.name_prefix.clone_from(&cfg.name_prefix);
        lv_cfg.tc_command.clone_from(&cfg.tc_command);
        lv_cfg.secure_boot_keys_dir = Some(cfg.data_dir.join("firmware"));
        // ADR-0003: instance_id remains empty until Welcome delivers labd_instance_id.

        let gated = Arc::new(lab_libvirt::GatedLibvirtProvider::new(
            &cfg.libvirt_uri,
            lv_cfg,
        ));
        let metrics = Arc::new(
            lab_libvirt::LinuxNodeMetricsProbe::new(&cfg.data_dir, cfg.memory_reserve_mib)
                .with_provider(gated.clone())
                .with_tc_command(cfg.tc_command.clone()),
        );
        let dialer = Arc::new(lab_libvirt::LibvirtConsoleDialer::new(gated.clone()));
        let hooks = Arc::new(lab_libvirt::LibvirtWelcomeHooks::new(
            gated.clone(),
            Some(metrics.clone()),
        ));
        let backing_scanner =
            backing_scanner_with_media(cfg.data_dir.join("machines"), gated.clone());

        PlatformRuntime {
            provider: gated,
            metrics,
            console_dialer: dialer,
            hooks,
            backing_scanner,
            supported_os: vec![OsFamily::Windows, OsFamily::Linux],
        }
    }

    #[cfg(target_os = "macos")]
    {
        let max_vms = cfg.max_vms.unwrap_or(1).clamp(1, 2);
        let tart_cfg = lab_tart::node::NodeConfig {
            tart_bin: cfg.tart_bin.clone(),
            data_dir: cfg.data_dir.clone(),
            display: cfg.display.clone(),
            suspendable: cfg.suspendable,
            memory_reserve_mib: cfg.memory_reserve_mib,
            max_vms,
            ..lab_tart::node::NodeConfig::default()
        };
        let runner = Arc::new(lab_tart::node::RealTartRunner::new(&tart_cfg));
        let provider = Arc::new(lab_tart::LocalTartProvider::new(runner.clone(), max_vms));
        let host_metrics = Arc::new(lab_tart::node::MacOsMetrics::new(cfg.memory_reserve_mib));
        let metrics = Arc::new(lab_tart::MacNodeMetricsProbe::new(
            runner,
            host_metrics,
            max_vms,
            cfg.suspendable,
        ));
        let dialer = Arc::new(lab_tart::TartConsoleDialer::new(provider.clone()));
        let hooks = Arc::new(lab_tart::TartWelcomeHooks::new(
            provider.clone(),
            Some(metrics.clone()),
        ));
        let backing_scanner = default_backing_scanner(cfg.data_dir.join("machines"));

        PlatformRuntime {
            provider,
            metrics,
            console_dialer: dialer,
            hooks,
            backing_scanner,
            supported_os: vec![OsFamily::MacOs],
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        compile_error!("lab-node only supports Linux (KVM/libvirt) and macOS (Tart)");
    }
}

/// Platform backing-file + mounted-CD-ROM scanner for safe cache LRU eviction on Linux KVM.
#[cfg(target_os = "linux")]
fn backing_scanner_with_media(
    machines_dir: PathBuf,
    provider: Arc<lab_libvirt::GatedLibvirtProvider>,
) -> BackingScanner {
    Arc::new(move || {
        let (mut paths, mut shas) = lab_libvirt::storage::scan_active_backing_refs(&machines_dir);
        lab_libvirt::storage::merge_media_refs(
            &mut paths,
            &mut shas,
            provider.attached_media_paths(),
        );
        Ok((paths, shas))
    })
}

/// Default platform backing-file scanner for safe cache LRU eviction.
pub fn default_backing_scanner(machines_dir: PathBuf) -> BackingScanner {
    #[cfg(target_os = "linux")]
    {
        Arc::new(move || {
            Ok(lab_libvirt::storage::scan_active_backing_refs(
                &machines_dir,
            ))
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = machines_dir;
        Arc::new(|| {
            Ok((
                std::collections::HashSet::new(),
                std::collections::HashSet::new(),
            ))
        })
    }
}

/// Load credentials from `cfg`, build [`NodeClient`], and run until `shutdown` is cancelled.
pub async fn run_worker(cfg: WorkerConfig, shutdown: CancellationToken) -> anyhow::Result<()> {
    let token = cfg
        .load_token()
        .context("failed to load persistent node token (run `lab-node join` first)")?;
    let cf_service_token = cfg.load_cf_service_token()?;
    let ws_url = cfg.ws_url()?;
    let http_base = cfg.http_base_url()?;

    std::fs::create_dir_all(&cfg.data_dir)
        .with_context(|| format!("failed to create data_dir {}", cfg.data_dir.display()))?;

    let staging_dir = cfg.data_dir.join("staging");
    sweep_orphaned_staging(&staging_dir);

    let runtime = build_platform_runtime(&cfg);

    let mut artifact_http_cfg = ArtifactClientConfig::new(&http_base, token.as_str());
    artifact_http_cfg
        .cf_service_token
        .clone_from(&cf_service_token);
    artifact_http_cfg.ca_cert.clone_from(&cfg.ca_cert);
    artifact_http_cfg.insecure_http = cfg.insecure_http;
    artifact_http_cfg
        .allow_storage_origin
        .clone_from(&cfg.allow_storage_origin);
    let artifact_clients = Arc::new(
        ArtifactHttpClients::new(artifact_http_cfg)
            .map_err(|e| anyhow::anyhow!("failed to configure artifact HTTP clients: {e}"))?,
    );

    let mut cache_cfg = ArtifactCacheConfig::new(&cfg.data_dir);
    cache_cfg
        .local_artifact_dir
        .clone_from(&cfg.local_artifact_dir);
    let cache = Arc::new(NodeArtifactCache::new(cache_cfg));
    let machines_dir = cfg.data_dir.join("machines");
    let max_cache_bytes = cfg
        .max_cache_gib
        .map(|g| g.saturating_mul(1024 * 1024 * 1024));
    let artifact_hooks = Arc::new(ArtifactNodeHooks::new(
        runtime.hooks,
        runtime.provider.clone(),
        artifact_clients,
        cache,
        machines_dir,
        staging_dir,
        max_cache_bytes,
        runtime.backing_scanner,
    ));
    let worker_hooks = Arc::new(DoctorNodeHooks::new(
        artifact_hooks,
        cfg.node_id.clone(),
        cfg.data_dir.clone(),
    ));

    let mut client_cfg = NodeClientConfig::new(
        ws_url,
        cfg.node_id.clone(),
        cfg.node_name.clone(),
        token.as_str(),
        runtime.supported_os,
    );
    env!("CARGO_PKG_VERSION").clone_into(&mut client_cfg.node_version);
    client_cfg.ca_cert = cfg.ca_cert.clone();
    client_cfg.cf_service_token = cf_service_token;
    client_cfg.max_vms = cfg.max_vms;
    client_cfg.staging_dir = cfg.data_dir.join("xfer");

    tracing::info!(
        node_id = %client_cfg.node_id,
        node_name = %client_cfg.node_name,
        provider = ?runtime.provider.kind(),
        data_dir = %cfg.data_dir.display(),
        "starting lab-node worker daemon"
    );

    let client = NodeClient::new(
        client_cfg,
        runtime.provider,
        runtime.metrics,
        runtime.console_dialer,
    )
    .with_hooks(worker_hooks);

    client
        .run_forever(shutdown)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lab_node_proto::DefaultNodeHooks;

    #[tokio::test]
    async fn doctor_node_hooks_executes_platform_checks() {
        let tmp = tempfile::tempdir().unwrap();
        let hooks = DoctorNodeHooks::new(Arc::new(DefaultNodeHooks), "node-doc-1", tmp.path());
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let ctx = RpcContext::new(42, tx, CancellationToken::new());

        let resp = hooks.doctor(&ctx).await.unwrap();
        assert_eq!(resp.node_id, "node-doc-1");
        assert!(!resp.checks.is_empty());
        assert!(!resp.summary.is_empty());
        assert!((0..=2).contains(&resp.exit_code));
    }
}
