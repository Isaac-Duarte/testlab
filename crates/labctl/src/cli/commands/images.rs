//! Image library commands (`labctl images` and `labctl image <subcommand>`).

use super::{Context, PendingJob};
use crate::cli::args::ImageCommand;
use crate::client::{ClientError, resolve_image};
use crate::render;

pub(crate) async fn list(ctx: &mut Context<'_>) -> Result<(), ClientError> {
    let (is, raw) = ctx.client.images().await?;
    ctx.emit(&raw, render::images(&is));
    Ok(())
}

pub(crate) async fn run(ctx: &mut Context<'_>, command: ImageCommand) -> Result<(), ClientError> {
    match command {
        ImageCommand::Add {
            catalog_id,
            path,
            wait,
        } => {
            let (job, raw) = ctx.client.register_image(&catalog_id, &path).await?;
            let what = format!("Add {path} as {catalog_id}");
            ctx.finish_job(PendingJob::new(job, raw, &what, wait)).await
        }
        ImageCommand::Upload { catalog_id, file } => {
            let (img, raw) = ctx.client.upload_iso_file(&catalog_id, &file).await?;
            let sha = img
                .sha256
                .as_deref()
                .map_or_else(|| "unknown".to_owned(), render::short_sha);
            ctx.emit(
                &raw,
                format!(
                    "Uploaded {} as {} (id {}, sha256 {}...).\n",
                    file.display(),
                    img.catalog_id,
                    render::short_id(&img.id),
                    sha,
                ),
            );
            Ok(())
        }
        ImageCommand::Download { catalog_id, wait } => {
            let (job, raw) = ctx.client.download_image(&catalog_id).await?;
            let what = format!("Download of {catalog_id}");
            ctx.finish_job(PendingJob::long(job, raw, &what, wait))
                .await
        }
        ImageCommand::Build {
            catalog_id,
            wait,
            keep_vm_on_failure,
        } => {
            let (job, raw) = ctx
                .client
                .build_image(&catalog_id, keep_vm_on_failure)
                .await?;
            let what = format!("Build of the {catalog_id} golden image");
            ctx.finish_job(PendingJob::long(job, raw, &what, wait))
                .await
        }
        ImageCommand::Delete { image } => {
            let (is, _) = ctx.client.images().await?;
            let img = resolve_image(&is, &image)?;
            ctx.client
                .request(
                    reqwest::Method::DELETE,
                    &format!("/api/images/{}", img.id),
                    None,
                )
                .await?;
            ctx.emit(
                &serde_json::json!({ "deleted": img.id }),
                if img.managed {
                    format!("Deleted {} and its file {}.\n", img.name, img.path)
                } else {
                    format!(
                        "Removed {} from the library; its file {} was left where it is.\n",
                        img.name, img.path
                    )
                },
            );
            Ok(())
        }
        ImageCommand::Backup { image, wait } => {
            let (is, _) = ctx.client.images().await?;
            let img = resolve_image(&is, &image)?;
            let (job, raw) = ctx
                .client
                .post(&format!("/api/images/{}/backup", img.id), None)
                .await?;
            let what = format!("Backup of {}", img.name);
            ctx.finish_job(PendingJob::long(job, raw, &what, wait))
                .await
        }
        ImageCommand::Backups => {
            let (bs, raw): (Vec<lab_core::ImageBackup>, _) =
                ctx.client.get("/api/images/backups").await?;
            ctx.emit(&raw, render::image_backups(&bs));
            Ok(())
        }
        ImageCommand::Restore { path, wait } => {
            let (job, raw) = ctx
                .client
                .post(
                    "/api/images/restore",
                    Some(serde_json::json!({ "path": path })),
                )
                .await?;
            let what = format!("Restore of {path}");
            ctx.finish_job(PendingJob::long(job, raw, &what, wait))
                .await
        }
        ImageCommand::Log { job } => {
            let (js, _) = ctx.client.jobs(None).await?;
            let q = job.to_lowercase();
            let found: Vec<_> = js
                .iter()
                .filter(|j| j.id.to_string().starts_with(&q))
                .collect();
            let j = match found.as_slice() {
                [one] => *one,
                [] => {
                    return Err(ClientError::local(
                        format!("no recent job starts with \"{job}\""),
                        Some("Run `labctl jobs` to see job ids."),
                    ));
                }
                _ => {
                    return Err(ClientError::local(
                        format!("\"{job}\" matches more than one job"),
                        Some("Type more of the id."),
                    ));
                }
            };
            let text = ctx.client.build_log(j.id).await?;
            let _ = ctx.out.write_all(text.as_bytes());
            Ok(())
        }
    }
}
