//! Shared client error type returned by [`crate::ApiTransport`] and MCP helpers.

use std::fmt;

use lab_core::ApiError;

/// Error produced when talking to `labd` (either over HTTP or in-process).
#[derive(Debug, Clone, PartialEq)]
pub enum ClientError {
    /// `labd` answered with a non-2xx status.
    Api { status: u16, error: ApiError },
    /// Couldn't talk to `labd` at all.
    Unreachable { url: String, detail: String },
    /// A problem on the caller's side (bad input, unexpected response).
    Local {
        message: String,
        hint: Option<String>,
    },
}

impl ClientError {
    /// Construct a caller-side validation or decoding error.
    pub fn local(message: impl Into<String>, hint: Option<&str>) -> Self {
        Self::Local {
            message: message.into(),
            hint: hint.map(str::to_owned),
        }
    }

    /// Human-readable error summary.
    pub fn message(&self) -> String {
        match self {
            Self::Api { error, .. } => error.message.clone(),
            Self::Unreachable { url, detail } => format!("can't reach labd at {url} ({detail})"),
            Self::Local { message, .. } => message.clone(),
        }
    }

    /// Optional actionable hint explaining how to fix the error.
    pub fn hint(&self) -> Option<String> {
        match self {
            Self::Api { error, .. } => error.hint.clone(),
            Self::Unreachable { .. } => Some(
                "Is labd running? `labctl doctor` checks it. Otherwise pass --url (or set LABCTL_URL)."
                    .into(),
            ),
            Self::Local { hint, .. } => hint.clone(),
        }
    }

    /// Format the error for CLI stderr output, including auth guidance on `401`.
    pub fn render(&self) -> String {
        let mut out = format!("error: {}\n", self.message());
        if let Some(h) = self.hint() {
            let _ = std::fmt::Write::write_fmt(&mut out, format_args!("  hint: {h}\n"));
        }
        if matches!(self, Self::Api { status: 401, .. }) {
            out.push_str(
                "  note: pass an API token with --token / LABCTL_TOKEN (plus CF_ACCESS_CLIENT_ID and CF_ACCESS_CLIENT_SECRET when behind Cloudflare Access), or run labd in dev mode. See `labctl --help`.\n",
            );
        }
        out
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for ClientError {}

/// Convenience result alias for `lab-mcp` and `labctl` client operations.
pub type ClientResult<T> = Result<T, ClientError>;
