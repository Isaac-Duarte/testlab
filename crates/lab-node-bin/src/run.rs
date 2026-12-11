//! `lab-node run`: connects outbound to `labd` over Protocol v2 WebSocket and serves
//! platform-native KVM/libvirt (Linux) or Tart (macOS) RPCs and SSRF-safe console streams.
//!
//! Secret-scrubbing invariant (§8.2): never logs bearer tokens, exec args/env/payloads,
//! file-transfer payloads, or `SeedSpec` contents.

use std::sync::Arc;

use anyhow::Context;
use lab_core::{OsFamily, Provider};
use lab_node::client::{ConsoleDialer, NodeClient, NodeClientConfig, NodeHooks, NodeMetricsProbe};
use tokio_util::sync::CancellationToken;

use crate::config::WorkerConfig;

/// Platform-specific worker runtime components wired into [`NodeClient`].
pub struct PlatformRuntime {
    pub provider: Arc<dyn Provider>,
    pub metrics: Arc<dyn NodeMetricsProbe>,
    pub console_dialer: Arc<dyn ConsoleDialer>,
    pub hooks: Arc<dyn NodeHooks>,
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

        PlatformRuntime {
            provider: gated,
            metrics,
            console_dialer: dialer,
            hooks,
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

        PlatformRuntime {
            provider,
            metrics,
            console_dialer: dialer,
            hooks,
            supported_os: vec![OsFamily::MacOs],
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        compile_error!("lab-node only supports Linux (KVM/libvirt) and macOS (Tart)");
    }
}

/// Load credentials from `cfg`, build [`NodeClient`], and run until `shutdown` is cancelled.
pub async fn run_worker(cfg: WorkerConfig, shutdown: CancellationToken) -> anyhow::Result<()> {
    let token = cfg
        .load_token()
        .context("failed to load persistent node token (run `lab-node join` first)")?;
    let cf_service_token = cfg.load_cf_service_token()?;
    let ws_url = cfg.ws_url()?;

    std::fs::create_dir_all(&cfg.data_dir)
        .with_context(|| format!("failed to create data_dir {}", cfg.data_dir.display()))?;

    let runtime = build_platform_runtime(&cfg);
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
    .with_hooks(runtime.hooks);

    client
        .run_forever(shutdown)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}
