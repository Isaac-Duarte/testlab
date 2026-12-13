//! OS catalog, image library (admins manage it) and a machine's guest login.

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use lab_core::{
    BuildImageRequest, CatalogResponse, DownloadImageRequest, Image, Job, LabError, LabResult,
    MachineLogin, MakeImageRequest, MakeImageResponse, OsFamily, RegisterImageRequest,
    UpdateImageRequest,
};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::db;
use crate::error::{ApiJson, ApiPath, AppResult};
use crate::images::{ImageLibrary, store};
use crate::services::machines::{self, load_manageable, load_usable};
use crate::state::AppState;

fn library(st: &AppState) -> LabResult<&ImageLibrary> {
    st.images.library().ok_or_else(|| {
        LabError::unsupported("managing images (this labd runs without an image library)")
    })
}

async fn audit_image(
    st: &AppState,
    user: &CurrentUser,
    action: &str,
    target: Option<String>,
    detail: serde_json::Value,
) -> LabResult<()> {
    db::audit(
        &st.db,
        Some(&user.0),
        action,
        "image",
        target,
        user.audit_detail(detail),
    )
    .await
}

/// What can be created right now (with the reason when not), and the size presets.
#[utoipa::path(get, path = "/api/catalog", tag = "images",
    responses((status = 200, body = CatalogResponse)))]
pub async fn catalog(
    State(st): State<AppState>,
    _user: CurrentUser,
) -> AppResult<ApiJson<CatalogResponse>> {
    let mut resp = st.images.catalog(&st.db).await?;
    crate::estimates::fill(&st.db, &mut resp).await?;
    Ok(ApiJson(resp))
}

/// Every installer disc and golden image in the library.
#[utoipa::path(get, path = "/api/images", tag = "images",
    responses((status = 200, body = Vec<Image>)))]
pub async fn list_images(
    State(st): State<AppState>,
    _user: CurrentUser,
) -> AppResult<ApiJson<Vec<Image>>> {
    let list = match st.images.library() {
        Some(lib) => lib.list(&st.db).await?,
        None => vec![],
    };
    Ok(ApiJson(list))
}

/// Admins: download a catalog entry's file (checked against its SHA-256). 202 + job.
#[utoipa::path(post, path = "/api/images/download", tag = "images",
    request_body = DownloadImageRequest,
    responses((status = 202, body = Job), (status = 403, body = lab_core::ApiError),
        (status = 409, body = lab_core::ApiError, description = "Already downloaded or in progress")))]
pub async fn download_image(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(req): ApiJson<DownloadImageRequest>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;
    let job = library(&st)?
        .start_download(&st, user.0.id, &req.catalog_id)
        .await?;
    audit_image(
        &st,
        &user,
        "image.download",
        Some(req.catalog_id.clone()),
        serde_json::json!({ "job": job.id }),
    )
    .await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Admins: use a file that's already on the host (e.g. a Windows ISO or custom ISO). It is
/// never moved, modified or deleted by Testlab. 202 + the checksum job.
#[utoipa::path(post, path = "/api/images/register", tag = "images",
    request_body = RegisterImageRequest,
    responses((status = 202, body = Job), (status = 400, body = lab_core::ApiError), (status = 403, body = lab_core::ApiError)))]
pub async fn register_image(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(req): ApiJson<RegisterImageRequest>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;
    let required_node_labels = lab_core::validate_node_labels(&req.required_node_labels)
        .map_err(|e| e.on_field("required_node_labels"))?;
    let lib = library(&st)?;
    let catalog_id = req
        .catalog_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (job, target, detail) = if let Some(cid) = catalog_id {
        let job = lib
            .register(&st, user.0.id, cid, &req.path, required_node_labels)
            .await?;
        (job, cid.to_owned(), serde_json::json!({ "path": req.path }))
    } else {
        let raw_name = req.name.as_deref().ok_or_else(|| {
            LabError::invalid(
                "name is required when registering a custom ISO",
                Some(
                    "Provide a 1-64 character display name, or pass catalog_id for a catalog ISO.",
                ),
            )
            .on_field("name")
        })?;
        let os = match req.os {
            Some(os @ (OsFamily::Linux | OsFamily::Windows)) => os,
            Some(OsFamily::MacOs) => {
                return Err(LabError::invalid(
                    "Custom ISOs are only supported for Linux and Windows",
                    Some("Pick Linux or Windows."),
                )
                .on_field("os")
                .into());
            }
            None => {
                return Err(LabError::invalid(
                    "os is required when registering a custom ISO",
                    Some("Pass \"linux\" or \"windows\"."),
                )
                .on_field("os")
                .into());
            }
        };
        let description = req.description.as_deref().unwrap_or("");
        let (image_id, job) = lib
            .register_custom_iso(
                &st,
                &user.0,
                raw_name,
                os,
                description,
                &req.path,
                required_node_labels,
            )
            .await?;
        (
            job,
            image_id.to_string(),
            serde_json::json!({ "name": raw_name.trim(), "os": os, "path": req.path }),
        )
    };
    let mut detail = detail;
    if let Some(obj) = detail.as_object_mut() {
        obj.insert("job".into(), serde_json::json!(job.id));
    }
    audit_image(&st, &user, "image.register", Some(target), detail).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Admins: build the golden image machines are cloned from. Windows: a fully unattended
/// install (about 15 minutes). Cloud images: the verified download. 202 + job.
#[utoipa::path(post, path = "/api/images/build", tag = "images",
    request_body = BuildImageRequest,
    responses((status = 202, body = Job), (status = 400, body = lab_core::ApiError), (status = 403, body = lab_core::ApiError)))]
