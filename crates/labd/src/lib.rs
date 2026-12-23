//! labd: the Testlab daemon. JSON API under `/api`, Streamable HTTP MCP under `/mcp`,
//! background jobs and reconciler, local/OIDC + Bearer token auth, and the embedded web UI.

pub mod api;
pub mod artifacts;
pub mod auth;
pub mod auth_local;
pub mod auth_oidc;
pub mod battery;
pub mod capacity;
pub mod catalog;
pub mod config;
pub mod console;
pub mod db;
pub mod docs;
pub mod error;
pub mod estimates;
pub mod events;
pub mod fake;
pub mod guest;
pub mod hardening;
pub mod images;
pub mod init;
pub mod jobs;
pub mod lifecycle;
pub mod netcond;
pub mod packs;
pub mod providers;
pub mod ratelimit;
pub mod reconciler;
pub mod screenshot;
pub mod secrets;
pub mod services;
pub mod spa;
pub mod ssrf;
pub mod state;
pub mod storage;
pub mod telemetry;
pub mod thermal;
pub mod webhooks;
pub mod wifi;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

use axum::Router;
use tower_http::trace::TraceLayer;

pub use state::{AppState, Deps, StartupBackends};

/// Acquire a [`std::sync::Mutex`], recovering the inner guard if a prior holder panicked.
pub fn lock_unpoison<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Acquire a [`std::sync::RwLock`] for reading, recovering the inner guard if poisoned.
pub fn read_unpoison<T>(m: &std::sync::RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Acquire a [`std::sync::RwLock`] for writing, recovering the inner guard if poisoned.
pub fn write_unpoison<T>(m: &std::sync::RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The whole HTTP app: `/api/*`, `/mcp`, the docs under `/docs/`, and the SPA on everything else.
pub fn app(state: AppState) -> Router {
    use axum::middleware::from_fn_with_state;
    use axum::routing::get;
    let metrics = Router::new()
        .route("/metrics", get(api::telemetry::prometheus_metrics))
        .route_layer(from_fn_with_state(state.clone(), auth::require_user));
    Router::new()
        .nest("/api", api::router(state.clone()))
        .merge(metrics)
        .merge(api::mcp::router(state.clone()))
        .route("/docs", get(docs::redirect_root))
        .route("/docs/", get(docs::index))
        .route("/docs/{*path}", get(docs::serve))
        .fallback(spa::serve)
        .layer(from_fn_with_state(state.clone(), hardening::harden))
        .layer(
            TraceLayer::new_for_http().make_span_with(|req: &axum::http::Request<_>| {
                // Log method and path only — never query strings (e.g. `?token=`) or auth headers.
                tracing::info_span!(
                    "http",
                    method = %req.method(),
                    path = %req.uri().path(),
                )
            }),
        )
        .with_state(state)
}
