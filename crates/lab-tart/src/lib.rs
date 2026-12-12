//! Local Apple Silicon macOS Tart backend for Testlab (`lab-node`).
//!
//! Provides the local [`LocalTartProvider`] ([`lab_core::Provider`]), [`MacNodeMetricsProbe`]
//! ([`lab_node::client::NodeMetricsProbe`]), [`TartConsoleDialer`]
//! ([`lab_node::client::ConsoleDialer`]), [`TartWelcomeHooks`] ([`lab_node::client::NodeHooks`]),
//! and the underlying [`node::TartRunner`] CLI orchestration and macOS host metrics probe.
//!
//! All WebSocket transport, framing, and remote RPC logic lives in [`lab_node`] (Protocol v2),
//! and the unified worker binary lives in `lab-node-bin`. Zero `libvirt`, `axum`, or `sqlx`
//! dependencies are pulled in.

pub mod local_provider;
pub mod node;
pub mod rfb;

/// Apple Silicon Virtualization.framework hard cap on concurrent running macOS guests.
pub const MAX_MACOS_CONCURRENT_VMS: u32 = 2;

/// Local VNC console availability and passphrase reported by [`node::TartRunner::console_info`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleInfo {
    pub available: bool,
    pub password: Option<String>,
}

pub use lab_node::protocol::{RpcError, RpcErrorCode};
pub use local_provider::{
    LocalTartProvider, MacNodeMetricsProbe, TartConsoleDialer, TartWelcomeHooks,
};

pub(crate) fn lock_unpoison<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
