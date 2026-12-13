//! Domain service layer backing the HTTP API handlers.
//!
//! Keeps Axum handlers in [`crate::api`] thin by separating access control, validation,
//! quota/capacity admission, and background job orchestration from HTTP extractors and
//! status mapping.

pub mod archive;
pub mod guest;
pub mod hitl;
pub mod machines;
pub mod node_updates;
pub mod packs;
pub mod runbooks;
pub mod secret_input;
pub mod trajectory;