pub async fn build_image(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(req): ApiJson<BuildImageRequest>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;
    let required_node_labels = lab_core::validate_node_labels(&req.required_node_labels)
        .map_err(|e| e.on_field("required_node_labels"))?;
    let job = library(&st)?
        .start_build_with_labels(
            &st,
            user.0.id,
            &req.catalog_id,
            req.keep_vm_on_failure,
            required_node_labels,
        )
        .await?;
    audit_image(
        &st,
        &user,
        "image.build",
        Some(req.catalog_id.clone()),
        serde_json::json!({ "job": job.id }),
    )
    .await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// The image if `user` may change or delete it: operators/admins any; members only a custom image
/// they made; viewers never.
async fn load_changeable(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    what: &str,
) -> LabResult<Image> {
    user.require_not_viewer()?;
    let img = store::get_image(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That image"))?
        .image;
    if user.is_operator_or_admin() {
        return Ok(img);
    }
    let creator = img
        .custom
        .as_ref()
        .map(|c| (c.created_by, c.created_by_login.as_str()))
        .or_else(|| {
            img.custom_iso
                .as_ref()
                .map(|c| (c.created_by, c.created_by_login.as_str()))
        });
    match creator {
        Some((created_by, _)) if created_by == user.0.id => Ok(img),
        Some((_, login)) => Err(LabError::forbidden(
            format!(
                "Only {login} (who made it) or an operator/admin can {what} {}",
                img.name
            ),
            Some(&format!("Ask {login}, an operator, or an admin.")),
        )),
        None => Err(LabError::forbidden(
            format!("Only operators and admins can {what} catalog images"),
            Some("Ask an operator or admin."),
        )),
    }
}

/// Delete an image: human admins any, members a custom image they made, and scoped `lab:vm`
/// API tokens custom base images only (never catalog images; must match `machine_prefix` if
/// set). Refused while a machine is cloned from it or a golden image was built from it
/// (ADR-0002 #9). Registered host files are only forgotten, never deleted.
#[utoipa::path(delete, path = "/api/images/{id}", tag = "images",
    params(("id" = Uuid, Path, description = "Image id")),
    responses((status = 204), (status = 403, body = lab_core::ApiError),
        (status = 404, body = lab_core::ApiError),
        (status = 409, body = lab_core::ApiError, description = "In use or pending")))]
pub async fn delete_image(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<StatusCode> {
    let img = load_changeable(&st, &user, id, "delete").await?;
    user.check_delete_image(&img)?;
    let img = library(&st)?.delete(&st, id).await?;
    audit_image(
        &st,
        &user,
        "image.delete",
        Some(id.to_string()),
        serde_json::json!({ "name": img.name, "path": img.path }),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Rename a custom image or custom ISO, or update its description (creator or admin).
#[utoipa::path(patch, path = "/api/images/{id}", tag = "images",
    params(("id" = Uuid, Path, description = "Image id")),
    request_body = UpdateImageRequest,
    responses((status = 200, body = Image), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError)))]
