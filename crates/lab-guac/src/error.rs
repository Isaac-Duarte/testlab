//! Typed errors returned during `guacd` connection, handshake, and instruction parsing.
//!
//! Every [`GuacError`] exposes an actionable UI recovery line through [`GuacError::hint`] so
//! `labd` can surface clear next steps when a browser console fails to open.

use crate::protocol::ParseError;

/// Error returned while mapping console endpoints, connecting to `guacd`, or running its
/// handshake.
#[derive(Debug, thiserror::Error)]
pub enum GuacError {
    /// guacd isn't listening (not started, wrong `guacd_addr`).
    #[error("couldn't reach guacd at {addr}: {source}")]
    Connect {
        addr: String,
        source: std::io::Error,
    },
    #[error("guacd connection failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("guacd sent something unexpected: {0}")]
    Protocol(String),
    #[error(transparent)]
    Parse(#[from] ParseError),
    /// guacd accepted the TCP connection but dropped it after `select`: its build has no
    /// plugin for this protocol (guacd logs "Support for protocol ... is not installed").
    #[error("guacd has no support for the {protocol} protocol")]
    ProtocolUnavailable { protocol: String },
    /// We know up front that this kind of console can't go through guacd.
    #[error("{what} consoles can't be shown in the browser")]
    Unsupported {
        what: &'static str,
        hint: &'static str,
    },
    /// guacd answered with an `error` instruction during the handshake.
    #[error("guacd refused the connection: {message} (status {status:#06x})")]
    Upstream { status: u16, message: String },
    #[error("timed out while {0}")]
    Timeout(&'static str),
    #[error("guacd closed the connection while {0}")]
    Closed(&'static str),
}

impl GuacError {
    /// A "what to do" line for the UI.
    pub fn hint(&self) -> &str {
        match self {
            Self::Connect { .. } => {
                "Ask an admin to start guacd: docker compose -f deploy/guacd/compose.yaml up -d"
            }
            Self::ProtocolUnavailable { .. } => {
                "Ask an admin to check which protocols the guacd image supports."
            }
            Self::Unsupported { hint, .. } => hint,
            Self::Timeout(_) => "Try again. If it keeps happening, check that guacd is healthy.",
            _ => {
                "Try again. If it keeps happening, check the guacd logs (docker logs testlab-guacd)."
            }
        }
    }
}

pub type GuacResult<T> = Result<T, GuacError>;
