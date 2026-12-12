//! Software packs, pack profiles, machine software lifecycle, and standalone runbook CLI commands (§9.8).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use lab_core::{
    InstallPackRequest, JobState, OsFamily, RunPackActionRequest, RunRunbookRequest,
    SoftwarePackSummary,
};
use serde_json::Value;

pub use lab_mcp::helpers::{resolve_pack, resolve_pack_profile, resolve_runbook};

use super::{Context, WAIT_TIMEOUT};
use crate::cli::args::{PackCommand, PackProfileCommand, RunbookCommand, SoftwareCommand};
use crate::client::{Client, ClientError};
use crate::render;

/// Parse a repeatable `key=value` CLI argument (`--opt` / `--param`), coercing JSON primitives
/// (`true`, `false`, numbers) when valid and falling back to a string.
pub fn parse_kv(raw: &str) -> Result<(String, Value), ClientError> {
    let Some((k, v)) = raw.split_once('=') else {
        return Err(ClientError::local(
            format!("expected KEY=VALUE, got \"{raw}\""),
            Some("Pass values like `--opt key=value` or `--param host=10.0.0.1`."),
        ));
    };
    let key = k.trim();
    if key.is_empty() {
        return Err(ClientError::local(
            format!("empty key in \"{raw}\""),
            Some("Pass values like `--opt key=value`."),
        ));
    }
    let val = match v {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        other => other
            .parse::<i64>()
            .map_or_else(|_| Value::String(other.to_owned()), Value::from),
    };
    Ok((key.to_owned(), val))
}

fn parse_kv_map(items: &[String]) -> Result<BTreeMap<String, Value>, ClientError> {
    let mut map = BTreeMap::new();
    for item in items {
        let (k, v) = parse_kv(item)?;
        map.insert(k, v);
    }
    Ok(map)
}

/// Resolve a `--pack <slug[:profile]>` CLI spec into `(pack_id, Option<profile_id>)`.
pub(crate) async fn resolve_create_pack_spec(
    client: &Client,
    packs: &[SoftwarePackSummary],
    raw: &str,
) -> Result<(uuid::Uuid, Option<uuid::Uuid>), ClientError> {
    let (pack_q, prof_q) = match raw.split_once(':') {
        Some((p, pr)) if !pr.is_empty() => (p, Some(pr)),
        Some((p, _)) => (p, None),
        None => (raw, None),
    };
    let pack = resolve_pack(packs, pack_q)?;
    let (profiles, _) = client.pack_profiles(Some(pack.id)).await?;
    let profile_id = match prof_q {
        Some(q) => Some(resolve_pack_profile(&profiles, Some(q))?.id),
        None if profiles.len() == 1 => Some(profiles[0].id),
        None => None,
    };
    Ok((pack.id, profile_id))
}

