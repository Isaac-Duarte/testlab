//! Thin HTTP handler for `GET /api/machines/{id}/screenshot`.

use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::IntoResponse;
use lab_core::ScreenshotQuery;
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiPath, ApiQuery, AppResult};
use crate::screenshot::ScreenshotOptions;
use crate::services::guest as svc;
use crate::state::AppState;

/// Capture a lossless PNG or WebP screenshot of a running machine's graphical display, with
/// optional cropping, full-screen coordinate grid overlay, and aspect-preserving downscaling.
#[utoipa::path(
    get,
    path = "/api/machines/{id}/screenshot",
    tag = "machines",
    params(
        ("id" = Uuid, Path, description = "Machine id"),
        ScreenshotQuery,
    ),
    responses(
        (status = 200, content_type = "image/png", body = Vec<u8>, description = "Lossless PNG or WebP screenshot with coordinate headers"),
        (status = 400, body = lab_core::ApiError, description = "Invalid crop, format, or max_long_edge parameters"),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin/shared, or imported machine"),
        (status = 404, body = lab_core::ApiError, description = "Machine not found"),
        (status = 409, body = lab_core::ApiError, description = "Machine is archived or not running"),
    )
)]
pub async fn screenshot(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(q): ApiQuery<ScreenshotQuery>,
) -> AppResult<impl IntoResponse> {
    let crop = q.resolve_crop()?;
    let opts = ScreenshotOptions {
        crop,
        grid: q.grid.unwrap_or(false),
        max_long_edge: q.max_long_edge,
        format: q.format.unwrap_or_default(),
        geometry: None,
    };
    let record_trajectory = !q.preview.unwrap_or(false);
    let processed = svc::capture_screenshot(&st, &user, id, opts, record_trajectory).await?;

    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(processed.format.content_type()),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));

    if processed.width > 0 && processed.height > 0 {
        for (name, val) in [
            ("x-image-width", processed.width),
            ("x-image-height", processed.height),
            ("x-full-width", processed.full_width),
            ("x-full-height", processed.full_height),
            ("x-crop-x", processed.crop_x),
            ("x-crop-y", processed.crop_y),
            ("x-logical-width", processed.logical_width),
            ("x-logical-height", processed.logical_height),
        ] {
            if let Ok(hv) = HeaderValue::from_str(&val.to_string()) {
                headers.insert(HeaderName::from_static(name), hv);
            }
        }
        if let Ok(hv) = HeaderValue::from_str(&processed.scale_factor.to_string()) {
            headers.insert(HeaderName::from_static("x-scale-factor"), hv);
        }
    }

    Ok((StatusCode::OK, headers, processed.bytes))
}
