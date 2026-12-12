//! Local Apple Silicon macOS Tart backend for Testlab (`lab-node`).
//!
//! Provides the local [`LocalTartProvider`] ([`lab_core::Provider`]), [`MacNodeMetricsProbe`]
//! ([`lab_node_proto::NodeMetricsProbe`]), [`TartConsoleDialer`]
//! ([`lab_node_proto::ConsoleDialer`]), [`TartWelcomeHooks`] ([`lab_node_proto::NodeHooks`]),
//! and the underlying [`node::RealTartRunner`] CLI orchestration and macOS host metrics probe.
//!
//! All WebSocket transport, framing, and remote RPC logic lives in `lab-node` / `lab-node-worker`
//! (Protocol v2), and the unified worker binary lives in `lab-node-bin`. Zero `libvirt`, `axum`,
//! or `sqlx` dependencies are pulled in.

pub mod local_provider;
pub mod node;

/// Apple Silicon Virtualization.framework hard cap on concurrent running macOS guests.
pub use lab_core::MAX_MACOS_CONCURRENT_VMS;

/// Local VNC console availability and passphrase reported by [`node::RealTartRunner::console_info`].
#[derive(Clone, PartialEq, Eq)]
pub struct ConsoleInfo {
    pub available: bool,
    pub password: Option<String>,
}

impl std::fmt::Debug for ConsoleInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConsoleInfo")
            .field("available", &self.available)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

pub use lab_node_proto::protocol::{RpcError, RpcErrorCode};
pub use local_provider::{
    LocalTartProvider, MacNodeMetricsProbe, TartConsoleDialer, TartWelcomeHooks,
};

pub(crate) fn lock_unpoison<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_info_debug_redacts_password() {
        let info = ConsoleInfo {
            available: true,
            password: Some("super-secret-vnc-passphrase".into()),
        };
        let rendered = format!("{info:?}");
        assert!(
            !rendered.contains("super-secret-vnc-passphrase"),
            "{rendered}"
        );
        assert!(rendered.contains("[REDACTED]"), "{rendered}");
    }
}