pub(crate) async fn run_pack(
    ctx: &mut Context<'_>,
    command: PackCommand,
) -> Result<(), ClientError> {
    match command {
        PackCommand::List => {
            let (packs, raw) = ctx.client.packs().await?;
            ctx.emit(&raw, render::packs(&packs));
            Ok(())
        }
        PackCommand::Inspect { pack } => {
            let (packs, _) = ctx.client.packs().await?;
            let found = resolve_pack(&packs, &pack)?;
            let (full, raw) = ctx.client.pack(found.id).await?;
            ctx.emit(&raw, render::pack_detail(&full));
            Ok(())
        }
        PackCommand::Import { file } => {
            let toml = std::fs::read_to_string(&file).map_err(|e| {
                ClientError::local(
                    format!("couldn't read {}: {e}", file.display()),
                    Some("Check the file path and permissions."),
                )
            })?;
            let (pack, raw) = ctx.client.import_pack_toml(&toml).await?;
            ctx.emit(
                &raw,
                format!(
                    "Imported pack {} ({}, id {}).\n",
                    pack.name,
                    pack.slug,
                    render::short_id(&pack.id)
                ),
            );
            Ok(())
        }
        PackCommand::Export { pack, output } => {
            let (packs, _) = ctx.client.packs().await?;
            let found = resolve_pack(&packs, &pack)?;
            let toml = ctx.client.export_pack_toml(found.id).await?;
            match output {
                Some(path) => {
                    std::fs::write(&path, toml.as_bytes()).map_err(|e| {
                        ClientError::local(
                            format!("couldn't write {}: {e}", path.display()),
                            Some("Check the output directory and permissions."),
                        )
                    })?;
                    let _ = writeln!(ctx.out, "Exported {} to {}.", found.slug, path.display());
                }
                None => {
                    let _ = ctx.out.write_all(toml.as_bytes());
                }
            }
            Ok(())
        }
        PackCommand::Sync => {
            let (resp, raw) = ctx.client.sync_packs().await?;
            ctx.emit(
                &raw,
                format!(
                    "Synced {} pack(s) and {} runbook(s) from packs_dir.\n",
                    resp.synced_packs.len(),
                    resp.synced_runbooks.len()
                ),
            );
            Ok(())
        }
        PackCommand::UploadArtifact {
            pack,
            os,
            file,
            profile,
        } => {
            let guest_os = match os.as_str() {
                "linux" => OsFamily::Linux,
                "windows" => OsFamily::Windows,
                "macos" => OsFamily::MacOs,
                other => {
                    return Err(ClientError::local(
                        format!("unsupported OS \"{other}\""),
                        Some("Use linux, windows, or macos."),
                    ));
                }
            };
            let (packs, _) = ctx.client.packs().await?;
            let found = resolve_pack(&packs, &pack)?;
            let profile_id = match profile.as_deref() {
                Some(q) => {
                    let (profiles, _) = ctx.client.pack_profiles(Some(found.id)).await?;
                    Some(resolve_pack_profile(&profiles, Some(q))?.id)
                }
                None => None,
            };
            let (info, raw) = ctx
                .client
                .upload_pack_artifact_file(found.id, profile_id, guest_os, &file)
                .await?;
            let sha = render::short_sha(&info.sha256);
            ctx.emit(
                &raw,
                format!(
                    "Uploaded {} for pack {} ({os}, {} bytes, sha256 {sha}...).\n",
                    info.file_name, found.slug, info.size_bytes
                ),
            );
            Ok(())
        }
    }
}

pub(crate) async fn run_pack_profile(
    ctx: &mut Context<'_>,
    command: PackProfileCommand,
) -> Result<(), ClientError> {
    match command {
        PackProfileCommand::List { pack } => {
            let pack_id = match pack {
                Some(q) => {
                    let (packs, _) = ctx.client.packs().await?;
                    Some(resolve_pack(&packs, &q)?.id)
                }
                None => None,
            };
            let (profiles, raw) = ctx.client.pack_profiles(pack_id).await?;
            ctx.emit(&raw, render::pack_profiles(&profiles));
            Ok(())
        }
        PackProfileCommand::Inspect { profile } => {
            let (profiles, _) = ctx.client.pack_profiles(None).await?;
            let found = resolve_pack_profile(&profiles, Some(&profile))?;
            let (full, raw) = ctx.client.pack_profile(found.id).await?;
            ctx.emit(&raw, render::pack_profile_detail(&full));
            Ok(())
        }
    }
}

