//! One mapping from errors to HTTP responses: every non-2xx body is a `lab_core::ApiError`.

use axum::extract::FromRequest;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use lab_core::{ApiError, LabError};

pub const SIGN_IN_HINT: &str = "Open Testlab through Tailscale";

/// The error type of every handler. Wraps [`LabError`] (which lives in lab-core, so we can't
/// implement axum's `IntoResponse` on it directly) and adds what lab-core has no variant for.
#[derive(Debug)]
pub enum AppError {
    Lab(LabError),
    /// No Tailscale identity for this request.
    Unauthenticated {
        hint: String,
    },
}

pub type AppResult<T> = Result<T, AppError>;

impl From<LabError> for AppError {
    fn from(e: LabError) -> Self {
        Self::Lab(e)
    }
}

impl AppError {
    pub fn unauthenticated() -> Self {
        Self::Unauthenticated {
            hint: SIGN_IN_HINT.into(),
        }
    }

    pub fn status(&self) -> StatusCode {
        match self {
            Self::Unauthenticated { .. } => StatusCode::UNAUTHORIZED,
            Self::Lab(e) => match e {
                LabError::NotFound { .. } => StatusCode::NOT_FOUND,
                LabError::Invalid { .. } => StatusCode::BAD_REQUEST,
                LabError::Capacity { .. } => StatusCode::CONFLICT,
                LabError::Forbidden => StatusCode::FORBIDDEN,
                LabError::Unsupported { .. } => StatusCode::UNPROCESSABLE_ENTITY,
                LabError::Backend { .. } => StatusCode::BAD_GATEWAY,
                LabError::Other(_) => StatusCode::INTERNAL_SERVER_ERROR,
            },
        }
    }

    pub fn body(&self) -> ApiError {
        match self {
            Self::Unauthenticated { hint } => ApiError {
                code: "unauthenticated".into(),
                message: "We couldn't tell who you are".into(),
                hint: Some(hint.clone()),
            },
            Self::Lab(e) => api_error(e),
        }
    }
}

/// `LabError` → `ApiError`, but never leak internal error text to the browser.
pub fn api_error(e: &LabError) -> ApiError {
    match e {
        LabError::Other(_) => ApiError {
            code: "internal".into(),
            message: "Something went wrong inside labd".into(),
            hint: Some(
                "Try again. If it keeps happening, check the labd logs (journalctl -u labd)."
                    .into(),
            ),
        },
        LabError::NotFound { .. } => ApiError {
            hint: Some("It may have been deleted. Refresh the page.".into()),
            ..ApiError::from(e)
        },
        LabError::Unsupported { .. } => ApiError {
            hint: Some("This machine's backend can't do that yet.".into()),
            ..ApiError::from(e)
        },
        _ => ApiError::from(e),
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = self.status();
        if let Self::Lab(LabError::Other(e)) = &self {
            tracing::error!(error = %e, "internal error");
        } else if status.is_server_error() {
            tracing::warn!(error = ?self, "request failed");
        }
        (status, axum::Json(self.body())).into_response()
    }
}

/// `Box<dyn Error>` → `LabError::Other`, for `?` on sqlx/io errors.
pub fn internal(e: impl std::error::Error + Send + Sync + 'static) -> LabError {
    LabError::Other(Box::new(e))
}

const BODY_HINT: &str = "Check the request against the API schema at /api/openapi.json.";

impl From<JsonRejection> for AppError {
    fn from(r: JsonRejection) -> Self {
        LabError::invalid(
            format!("Invalid request body: {}", r.body_text()),
            Some(BODY_HINT),
        )
        .into()
    }
}
impl From<PathRejection> for AppError {
    fn from(r: PathRejection) -> Self {
        LabError::invalid(format!("Invalid URL: {}", r.body_text()), Some(BODY_HINT)).into()
    }
}
impl From<QueryRejection> for AppError {
    fn from(r: QueryRejection) -> Self {
        LabError::invalid(
            format!("Invalid query string: {}", r.body_text()),
            Some(BODY_HINT),
        )
        .into()
    }
}

/// `Json<T>` whose rejections are `ApiError`s.
#[derive(FromRequest)]
#[from_request(via(axum::Json), rejection(AppError))]
pub struct ApiJson<T>(pub T);

impl<T: serde::Serialize> IntoResponse for ApiJson<T> {
    fn into_response(self) -> Response {
        axum::Json(self.0).into_response()
    }
}

/// `Path<T>` whose rejections are `ApiError`s.
#[derive(axum::extract::FromRequestParts)]
#[from_request(via(axum::extract::Path), rejection(AppError))]
pub struct ApiPath<T>(pub T);

/// `Query<T>` whose rejections are `ApiError`s.
#[derive(axum::extract::FromRequestParts)]
#[from_request(via(axum::extract::Query), rejection(AppError))]
pub struct ApiQuery<T>(pub T);