pub async fn update_image(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<UpdateImageRequest>,
) -> AppResult<ApiJson<Image>> {
    user.require_human_session()?;
    let img = load_changeable(&st, &user, id, "change").await?;
    let required_node_labels = req
        .required_node_labels
        .as_deref()
        .map(lab_core::validate_node_labels)
        .transpose()
        .map_err(|e| e.on_field("required_node_labels"))?;
    let is_custom = img.custom.is_some() || img.custom_iso.is_some();
    if !is_custom {
        if req.name.is_some() || req.description.is_some() || req.os.is_some() {
            return Err(LabError::invalid(
                "Catalog images can't be renamed",
                Some(
                    "Only custom base images and custom ISOs have a name and description to edit.",
                ),
            )
            .into());
        }
        if let Some(ref labels) = required_node_labels {
            store::update_image_required_node_labels(&st.db, id, labels).await?;
            audit_image(
                &st,
                &user,
                "image.update",
                Some(id.to_string()),
                serde_json::json!({ "required_node_labels": labels, "was": img.name }),
            )
            .await?;
        }
        let img = store::get_image(&st.db, id)
            .await?
            .ok_or_else(|| LabError::not_found("That image"))?
            .image;
        return Ok(ApiJson(img));
    }
    if req.os.is_some() && img.custom_iso.is_none() {
        return Err(
            LabError::invalid("Operating system can only be changed on custom ISOs", None)
                .on_field("os")
                .into(),
        );
    }
    if let Some(OsFamily::MacOs) = req.os {
        return Err(LabError::invalid(
            "Custom ISOs are only supported for Linux and Windows",
            Some("Pick Linux or Windows."),
        )
        .on_field("os")
        .into());
    }
    let name = req
        .name
        .as_deref()
        .map(crate::images::custom::validate_name)
        .transpose()?;
    let description = req
        .description
        .as_deref()
        .map(crate::images::custom::validate_description)
        .transpose()?;
    if let Some(n) = &name
        && store::custom_name_taken(&st.db, img.kind, n, Some(id)).await?
    {
        let label = if img.custom_iso.is_some() {
            "custom ISO"
        } else {
            "base image"
        };
        return Err(LabError::invalid(
            format!("There's already a {label} called \"{n}\""),
            Some("Pick a different name."),
        )
        .on_field("name")
        .into());
    }
    store::update_custom_image(
        &st.db,
        id,
        name.as_deref(),
        description.as_deref(),
        req.os,
        required_node_labels.as_deref(),
    )
    .await?;
    audit_image(
        &st,
        &user,
        "image.update",
        Some(id.to_string()),
        serde_json::json!({
            "name": name,
            "description": description,
            "os": req.os,
            "required_node_labels": required_node_labels,
            "was": img.name,
        }),
    )
    .await?;
    let img = store::get_image(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That image"))?
        .image;
    Ok(ApiJson(img))
}

/// Make a base image from a Windows or Linux machine (its owner or an admin). The machine
/// is generalized (sysprep on Windows, cloud-init on Linux) under a safety snapshot and put
/// back as it was afterwards; the image is independent of the image the machine came from.
/// 202 + the image (pending) and the job.
#[utoipa::path(post, path = "/api/machines/{id}/make-image", tag = "images",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = MakeImageRequest,
    responses((status = 202, body = MakeImageResponse),
        (status = 400, body = lab_core::ApiError, description = "Not a supported Windows or Linux machine made by Testlab, or a bad name"),
        (status = 403, body = lab_core::ApiError),
        (status = 409, body = lab_core::ApiError, description = "Busy, not running or stopped, or not enough disk space")))]
pub async fn make_image(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<MakeImageRequest>,
) -> AppResult<(StatusCode, ApiJson<MakeImageResponse>)> {
    let m = load_manageable(&st, &user, id, "make a base image from it").await?;
    let (image, job) = crate::images::custom::start(&st, &user.0, m.clone(), &req).await?;
    machines::audit(
        &st,
        &user,
        "image.create_from_machine",
        &m,
        serde_json::json!({ "image": image.id, "image_name": image.name, "job": job.id }),
    )
    .await?;
    Ok((
        StatusCode::ACCEPTED,
        ApiJson(MakeImageResponse { image, job }),
    ))
}

/// Admins: the log of a golden-image build job (plain text).
#[utoipa::path(get, path = "/api/images/logs/{job_id}", tag = "images",
    params(("job_id" = Uuid, Path, description = "The build job's id")),
    responses((status = 200, content_type = "text/plain", body = String), (status = 404, body = lab_core::ApiError)))]
pub async fn build_log(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(job_id): ApiPath<Uuid>,
) -> AppResult<impl IntoResponse> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;
    let path = library(&st)?.log_path(job_id);
    let text = tokio::fs::read_to_string(&path)
        .await
        .map_err(|_| LabError::not_found("A build log for that job"))?;
    Ok(([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text))
}

/// The local account inside the machine, for anyone who may use it (owner, admins, and
/// everyone when it is shared). Every reveal is audited; the password is never logged.
#[utoipa::path(get, path = "/api/machines/{id}/login", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 200, body = MachineLogin), (status = 403, body = lab_core::ApiError),
        (status = 404, body = lab_core::ApiError, description = "No such machine, or it has no Testlab-made account")))]
pub async fn machine_login(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<MachineLogin>> {
    user.require_human_session()?;
    let m = load_usable(&st, &user, id).await?;
    let g = store::get_guest(&st.db, &st.secrets, m.id)
        .await?
        .ok_or_else(|| {
            LabError::not_found(format!(
                "A Testlab-made login for {} (it wasn't created from a golden image)",
                m.name
            ))
        })?;
    if g.password.is_empty() {
        return Err(LabError::conflict(
            format!("{}'s password can't be decrypted with this server's key", m.name),
            Some(&format!(
                "The key file ({}) was replaced. Restore the original key from backup; otherwise sign in to the machine another way (such as the VNC display) and reset the password.",
                st.secrets.path().display()
            )),
        )
        .into());
    }
    machines::audit(
        &st,
        &user,
        "machine.login.reveal",
        &m,
        serde_json::json!({ "username": g.username }),
    )
    .await?;
    Ok(ApiJson(MachineLogin {
        username: g.username,
        password: g.password,
        hostname: g.hostname,
    }))
}
