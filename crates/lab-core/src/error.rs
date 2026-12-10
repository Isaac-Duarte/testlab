//! Typed domain errors shared across all Testlab crates.
//!
//! Every [`LabError`] carries a stable machine-readable code ([`LabError::code`]), a user-facing
//! message, and an optional actionable hint ([`LabError::hint`]) so `labd` can render consistent
//! [`crate::ApiError`] responses and the web UI can guide users on how to recover.

use thiserror::Error;

/// Domain error with a human-readable message, optional recovery hint, and stable API code.
#[derive(Debug, Error)]
pub enum LabError {
    #[error("{what} was not found")]
    NotFound { what: String },
    #[error("{message}")]
    Invalid {
        message: String,
        hint: Option<String>,
        /// The request field it is about, if one (see [`LabError::on_field`]).
        field: Option<String>,
    },
    #[error("not enough capacity: {message}")]
    Capacity {
        message: String,
        hint: Option<String>,
    },
    /// The request clashes with the current state, e.g. another operation is running.
    #[error("{message}")]
    Conflict {
        message: String,
        hint: Option<String>,
    },
    /// We don't know who is asking (missing or invalid session / token).
    #[error("Couldn't identify you")]
    Unauthenticated { hint: String },
    #[error("{message}")]
    Forbidden {
        message: String,
        hint: Option<String>,
    },
    #[error("{action} is not supported for this machine type")]
    Unsupported {
        action: String,
        /// What to do instead; labd falls back to a generic hint.
        hint: Option<String>,
    },
    #[error("backend error: {message}")]
    Backend {
        message: String,
        hint: Option<String>,
    },
    #[error(transparent)]
    Other(#[from] Box<dyn std::error::Error + Send + Sync>),
}

impl LabError {
    pub fn not_found(what: impl Into<String>) -> Self {
        Self::NotFound { what: what.into() }
    }
    pub fn invalid(message: impl Into<String>, hint: Option<&str>) -> Self {
        Self::Invalid {
            message: message.into(),
            hint: hint.map(str::to_owned),
            field: None,
        }
    }
    /// Tie a validation error to a request field (`"tenant"`, `"windows.command"`), so the
    /// UI can mark that field. Other errors are returned unchanged.
    #[must_use]
    pub fn on_field(self, name: &str) -> Self {
        match self {
            Self::Invalid { message, hint, .. } => Self::Invalid {
                message,
                hint,
                field: Some(name.to_owned()),
            },
            other => other,
        }
    }
    /// The request field a validation error is about.
    pub fn field(&self) -> Option<&str> {
        match self {
            Self::Invalid { field, .. } => field.as_deref(),
            _ => None,
        }
    }
    pub fn conflict(message: impl Into<String>, hint: Option<&str>) -> Self {
        Self::Conflict {
            message: message.into(),
            hint: hint.map(str::to_owned),
        }
    }
    pub fn unauthenticated(hint: impl Into<String>) -> Self {
        Self::Unauthenticated { hint: hint.into() }
    }
    pub fn forbidden(message: impl Into<String>, hint: Option<&str>) -> Self {
        Self::Forbidden {
            message: message.into(),
            hint: hint.map(str::to_owned),
        }
    }
    pub fn backend(message: impl Into<String>, hint: Option<&str>) -> Self {
        Self::Backend {
            message: message.into(),
            hint: hint.map(str::to_owned),
        }
    }
    pub fn unsupported(action: impl Into<String>) -> Self {
        Self::Unsupported {
            action: action.into(),
            hint: None,
        }
    }
    /// Unsupported, with a specific "what to do instead".
    pub fn unsupported_with_hint(action: impl Into<String>, hint: &str) -> Self {
        Self::Unsupported {
            action: action.into(),
            hint: Some(hint.to_owned()),
        }
    }

    /// A short "what to do next" line for the UI, if we have one.
    pub fn hint(&self) -> Option<&str> {
        match self {
            Self::Invalid { hint, .. }
            | Self::Capacity { hint, .. }
            | Self::Conflict { hint, .. }
            | Self::Backend { hint, .. }
            | Self::Unsupported { hint, .. } => hint.as_deref(),
            Self::Forbidden { hint, .. } => hint.as_deref().or(Some("Ask an admin for access.")),
            Self::Unauthenticated { hint } => Some(hint),
            _ => None,
        }
    }

    /// Stable machine-readable code for the API.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound { .. } => "not_found",
            Self::Invalid { .. } => "invalid",
            Self::Capacity { .. } => "capacity",
            Self::Conflict { .. } => "conflict",
            Self::Unauthenticated { .. } => "unauthenticated",
            Self::Forbidden { .. } => "forbidden",
            Self::Unsupported { .. } => "unsupported",
            Self::Backend { .. } => "backend",
            Self::Other(_) => "internal",
        }
    }
}

pub type LabResult<T> = Result<T, LabError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_and_hints() {
        let e = LabError::unauthenticated("Sign in through Cloudflare Access or pass an API token");
        assert_eq!(e.code(), "unauthenticated");
        assert_eq!(
            e.hint(),
            Some("Sign in through Cloudflare Access or pass an API token")
        );
        let e = LabError::conflict("busy", Some("wait"));
        assert_eq!(
            (e.code(), e.to_string().as_str(), e.hint()),
            ("conflict", "busy", Some("wait"))
        );
        let e = LabError::forbidden("Only the owner can do that", None);
        assert_eq!(e.to_string(), "Only the owner can do that");
        assert_eq!(e.hint(), Some("Ask an admin for access."));
    }
}
