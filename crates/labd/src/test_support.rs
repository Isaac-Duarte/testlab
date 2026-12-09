//! Helpers for testing labd (and things that talk to it) without libvirt or Tailscale.
//! Enabled in this crate's tests and, for other crates, via the `test-support` feature.

use std::net::SocketAddr;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::HeaderMap;
use lab_core::{HostCapacity, LabResult};

use crate::auth::{Identity, IdentityResolver};
use crate::capacity::FixedProbe;
use crate::config::Config;
use crate::images::{FakeImages, ImageCatalog};
use crate::providers::Registry;
use crate::state::{AppState, Deps};

pub use crate::fake::{FakeProvider, MUTATING_METHODS};

/// Header naming the test identity for a request (only honoured by [`HeaderIdentity`]).
pub const TEST_USER_HEADER: &str = "x-test-user";

/// Identity = the `x-test-user` header; no header → unauthenticated.
pub struct HeaderIdentity;

#[async_trait]
impl IdentityResolver for HeaderIdentity {
    async fn identify(&self, _: Option<SocketAddr>, h: &HeaderMap) -> LabResult<Option<Identity>> {
        Ok(h.get(TEST_USER_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(|login| Identity {
                login: login.to_lowercase(),
                display_name: login.split('@').next().unwrap_or(login).to_owned(),
            }))
    }
}

/// A roomy host: 128 GiB RAM with 96 GiB available, 16 GiB reserved.
pub fn roomy_host() -> HostCapacity {
    HostCapacity {
        hostname: "labhost".into(),
        memory_total_mib: 131_072,
        memory_available_mib: 98_304,
        memory_reserved_mib: 16_384,
        disk_total_gib: 2000,
        disk_free_gib: 1500,
        cpu_threads: 32,
        gpu: None,
        storage: vec![],
    }
}

pub struct TestApp {
    pub state: AppState,
    pub provider: Arc<FakeProvider>,
    pub probe: Arc<FixedProbe>,
    pub router: axum::Router,
    _dir: tempfile::TempDir,
}

/// A full labd (temp SQLite, `FakeProvider` for libvirt, header identities, fixed host).
pub async fn test_app() -> TestApp {
    test_app_with(Arc::new(FakeImages)).await
}

pub async fn test_app_with(images: Arc<dyn ImageCatalog>) -> TestApp {
    test_app_custom(images, |_| {}).await
}

/// Like [`test_app_with`], with a hook to adjust the config first.
pub async fn test_app_custom(
    images: Arc<dyn ImageCatalog>,
    tweak: impl FnOnce(&mut Config),
) -> TestApp {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config {
        data_dir: dir.path().to_owned(),
        ..Config::default()
    };
    tweak(&mut config);
    let db = crate::db::open(&config.db_path()).await.expect("open db");
    let provider = Arc::new(FakeProvider::new());
    let mut providers = Registry::new();
    crate::providers::register(&mut providers, provider.clone());
    let probe = Arc::new(FixedProbe::new(roomy_host()));
    let state = AppState::new(Deps {
        config,
        db,
        providers,
        auth: Arc::new(HeaderIdentity),
        probe: probe.clone(),
        images,
        secrets: std::sync::Arc::new(crate::secrets::SecretBox::ephemeral()),
    });
    crate::lifecycle::init(&state)
        .await
        .expect("lifecycle settings");
    TestApp {
        router: crate::app(state.clone()),
        state,
        provider,
        probe,
        _dir: dir,
    }
}
