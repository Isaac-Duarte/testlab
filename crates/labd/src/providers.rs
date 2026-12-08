//! Provider registry: which backends this labd can drive.

use std::collections::HashMap;
use std::sync::Arc;

use lab_core::{Provider, ProviderKind};

use crate::config::Config;

/// `HashMap<ProviderKind, Arc<dyn Provider>>` in spirit. lab-core's `ProviderKind` doesn't
/// derive `Eq + Hash` (proposed), so it's keyed by its stable serde name for now.
#[derive(Clone, Default)]
pub struct Registry {
    map: HashMap<String, (ProviderKind, Arc<dyn Provider>)>,
}

fn key(kind: &ProviderKind) -> String {
    crate::db::enc(kind)
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a provider under its own `kind()`. Returns the provider it replaced, if any.
    pub fn register(&mut self, provider: Arc<dyn Provider>) -> Option<Arc<dyn Provider>> {
        let kind = provider.kind();
        self.map
            .insert(key(&kind), (kind, provider))
            .map(|(_, p)| p)
    }

    pub fn get(&self, kind: &ProviderKind) -> Option<&Arc<dyn Provider>> {
        self.map.get(&key(kind)).map(|(_, p)| p)
    }

    pub fn contains(&self, kind: &ProviderKind) -> bool {
        self.map.contains_key(&key(kind))
    }

    pub fn iter(&self) -> impl Iterator<Item = (&ProviderKind, &Arc<dyn Provider>)> {
        self.map.values().map(|(k, p)| (k, p))
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// Build the registry from config. Called once at startup by `main`.
///
/// A backend that can't be reached is logged (with a hint) and skipped, so labd still
/// starts and the UI can explain what's wrong instead of the service crash-looping.
pub async fn build_registry(config: &Config) -> anyhow::Result<Registry> {
    let mut registry = Registry::new();

    if !config.libvirt_uri.is_empty() && !config.dev_fake_provider {
        let mut cfg = lab_libvirt::LibvirtConfig::new(config.data_dir.join("machines"));
        cfg.default_network = config.network.clone();
        match lab_libvirt::LibvirtProvider::connect(&config.libvirt_uri, cfg).await {
            Ok(p) => {
                tracing::info!(uri = %config.libvirt_uri, "libvirt backend connected");
                registry.register(Arc::new(p));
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
        registry.register(Arc::new(crate::fake::FakeProvider::new()));
    }

    if registry.is_empty() {
        tracing::warn!(
            "no machine backends are registered: creating or starting machines will fail"
        );
    }
    Ok(registry)
}