pub(crate) async fn run_software(
    ctx: &mut Context<'_>,
    command: SoftwareCommand,
) -> Result<(), ClientError> {
    match command {
        SoftwareCommand::List { machine } => {
            let m = ctx.client.resolve(&machine).await?;
            let (packs, raw) = ctx.client.machine_packs(m.id).await?;
            ctx.emit(&raw, render::machine_packs(&m, &packs));
            Ok(())
        }
        SoftwareCommand::Install {
            machine,
            pack,
            profile,
            opt,
        } => {
            let m = ctx.client.resolve(&machine).await?;
            let (packs, _) = ctx.client.packs().await?;
            let found = resolve_pack(&packs, &pack)?;
            let (profiles, _) = ctx.client.pack_profiles(Some(found.id)).await?;
            let profile_id = match profile.as_deref() {
                Some(q) => Some(resolve_pack_profile(&profiles, Some(q))?.id),
                None if profiles.len() == 1 => Some(profiles[0].id),
                None => None,
            };
            let options = parse_kv_map(&opt)?;
            let req = InstallPackRequest {
                profile_id,
                options,
            };
            let (job, _) = ctx.client.install_pack(m.id, found.id, &req).await?;
            let done = ctx.client.wait_job(job.id, WAIT_TIMEOUT).await?;
            finish_pack_job(ctx, &m, found, &done, "Install").await
        }
        SoftwareCommand::Uninstall { machine, pack } => {
            let m = ctx.client.resolve(&machine).await?;
            let (packs, _) = ctx.client.packs().await?;
            let found = resolve_pack(&packs, &pack)?;
            let (job, _) = ctx.client.uninstall_pack(m.id, found.id).await?;
            let done = ctx.client.wait_job(job.id, WAIT_TIMEOUT).await?;
            finish_pack_job(ctx, &m, found, &done, "Uninstall").await
        }
        SoftwareCommand::Check {
            machine,
            pack,
            cached,
        } => {
            let m = ctx.client.resolve(&machine).await?;
            let (packs, _) = ctx.client.packs().await?;
            let found = resolve_pack(&packs, &pack)?;
            if !cached {
                let (job, _) = ctx.client.check_pack_health(m.id, found.id).await?;
                let done = ctx.client.wait_job(job.id, WAIT_TIMEOUT).await?;
                if done.state != JobState::Succeeded {
                    return fail_job(&format!("Check {} on {}", found.slug, m.name), &done);
                }
            }
            let (list, raw) = ctx.client.machine_packs(m.id).await?;
            if let Some(detail) = list.iter().find(|p| p.pack_id == found.id) {
                let item_raw = serde_json::to_value(detail).unwrap_or(raw);
                ctx.emit(&item_raw, render::machine_pack_detail(&m, detail));
            } else {
                ctx.emit(
                    &serde_json::json!({ "machine_id": m.id, "pack_id": found.id, "state": "not_installed" }),
                    format!("{} is not installed on {}.\n", found.name, m.name),
                );
            }
            Ok(())
        }
        SoftwareCommand::Logs {
            machine,
            pack,
            output,
        } => {
            let m = ctx.client.resolve(&machine).await?;
            let (packs, _) = ctx.client.packs().await?;
            let found = resolve_pack(&packs, &pack)?;
            let (job, _) = ctx.client.collect_pack_logs(m.id, found.id).await?;
            let done = ctx.client.wait_job(job.id, WAIT_TIMEOUT).await?;
            if done.state != JobState::Succeeded {
                return fail_job(&format!("Logs for {} on {}", found.slug, m.name), &done);
            }
            let bytes = ctx.client.pack_logs_zip(m.id, found.id, job.id).await?;
            let dest = choose_zip_dest(
                output,
                &format!("{}-logs-{}.zip", found.slug, sanitize_name(&m.name)),
            );
            std::fs::write(&dest, &bytes).map_err(|e| {
                ClientError::local(
                    format!("couldn't write {}: {e}", dest.display()),
                    Some("Check the destination path and permissions."),
                )
            })?;
            let raw = serde_json::json!({
                "path": dest.to_string_lossy(),
                "bytes": bytes.len(),
                "job_id": job.id,
            });
            ctx.emit(
                &raw,
                format!("Saved {} ({} bytes).\n", dest.display(), bytes.len()),
            );
            Ok(())
        }
        SoftwareCommand::Action {
            machine,
            pack,
            action,
            param,
        } => {
            let m = ctx.client.resolve(&machine).await?;
            let (packs, _) = ctx.client.packs().await?;
            let found = resolve_pack(&packs, &pack)?;
            let params = parse_kv_map(&param)?;
            let (job, _) = ctx
                .client
                .run_pack_action(m.id, found.id, &action, &RunPackActionRequest { params })
                .await?;
            let done = ctx.client.wait_job(job.id, WAIT_TIMEOUT).await?;
            let raw = serde_json::to_value(&done).unwrap_or(Value::Null);
            if done.state == JobState::Succeeded {
                ctx.emit(
                    &raw,
                    format!(
                        "Action '{action}' on {} ({}) finished.\n",
                        found.slug, m.name
                    ),
                );
                Ok(())
            } else {
                if ctx.json {
                    ctx.emit(&raw, String::new());
                }
                fail_job(&format!("Action '{action}' on {}", m.name), &done)
            }
        }
    }
}

