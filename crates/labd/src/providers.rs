//! Provider registry: which backends this labd can drive.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use lab_core::{Provider, ProviderKind};

use crate::config::Config;

pub type Registry = HashMap<ProviderKind, Arc<dyn Provider>>;

/// Add a provider under its own `kind()`.
pub fn register(registry: &mut Registry, provider: Arc<dyn Provider>) {
    registry.insert(provider.kind(), provider);
}

/// Build the registry from config. Called once at startup by `main`.
///
/// A backend that can't be reached is logged (with a hint) and skipped, so labd still
/// starts and the UI can explain what's wrong instead of the service crash-looping.
///
/// `instance_id` is this labd's id ([`crate::db::instance_id`]): backends stamp it into the
/// machines they define and leave machines with another id alone (WP-17).
pub async fn build_registry(config: &Config, instance_id: &str) -> anyhow::Result<Registry> {
    Ok(build(config, instance_id).await?.0)
}

/// Like [`build_registry`], also returning the libvirt backend itself (golden-image builds
/// need its keyboard access).
pub async fn build(
    config: &Config,
    instance_id: &str,
) -> anyhow::Result<(Registry, Option<lab_libvirt::LibvirtProvider>)> {
    let mut registry = Registry::new();
    let mut libvirt = None;

    if !config.libvirt_uri.is_empty() && !config.dev_fake_provider {
        let mut cfg = lab_libvirt::LibvirtConfig::new(config.data_dir.join("machines"));
        cfg.default_network = config.network.clone();
        // labd's stop job enforces the same limit; both fail with "Use Force stop".
        cfg.shutdown_timeout = Duration::from_secs(config.stop_timeout_secs);
        cfg.instance_id = instance_id.to_owned();
        cfg.tc_command = config.tc_command.clone();
        if config.secure_boot_keys {
            cfg.secure_boot_keys_dir = Some(config.data_dir.join("firmware"));
        }
        match lab_libvirt::LibvirtProvider::connect(&config.libvirt_uri, cfg).await {
            Ok(p) => {
                tracing::info!(uri = %config.libvirt_uri, "libvirt backend connected");
                libvirt = Some(p.clone());
                register(&mut registry, Arc::new(p));
            }
            Err(e) => tracing::error!(
                uri = %config.libvirt_uri,
                error = %e,
                hint = e.hint().unwrap_or("run `labctl doctor`"),
                "libvirt backend unavailable; VMs can't be managed until this is fixed"
            ),
        }
    }

    if config.dev_fake_provider {
        tracing::warn!(
            "!!! dev_fake_provider is ON: machines are simulated in memory, nothing real is created !!!"
        );
        register(&mut registry, Arc::new(crate::fake::FakeProvider::new()));
    }

    if registry.is_empty() {
        tracing::warn!(
            "no machine backends are registered: creating or starting machines will fail"
        );
    }
    Ok((registry, libvirt))
}
