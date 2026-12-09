//! The production app (what `labd` serves) has none of E2E fake mode: the test identity
//! header/cookie are ignored and `/__test/*` resets nothing. Fake mode lives in `labd::e2e`
//! (feature `e2e`, binary `labd-e2e`); ./ci.sh also checks the `labd` binary for its markers.

use super::*;
use crate::auth::TailscaleIdentity;
use crate::capacity::FixedProbe;
use crate::config::Config;
use crate::providers::Registry;
use crate::state::{AppState, Deps};

/// What `main` builds: Tailscale whois for identity (here a socket that doesn't exist, so
/// nobody can be identified), on loopback with the default trusted proxies.
async fn production_app() -> (axum::Router, AppState, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        data_dir: dir.path().to_owned(),
        tailscale_socket: dir.path().join("no-tailscaled.sock"),
        ..Config::default()
    };
    let db = crate::db::open(&config.db_path()).await.unwrap();
    let mut providers = Registry::new();
    crate::providers::register(&mut providers, Arc::new(FakeProvider::new()));
    let auth = Arc::new(TailscaleIdentity::new(
        config.tailscale_socket.clone(),
        config.trusted_proxies.clone(),
    ));
    let state = AppState::new(Deps {
        config,
        db,
        providers,
        auth,
        probe: Arc::new(FixedProbe::new(roomy_host())),
        images: Arc::new(FakeImages),
        secrets: Arc::new(crate::secrets::SecretBox::ephemeral()),
    });
    (crate::app(state.clone()), state, dir)
}

async fn send(router: &axum::Router, req: Request<Body>) -> (StatusCode, String, String) {
    let mut req = req;
    // As if from a local process on the host.
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            40000,
        ))));
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let ctype = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, ctype, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test]
async fn production_app_ignores_the_e2e_identity_header_and_cookie() {
    let (router, state, _dir) = production_app().await;
    for (name, value) in [
        ("x-testlab-test-user", "admin@example.com"),
        ("cookie", "testlab_test_user=admin@example.com"),
        // The unit-test header (test_support) isn't honoured in production either.
        ("x-test-user", "admin@example.com"),
    ] {
        let req = Request::get("/api/me")
            .header(name, value)
            .body(Body::empty())
            .unwrap();
        let (s, _, body) = send(&router, req).await;
        assert_ne!(s, StatusCode::OK, "{name} was accepted: {body}");
        assert!(!body.contains("admin@example.com"), "{name}: {body}");
    }
    assert!(db::list_users(&state.db).await.unwrap().is_empty());
}

#[tokio::test]
async fn production_app_has_no_test_reset_route() {
    let (router, state, _dir) = production_app().await;
    db::upsert_user(&state.db, "someone@example.com", "Someone")
        .await
        .unwrap();
    for path in ["/__test/reset", "/api/__test/reset"] {
        let req = Request::post(path)
            .header("content-type", "application/json")
            .header("x-testlab-test-user", "admin@example.com")
            .body(Body::from(r#"{"fixture":"default"}"#))
            .unwrap();
        let (s, ctype, body) = send(&router, req).await;
        // At most the SPA's index.html (or the "not built" page); never a reset.
        assert!(
            !ctype.contains("json") || !s.is_success(),
            "{path}: {s} {ctype} {body}"
        );
        assert!(!body.contains("TESTLAB-E2E-FAKE-MODE"), "{path}: {body}");
    }
    // Nothing was reset.
    let users = db::list_users(&state.db).await.unwrap();
    assert_eq!(users.len(), 1);
    assert_eq!(users[0].login, "someone@example.com");
}