pub(crate) async fn run_runbook(
    ctx: &mut Context<'_>,
    command: RunbookCommand,
) -> Result<(), ClientError> {
    match command {
        RunbookCommand::List => {
            let (runbooks, raw) = ctx.client.runbooks().await?;
            ctx.emit(&raw, render::runbooks(&runbooks));
            Ok(())
        }
        RunbookCommand::Run {
            machine,
            slug,
            param,
            output,
        } => {
            let m = ctx.client.resolve(&machine).await?;
            let (runbooks, _) = ctx.client.runbooks().await?;
            let rb = resolve_runbook(&runbooks, &slug)?;
            let params = parse_kv_map(&param)?;
            let (job, _) = ctx
                .client
                .run_runbook(m.id, &rb.slug, &RunRunbookRequest { params })
                .await?;
            let done = ctx.client.wait_job(job.id, WAIT_TIMEOUT).await?;
            let result = match ctx.client.runbook_result(m.id, job.id).await {
                Ok((r, _)) => Some(r),
                Err(e) if done.state == JobState::Succeeded => return Err(e),
                Err(_) => None,
            };

            let mut saved_bundle: Option<PathBuf> = None;
            if let Some(ref res) = result
                && res.bundle_url.is_some()
                && let Some(out_opt) = output
            {
                let bytes = ctx.client.runbook_bundle_zip(m.id, job.id).await?;
                let dest = choose_zip_dest(
                    Some(out_opt),
                    &format!("{}-bundle-{}.zip", rb.slug, sanitize_name(&m.name)),
                );
                std::fs::write(&dest, &bytes).map_err(|e| {
                    ClientError::local(
                        format!("couldn't write {}: {e}", dest.display()),
                        Some("Check the destination path and permissions."),
                    )
                })?;
                saved_bundle = Some(dest);
            }

            let payload = serde_json::json!({
                "job": done,
                "result": result,
                "bundle_path": saved_bundle.as_ref().map(|p| p.to_string_lossy().into_owned()),
            });
            if done.state == JobState::Succeeded {
                let mut text = format!("Runbook '{}' finished on {}.\n", rb.slug, m.name);
                if let Some(ref res) = result {
                    if !res.stdout.trim().is_empty() {
                        text.push_str(&res.stdout);
                        if !text.ends_with('\n') {
                            text.push('\n');
                        }
                    }
                    if let Some(ref p) = saved_bundle {
                        let _ = writeln!(text, "Saved bundle to {}.", p.display());
                    }
                }
                ctx.emit(&payload, text);
                Ok(())
            } else {
                if ctx.json {
                    ctx.emit(&payload, String::new());
                }
                fail_job(&format!("Runbook '{}' on {}", rb.slug, m.name), &done)
            }
        }
    }
}

async fn finish_pack_job(
    ctx: &mut Context<'_>,
    m: &lab_core::Machine,
    pack: &SoftwarePackSummary,
    done: &lab_core::Job,
    verb: &str,
) -> Result<(), ClientError> {
    let list = ctx.client.machine_packs(m.id).await.ok().map(|(v, _)| v);
    let detail = list
        .as_deref()
        .and_then(|v| v.iter().find(|p| p.pack_id == pack.id));
    let raw = serde_json::json!({
        "job": done,
        "pack": detail,
    });
    if done.state == JobState::Succeeded {
        let text = match detail {
            Some(d) => render::machine_pack_detail(m, d),
            None => format!("{verb} {} on {}: done.\n", pack.name, m.name),
        };
        ctx.emit(&raw, text);
        Ok(())
    } else {
        if ctx.json {
            ctx.emit(&raw, String::new());
        }
        fail_job(&format!("{verb} {} on {}", pack.slug, m.name), done)
    }
}

