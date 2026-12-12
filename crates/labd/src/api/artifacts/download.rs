//! Scoped worker artifact download routes (`/api/node/artifacts/*`).

use std::path::{Path, PathBuf};

use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use lab_core::{ImageKind, LabError};
use tower_http::services::ServeFile;

use crate::api::nodes::OptionalPeer;
use crate::artifacts::{
    ArtifactDownload, golden_key, is_valid_r2_image_key, iso_key, normalize_sha256, pack_key,
};
use crate::config::ArtifactBackend;
use crate::db;
use crate::error::{ApiPath, AppError};
use crate::images::store as image_store;
use crate::packs::store as pack_store;
use crate::state::AppState;

use super::{json_error, require_node_auth};

async fn serve_download_action(action: ArtifactDownload, req: Request) -> Response {
    match action {
        ArtifactDownload::PresignedRedirect { url, .. } => {
            let Ok(loc) = HeaderValue::from_str(&url) else {
                return AppError::from(LabError::backend(
                    "Presigned URL was not valid ASCII",
                    None,
                ))
                .into_response();
            };
            (
                StatusCode::FOUND,
                [
                    (header::LOCATION, loc),
                    (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                ],
            )
                .into_response()
        }
        ArtifactDownload::LocalFile(path) => match ServeFile::new(&path).try_call(req).await {
            Ok(resp) => resp.into_response(),
            Err(e) => AppError::from(LabError::backend(
                format!("Couldn't serve artifact {}: {e}", path.display()),
                None,
            ))
            .into_response(),
        },
    }
}

/// Worker node download for content-addressed golden images, ISOs, or an active archive restore
/// explicitly assigned to the authenticated `node_id` (§6.2, §8.2).
///
/// Returns `302 Found` to a 15-minute presigned R2 `GET` URL in R2 mode, or streams `200`/`206`
/// RFC 9110 `Range`/`If-Range`/`HEAD` responses via `tower-http/fs` `ServeFile` in `LocalFS` mode.
pub async fn node_download_artifact(
    State(st): State<AppState>,
    OptionalPeer(peer): OptionalPeer,
    ApiPath(raw_sha256): ApiPath<String>,
    req: Request,
) -> Response {
    let node = match require_node_auth(&st, peer, req.headers()).await {
        Ok(n) => n,
        Err(resp) => return resp,
    };
    let sha256 = match normalize_sha256(&raw_sha256) {
        Ok(s) => s,
        Err(e) => return AppError::from(e).into_response(),
    };

    // 1. Authorized `ready` golden or ISO image in `images`.
    match image_store::find_ready_image_by_sha256(&st.db, &sha256).await {
        Ok(Some(rec)) => {
            let action = if st.artifacts.backend() == ArtifactBackend::R2 {
                let key = if is_valid_r2_image_key(&rec.image.path) {
                    rec.image.path.clone()
                } else {
                    let key_res = match rec.image.kind {
                        ImageKind::Golden => golden_key(&sha256),
                        ImageKind::Iso => iso_key(&sha256),
                    };
                    match key_res {
                        Ok(k) => k,
                        Err(e) => return AppError::from(e).into_response(),
                    }
                };
                st.artifacts.download_action(&key).await
            } else {
                let key_res = match rec.image.kind {
                    ImageKind::Golden => golden_key(&sha256),
                    ImageKind::Iso => iso_key(&sha256),
                };
                let key = match key_res {
                    Ok(k) => k,
                    Err(e) => return AppError::from(e).into_response(),
                };
                // LocalFS: prefer the recorded image file path when present on disk (supporting
                // existing catalog/registered files as well as sha256-addressed uploads), always
                // enforcing Storage removable-mount guards.
                let recorded = PathBuf::from(&rec.image.path);
                if !rec.image.path.is_empty() && recorded.is_file() {
                    if let Err(e) = st.storage.require_readable(&recorded) {
                        return AppError::from(e).into_response();
                    }
                    Ok(ArtifactDownload::LocalFile(recorded))
                } else {
                    st.artifacts.download_action(&key).await
                }
            };
            return match action {
                Ok(a) => serve_download_action(a, req).await,
                Err(e) => AppError::from(e).into_response(),
            };
        }
        Ok(None) => {}
        Err(e) => return AppError::from(e).into_response(),
    }

    // 2. Authorized active archive restore explicitly assigned to *this* authenticated `node_id`.
    let restoring = match db::list_restoring_archives_for_node(&st.db, &node.id).await {
        Ok(rows) => rows,
        Err(e) => return AppError::from(e).into_response(),
    };
    for (_machine_id, archive_path) in restoring {
        let dir = Path::new(&archive_path);
        let Ok(manifest) = crate::services::archive::read_manifest(dir).await else {
            continue;
        };
        let Some(ref art_sha) = manifest.archive_sha256 else {
            continue;
        };
        if !art_sha.eq_ignore_ascii_case(&sha256) {
            continue;
        }
        let Some(ref art_key) = manifest.archive_object_key else {
            continue;
        };
        return match st.artifacts.download_action(art_key).await {
            Ok(action) => serve_download_action(action, req).await,
            Err(e) => AppError::from(e).into_response(),
        };
    }

    json_error(
        StatusCode::NOT_FOUND,
        "not_found",
        "Artifact not found or not authorized for this node",
        None,
    )
}

/// Worker node download for content-addressed software pack artifacts (`GET /api/node/artifacts/pack/{sha256}`, §9.3).
pub async fn node_download_pack_artifact(
    State(st): State<AppState>,
    OptionalPeer(peer): OptionalPeer,
    ApiPath(raw_sha256): ApiPath<String>,
    req: Request,
) -> Response {
    let _node = match require_node_auth(&st, peer, req.headers()).await {
        Ok(n) => n,
        Err(resp) => return resp,
    };
    let sha256 = match normalize_sha256(&raw_sha256) {
        Ok(s) => s,
        Err(e) => return AppError::from(e).into_response(),
    };

    match pack_store::count_artifact_sha256_refs(&st.db, &sha256).await {
        Ok(0) => {
            return json_error(
                StatusCode::NOT_FOUND,
                "not_found",
                "Pack artifact not found",
                None,
            );
        }
        Ok(_) => {}
        Err(e) => return AppError::from(e).into_response(),
    }

    let key = match pack_key(&sha256) {
        Ok(k) => k,
        Err(e) => return AppError::from(e).into_response(),
    };
    match st.artifacts.download_action(&key).await {
        Ok(action) => serve_download_action(action, req).await,
        Err(e) => AppError::from(e).into_response(),
    }
}
