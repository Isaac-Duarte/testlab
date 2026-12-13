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
#[utoipa::path(
    get,
    path = "/api/node/artifacts/{sha256}",
    tag = "host",
    params(("sha256" = String, Path, description = "Lowercase 64-hex SHA-256 digest of the artifact")),
    responses(
        (status = 200, content_type = "application/octet-stream", description = "Artifact stream in LocalFS mode"),
        (status = 302, description = "Presigned object-store download redirect in R2 mode"),
        (status = 401, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError),
        (status = 404, body = lab_core::ApiError),
    )
)]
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
                if !rec.image.path.is_empty()
                    && tokio::fs::metadata(&recorded)
                        .await
                        .is_ok_and(|m| m.is_file())
                {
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
#[utoipa::path(
    get,
    path = "/api/node/artifacts/pack/{sha256}",
    tag = "host",
    params(("sha256" = String, Path, description = "Lowercase 64-hex SHA-256 digest of the pack artifact")),
    responses(
        (status = 200, content_type = "application/octet-stream", description = "Pack artifact stream in LocalFS mode"),
        (status = 302, description = "Presigned object-store download redirect in R2 mode"),
        (status = 401, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError),
        (status = 404, body = lab_core::ApiError),
    )
)]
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use lab_core::{Image, ImageKind, ImageState, ProviderKind};
    use sha2::{Digest as _, Sha256};
    use tower::ServiceExt as _;
    use uuid::Uuid;

    use crate::capacity::FixedProbe;
    use crate::config::Config;
    use crate::db::{self, TestDb};
    use crate::images::FakeImages;
    use crate::images::store as image_store;
    use crate::providers::NodeRegistry;
    use crate::secrets::SecretBox;
    use crate::state::{AppState, Deps};
    use crate::test_support::{HeaderIdentity, roomy_host};

    #[tokio::test]
    async fn local_fs_download_holds_node_artifacts_concurrency_permit_until_body_consumed() {
        let tdb = TestDb::create().await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let config = Config {
            data_dir: tmp.path().to_path_buf(),
            ..Config::default()
        };
        let state = AppState::try_new(Deps {
            config,
            db: tdb.pool.clone(),
            nodes: Arc::new(NodeRegistry::new()),
            auth: Arc::new(HeaderIdentity),
            probe: Arc::new(FixedProbe::new(roomy_host())),
            images: Arc::new(FakeImages),
            secrets: Arc::new(SecretBox::ephemeral()),
        })
        .unwrap();

        // Register a worker node with a valid `labnode_` token.
        let (admin, _) = db::upsert_user(&tdb, "admin@example.com", "Admin")
            .await
            .unwrap();
        let (_, raw_join) = db::create_join_token(&tdb, admin.id, Some("worker-1"), None, 3600)
            .await
            .unwrap();
        let (_node, node_secret) = db::claim_join_token_and_register_node(
            &tdb,
            &raw_join,
            "worker-1",
            "Worker 1",
            ProviderKind::Libvirt,
            "x86_64",
            4096,
            None,
        )
        .await
        .unwrap();

        // Create a real file on disk and insert a ready golden image row.
        let payload = vec![b'A'; 128 * 1024];
        let sha = hex::encode(Sha256::digest(&payload));
        let file_path = tmp.path().join("golden.qcow2");
        tokio::fs::write(&file_path, &payload).await.unwrap();
        image_store::insert_image(
            &tdb,
            &image_store::ImageRecord {
                image: Image {
                    id: Uuid::new_v4(),
                    catalog_id: "ubuntu-24.04".into(),
                    kind: ImageKind::Golden,
                    name: "Ubuntu Golden".into(),
                    path: file_path.to_string_lossy().into_owned(),
                    state: ImageState::Ready,
                    size_bytes: Some(payload.len() as u64),
                    sha256: Some(sha.clone()),
                    managed: true,
                    used_by: 0,
                    used_by_names: vec![],
                    job_id: None,
                    error: None,
                    created_at: db::now(),
                    custom: None,
                    custom_iso: None,
                    baked_packs: vec![],
                    required_node_labels: vec![],
                },
                source_url: None,
                built_from: None,
            },
        )
        .await
        .unwrap();

        // Drain all permits except 1 so a single active streaming download saturates the semaphore.
        let drain_count = state.node_artifacts_concurrency.available_permits() - 1;
        let _held = state
            .node_artifacts_concurrency
            .clone()
            .try_acquire_many_owned(drain_count as u32)
            .unwrap();
        assert_eq!(state.node_artifacts_concurrency.available_permits(), 1);

        let app = crate::app(state.clone());
        let make_req = || {
            Request::builder()
                .uri(format!("/api/node/artifacts/{sha}"))
                .header(header::AUTHORIZATION, format!("Bearer {node_secret}"))
                .body(Body::empty())
                .unwrap()
        };

        // 1st download opens the ServeFile stream: permit must remain held before body is read.
        let resp1 = app.clone().oneshot(make_req()).await.unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);
        assert_eq!(
            state.node_artifacts_concurrency.available_permits(),
            0,
            "ServeFile response must keep node_artifacts_concurrency permit held until streamed"
        );

        // 2nd concurrent download must be rejected with 503 while 1st response body is open.
        let resp2 = app.clone().oneshot(make_req()).await.unwrap();
        assert_eq!(resp2.status(), StatusCode::SERVICE_UNAVAILABLE);

        // Drain 1st body -> verifies bytes and releases the permit.
        let body1 = axum::body::to_bytes(resp1.into_body(), 256 * 1024)
            .await
            .unwrap();
        assert_eq!(body1.len(), payload.len());
        assert_eq!(state.node_artifacts_concurrency.available_permits(), 1);

        // Subsequent download succeeds again.
        let resp3 = app.oneshot(make_req()).await.unwrap();
        assert_eq!(resp3.status(), StatusCode::OK);
        drop(resp3);
        assert_eq!(state.node_artifacts_concurrency.available_permits(), 1);
    }
}