fn fail_job(what: &str, job: &lab_core::Job) -> Result<(), ClientError> {
    let (message, hint) = match &job.error {
        Some(e) => (e.message.clone(), e.hint.clone()),
        None => (
            format!("the job ended as {}", render::label(&job.state)),
            None,
        ),
    };
    Err(ClientError::Local {
        message: format!("{what} failed: {message}"),
        hint,
    })
}

fn sanitize_name(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn choose_zip_dest(output: Option<PathBuf>, default_name: &str) -> PathBuf {
    match output {
        Some(p) if p.is_dir() => p.join(default_name),
        Some(p) => p,
        None => Path::new(default_name).to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use axum::response::IntoResponse as _;
    use axum::{
        Router,
        routing::{get, post},
    };
    use clap::Parser as _;
    use uuid::Uuid;

    use crate::cli::{Cli, run};

    #[tokio::test]
    async fn runbook_run_propagates_runbook_result_error_as_nonzero_exit() {
        let mid = Uuid::new_v4();
        let jid = Uuid::new_v4();
        let rbid = Uuid::new_v4();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route(
                "/api/machines",
                get(move || async move {
                    serde_json::json!([{
                        "id": mid,
                        "name": "app-vm",
                        "owner_id": Uuid::nil(),
                        "owner_login": "alice@example.com",
                        "os": "linux",
                        "os_variant": "ubuntu-24.04-server",
                        "provider": "libvirt",
                        "node_id": "local",
                        "node_name": "local",
                        "backend_ref": "tl-app-vm",
                        "state": "running",
                        "resources": { "vcpus": 2, "memory_mib": 2048, "disk_gib": 20 },
                        "ip_address": "10.0.0.2",
                        "notes": "",
                        "shared": false,
                        "imported": false,
                        "created_at": "2026-01-01T00:00:00Z",
                        "state_changed_at": "2026-01-01T00:00:00Z",
                        "expires_at": null
                    }])
                    .to_string()
                }),
            )
            .route(
                "/api/runbooks",
                get(move || async move {
                    serde_json::json!([{
                        "id": rbid,
                        "slug": "collect-diag",
                        "name": "Collect Diagnostics",
                        "description": "",
                        "category": "diagnostics",
                        "source": "imported",
                        "manifest": {
                            "schema_version": 1,
                            "slug": "collect-diag",
                            "name": "Collect Diagnostics",
                            "description": "",
                            "params": [],
                            "os": { "linux": { "script": "echo hi" } }
                        },
                        "created_at": "2026-01-01T00:00:00Z",
                        "updated_at": "2026-01-01T00:00:00Z"
                    }])
                    .to_string()
                }),
            )
            .route(
                "/api/machines/{id}/runbooks/collect-diag/run",
                post(move || async move {
                    serde_json::json!({
                        "id": jid,
                        "kind": "run_runbook",
                        "state": "queued",
                        "machine_id": mid,
                        "user_id": Uuid::nil(),
                        "message": "Running",
                        "created_at": "2026-01-01T00:00:00Z",
                        "updated_at": "2026-01-01T00:00:00Z"
                    })
                    .to_string()
                }),
            )
            .route(
                "/api/jobs/{id}",
                get(move || async move {
                    serde_json::json!({
                        "id": jid,
                        "kind": "run_runbook",
                        "state": "succeeded",
                        "machine_id": mid,
                        "user_id": Uuid::nil(),
                        "message": "Done",
                        "created_at": "2026-01-01T00:00:00Z",
                        "updated_at": "2026-01-01T00:00:00Z"
                    })
                    .to_string()
                }),
            )
            .route(
                "/api/machines/{id}/runbooks/runs/{job}",
                get(|| async {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        r#"{"code":"internal","message":"result storage unavailable"}"#,
                    )
                        .into_response()
                }),
            );
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cli = Cli::try_parse_from([
            "labctl",
            "--url",
            &format!("http://{addr}"),
            "runbook",
            "run",
            "app-vm",
            "collect-diag",
        ])
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(cli, &mut out, &mut err).await;
        assert_ne!(
            code, 0,
            "runbook_result error must fail with non-zero exit code"
        );
        let stderr = String::from_utf8(err).unwrap();
        assert!(
            stderr.contains("result storage unavailable"),
            "stderr: {stderr}"
        );

        srv.abort();
    }
}
