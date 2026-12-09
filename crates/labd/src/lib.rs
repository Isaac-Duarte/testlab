//! labd: the Testlab daemon. JSON API under `/api`, background jobs and reconciler,
//! Tailscale-identity auth, and the embedded web UI.

pub mod agent;
pub mod api;
pub mod auth;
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
pub mod images;
pub mod jobs;
pub mod lifecycle;
pub mod netcond;
pub mod providers;
pub mod reconciler;
pub mod secrets;
pub mod spa;
pub mod state;
pub mod storage;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

/// E2E fake mode (fake VMs, test identities, `/__test/reset`): only with `--features e2e`.
#[cfg(feature = "e2e")]
pub mod e2e;

#[cfg(test)]
mod tests;

use axum::Router;
use tower_http::trace::TraceLayer;

pub use state::{AppState, Deps};

/// The whole HTTP app: `/api/*`, the docs under `/docs/`, and the SPA on everything else.
pub fn app(state: AppState) -> Router {
    use axum::routing::get;
    Router::new()
        .nest("/api", api::router(state.clone()))
        .route("/docs", get(docs::redirect_root))
        .route("/docs/", get(docs::index))
        .route("/docs/{*path}", get(docs::serve))
        .fallback(spa::serve)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}
