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

    /// Whether this error represents a transient transport, rate-limit, or gateway failure
    /// (`Unreachable`, HTTP `429`, `502`, `503`, `504`) that job polling should retry with backoff.
    pub const fn is_transient_poll_error(&self) -> bool {
        matches!(
            self,
            Self::Unreachable { .. }
                | Self::Api {
                    status: 429 | 502 | 503 | 504,
                    ..
                }
        )
    }

    /// Optional actionable hint explaining how to fix the error.
    pub fn hint(&self) -> Option<String> {
        match self {
            Self::Api { error, .. } => error.hint.clone(),
            Self::Unreachable { .. } => Some(
                "Is labd running? Check that the server is reachable and verify the configured URL."
                    .into(),
            ),
            Self::Local { hint, .. } => hint.clone(),
        }
    }

    /// Format the error for plain-text output, including transport-neutral auth guidance on `401`.
    pub fn render(&self) -> String {
        let mut out = format!("error: {}\n", self.message());
        if let Some(h) = self.hint() {
            let _ = std::fmt::Write::write_fmt(&mut out, format_args!("  hint: {h}\n"));
        }
        if matches!(self, Self::Api { status: 401, .. }) {
            out.push_str(
                "  note: authenticate with a Bearer API token (plus Cloudflare Access service-token headers when behind Cloudflare Access), or run labd in dev mode.\n",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hints_and_render_are_transport_neutral() {
        let unreachable = ClientError::Unreachable {
            url: "http://127.0.0.1:7610".into(),
            detail: "connection refused".into(),
        };
        let hint = unreachable.hint().expect("unreachable hint");
        assert!(hint.starts_with("Is labd running?"), "{hint}");
        assert!(!hint.contains("labctl"), "{hint}");
        assert!(!hint.contains("LABCTL_"), "{hint}");

        let unauth = ClientError::Api {
            status: 401,
            error: ApiError {
                code: "unauthenticated".into(),
                message: "Couldn't identify you".into(),
                hint: Some("Pass a Bearer API token.".into()),
                field: None,
            },
        };
        let rendered = unauth.render();
        assert!(rendered.contains("  note: "), "{rendered}");
        assert!(!rendered.contains("labctl"), "{rendered}");
        assert!(!rendered.contains("LABCTL_"), "{rendered}");
    }

    #[test]
    fn transient_poll_error_classification_matches_retryable_statuses_only() {
        let api = |status: u16| ClientError::Api {
            status,
            error: ApiError {
                code: "backend".into(),
                message: "err".into(),
                hint: None,
                field: None,
            },
        };
        assert!(
            ClientError::Unreachable {
                url: "http://127.0.0.1:7610".into(),
                detail: "reset".into(),
            }
            .is_transient_poll_error()
        );
        for status in [429, 502, 503, 504] {
            assert!(api(status).is_transient_poll_error(), "status {status}");
        }
        for status in [400, 401, 403, 404, 409, 500] {
            assert!(!api(status).is_transient_poll_error(), "status {status}");
        }
        assert!(!ClientError::local("bad", None).is_transient_poll_error());
    }
}
