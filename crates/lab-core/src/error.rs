use thiserror::Error;

/// Errors carry a human message *and* a hint so the UI can always say "what to do".
#[derive(Debug, Error)]
pub enum LabError {
    #[error("{what} was not found")]
    NotFound { what: String },
    #[error("{message}")]
    Invalid {
        message: String,
        hint: Option<String>,
    },
    #[error("not enough capacity: {message}")]
    Capacity {
        message: String,
        hint: Option<String>,
    },
    #[error("you don't have permission to do that")]
    Forbidden,
    #[error("{action} is not supported for this machine type")]
    Unsupported { action: String },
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
        }
    }

    /// A short "what to do next" line for the UI, if we have one.
    pub fn hint(&self) -> Option<&str> {
        match self {
            Self::Invalid { hint, .. }
            | Self::Capacity { hint, .. }
            | Self::Backend { hint, .. } => hint.as_deref(),
            Self::Forbidden => Some("Ask an admin for access."),
            _ => None,
        }
    }

    /// Stable machine-readable code for the API.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound { .. } => "not_found",
            Self::Invalid { .. } => "invalid",
            Self::Capacity { .. } => "capacity",
            Self::Forbidden => "forbidden",
            Self::Unsupported { .. } => "unsupported",
            Self::Backend { .. } => "backend",
            Self::Other(_) => "internal",
        }
    }
}

pub type LabResult<T> = Result<T, LabError>;
