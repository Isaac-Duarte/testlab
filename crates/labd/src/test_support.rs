//! Helpers for testing labd (and things that talk to it) without libvirt or Cloudflare Access.
//! Enabled in this crate's tests and, for other crates, via the `test-support` feature.

use std::net::SocketAddr;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::HeaderMap;
use lab_core::{HostCapacity, LabResult};

use crate::auth::{AuthMethod, Identity, IdentityResolver, ResolvedAuth, RsaPublicKeyJwk};
use crate::capacity::FixedProbe;
use crate::config::Config;
use crate::images::{FakeImages, ImageCatalog};
use crate::providers::{NodeHandle, NodeRegistry};
use crate::state::{AppState, Deps};

pub use crate::fake::{FakeProvider, MUTATING_METHODS};

/// Generate an ephemeral 2048-bit RSA keypair and its JWK `(n, e)` components for JWT tests.
pub fn test_rsa_keypair() -> (aws_lc_rs::signature::RsaKeyPair, RsaPublicKeyJwk) {
    use aws_lc_rs::encoding::AsDer as _;
    use aws_lc_rs::rsa::{KeySize, PrivateDecryptingKey};
    use aws_lc_rs::signature::{KeyPair as _, RsaKeyPair};

    let priv_key = PrivateDecryptingKey::generate(KeySize::Rsa2048).expect("generate RSA2048");
    let pkcs8 = priv_key.as_der().expect("pkcs8 der");
    let kp = RsaKeyPair::from_pkcs8(pkcs8.as_ref()).expect("RsaKeyPair");
    let der = kp.public_key().as_ref();
    let (n, e) = parse_pkcs1_rsa_public_key_der(der);
    (kp, RsaPublicKeyJwk { n, e })
}

/// Sign a JSON header + payload as a compact RS256 JWS (`header.payload.signature`).
pub fn sign_rs256_jwt(
    kp: &aws_lc_rs::signature::RsaKeyPair,
    header: &serde_json::Value,
    payload: &serde_json::Value,
) -> String {
    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::signature::RSA_PKCS1_SHA256;
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    let h = URL_SAFE_NO_PAD.encode(serde_json::to_vec(header).expect("encode header"));
    let p = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).expect("encode payload"));
    let signing_input = format!("{h}.{p}");
    let rng = SystemRandom::new();
    let mut sig = vec![0u8; kp.public_modulus_len()];
    kp.sign(&RSA_PKCS1_SHA256, &rng, signing_input.as_bytes(), &mut sig)
        .expect("RS256 sign");
    format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(&sig))
}

/// Minimal DER parser for PKCS#1 `RSAPublicKey ::= SEQUENCE { modulus INTEGER, publicExponent INTEGER }`.
fn parse_pkcs1_rsa_public_key_der(der: &[u8]) -> (Vec<u8>, Vec<u8>) {
    fn read_tlv(input: &[u8], expected_tag: u8) -> (&[u8], &[u8]) {
        assert_eq!(input[0], expected_tag, "unexpected DER tag");
        let (len, rest) = if input[1] & 0x80 == 0 {
            (usize::from(input[1]), &input[2..])
        } else {
            let nbytes = usize::from(input[1] & 0x7f);
            let mut len = 0usize;
            for &b in &input[2..2 + nbytes] {
                len = (len << 8) | usize::from(b);
            }
            (len, &input[2 + nbytes..])
        };
        (&rest[..len], &rest[len..])
    }
    fn strip_leading_zero(b: &[u8]) -> Vec<u8> {
        b.strip_prefix(&[0]).unwrap_or(b).to_vec()
    }
    let (seq, _) = read_tlv(der, 0x30);
    let (n, rest) = read_tlv(seq, 0x02);
    let (e, _) = read_tlv(rest, 0x02);
    (strip_leading_zero(n), strip_leading_zero(e))
}

/// Header naming the test identity for a request (only honoured by [`HeaderIdentity`]).
pub const TEST_USER_HEADER: &str = "x-test-user";

/// Identity = the `x-test-user` header; no header → unauthenticated.
pub struct HeaderIdentity;

#[async_trait]
impl IdentityResolver for HeaderIdentity {
    async fn identify(
        &self,
        _: Option<SocketAddr>,
        h: &HeaderMap,
    ) -> LabResult<Option<ResolvedAuth>> {
        Ok(h.get(TEST_USER_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(|login| ResolvedAuth {
                identity: Identity {
                    login: login.to_lowercase(),
                    display_name: login.split('@').next().unwrap_or(login).to_owned(),
                },
                method: AuthMethod::Dev,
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
        storage: vec![],
        nodes: vec![],
    }
}

pub struct TestApp {
    pub state: AppState,
    pub provider: Arc<FakeProvider>,
    pub probe: Arc<FixedProbe>,
    pub router: axum::Router,
    _dir: tempfile::TempDir,
    _test_db: Option<crate::db::TestDb>,
}

impl TestApp {
    /// Assemble a [`TestApp`] from custom state, providers, probe, router, and temp dir.
    pub fn from_parts(
        state: AppState,
        provider: Arc<FakeProvider>,
        probe: Arc<FixedProbe>,
        router: axum::Router,
        dir: tempfile::TempDir,
    ) -> Self {
        Self {
            state,
            provider,
            probe,
            router,
            _dir: dir,
            _test_db: None,
        }
    }

    /// Assemble a [`TestApp`] carrying an isolated [`crate::db::TestDb`] drop guard.
    pub fn from_parts_with_db(
        state: AppState,
        provider: Arc<FakeProvider>,
        probe: Arc<FixedProbe>,
        router: axum::Router,
        dir: tempfile::TempDir,
        test_db: crate::db::TestDb,
    ) -> Self {
        Self {
            state,
            provider,
            probe,
            router,
            _dir: dir,
            _test_db: Some(test_db),
        }
    }
}

/// A full labd (isolated PostgreSQL DB, `FakeProvider` on `"local"` node, header identities, fixed host).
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
    let test_db = crate::db::TestDb::create().await.expect("create test db");
    let mut config = Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        ..Config::default()
    };
    tweak(&mut config);
    let db = test_db.pool.clone();
    crate::db::ensure_local_node(
        &db,
        lab_core::ProviderKind::Libvirt,
        config.memory_reserve_mib,
    )
    .await
    .expect("seed local node");
    let provider = Arc::new(FakeProvider::new());
    let nodes = Arc::new(NodeRegistry::new());
    nodes.register(Arc::new(NodeHandle::local(
        crate::db::LOCAL_NODE_ID,
        "Local host",
        provider.clone(),
        config.memory_reserve_mib,
    )));
    let probe = Arc::new(FixedProbe::new(roomy_host()));
    let state = AppState::try_new(Deps {
        config,
        db,
        nodes,
        auth: Arc::new(HeaderIdentity),
        probe: probe.clone(),
        images,
        secrets: std::sync::Arc::new(crate::secrets::SecretBox::ephemeral()),
    })
    .expect("app state");
    crate::lifecycle::init(&state)
        .await
        .expect("lifecycle settings");
    TestApp {
        router: crate::app(state.clone()),
        state,
        provider,
        probe,
        _dir: dir,
        _test_db: Some(test_db),
    }
}
