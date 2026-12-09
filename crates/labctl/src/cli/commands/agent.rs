//! ControlUp agent commands (`labctl agent-profiles` and `labctl agent <subcommand>`).

use std::path::PathBuf;

use lab_core::JobState;

use super::{Context, PendingJob, WAIT_TIMEOUT};
use crate::cli::args::AgentCommand;
use crate::client::ClientError;
use crate::render;

/// Resolve an [`lab_core::AgentProfile`] by case-insensitive name, id, or unique id prefix.
///
/// When `query` is `None`, succeeds only if exactly one profile exists so callers do not need
/// to pass `--profile` on single-profile hosts.
pub fn resolve_profile<'a>(
    ps: &'a [lab_core::AgentProfile],
    query: Option<&str>,
) -> Result<&'a lab_core::AgentProfile, ClientError> {
    let Some(q) = query else {
        return match ps {
            [one] => Ok(one),
            [] => Err(ClientError::local(
                "there are no agent profiles yet",
                Some("An admin creates one on the Agent profiles page."),
            )),
            _ => Err(ClientError::local(
                "there's more than one agent profile",
                Some("Pick one with --profile NAME (see `labctl agent-profiles`)."),
            )),
        };
    };
    let ql = q.to_lowercase();
    if let Some(p) = ps.iter().find(|p| p.name.to_lowercase() == ql) {
        return Ok(p);
    }
    let found: Vec<_> = ps
        .iter()
        .filter(|p| p.id.to_string().starts_with(&ql))
        .collect();
    match found.as_slice() {
        [one] => Ok(one),
        [] => Err(ClientError::local(
            format!("no agent profile called \"{q}\""),
            Some("See `labctl agent-profiles`."),
        )),
        _ => Err(ClientError::local(
            format!("\"{q}\" matches more than one profile"),
            Some("Type more of the id, or use the name."),
        )),
    }
}

pub(crate) async fn profiles(ctx: &mut Context<'_>) -> Result<(), ClientError> {
    let (ps, raw) = ctx.client.agent_profiles().await?;
    ctx.emit(&raw, render::agent_profiles(&ps));
    Ok(())
}

pub(crate) async fn run(ctx: &mut Context<'_>, command: AgentCommand) -> Result<(), ClientError> {
    match command {
        AgentCommand::Install {
            machine,
            profile,
            start_on_first_boot,
        } => {
            let m = ctx.client.resolve(&machine).await?;
            let (ps, _) = ctx.client.agent_profiles().await?;
            let p = resolve_profile(&ps, profile.as_deref())?;
            let (job, raw) = ctx
                .client
                .agent_action(
                    m.id,
                    "install",
                    Some(serde_json::json!({
                        "profile_id": p.id,
                        "start_on_first_boot": start_on_first_boot,
                    })),
                )
                .await?;
            let what = format!("Agent install on {} (profile {})", m.name, p.name);
            ctx.finish_job(PendingJob::new(job, raw, &what, true))
                .await?;
            let (a, _) = ctx.client.machine_agent(m.id).await?;
            if !ctx.json {
                let _ = ctx.out.write_all(render::machine_agent(&m, &a).as_bytes());
            }
        }
        AgentCommand::Uninstall { machine } => {
            let m = ctx.client.resolve(&machine).await?;
            let (job, raw) = ctx.client.agent_action(m.id, "uninstall", None).await?;
            let what = format!("Agent uninstall on {}", m.name);
            ctx.finish_job(PendingJob::new(job, raw, &what, true))
                .await?;
        }
        AgentCommand::Status { machine, cached } => {
            let m = ctx.client.resolve(&machine).await?;
            if !cached {
                let (job, _) = ctx.client.agent_action(m.id, "check", None).await?;
                let job = ctx.client.wait_job(job.id, WAIT_TIMEOUT).await?;
                if job.state != JobState::Succeeded {
                    let (message, hint) = match &job.error {
                        Some(e) => (e.message.clone(), e.hint.clone()),
                        None => (
                            format!("the check ended as {}", render::label(&job.state)),
                            None,
                        ),
                    };
                    return Err(ClientError::Local {
                        message: format!("Checking the agent on {} failed: {message}", m.name),
                        hint,
                    });
                }
            }
            let (a, raw) = ctx.client.machine_agent(m.id).await?;
            ctx.emit(&raw, render::machine_agent(&m, &a));
        }
        AgentCommand::Logs { machine, output } => {
            let m = ctx.client.resolve(&machine).await?;
            let (job, raw) = ctx.client.agent_action(m.id, "logs", None).await?;
            let what = format!("Collecting the agent's logs on {}", m.name);
            ctx.finish_job(PendingJob::new(job, raw, &what, true))
                .await?;
            let (a, _) = ctx.client.machine_agent(m.id).await?;
            let Some(l) = a.logs else {
                return Err(ClientError::local(
                    "labd collected the logs but has no zip to download",
                    Some("Try again; check `labctl jobs` for the job's messages."),
                ));
            };
            let bytes = ctx.client.download(&l.download_url).await?;
            let file_name = format!("agent-logs-{}.zip", m.name);
            let path = match output {
                Some(dir) if dir.is_dir() => dir.join(file_name),
                Some(file) => file,
                None => PathBuf::from(file_name),
            };
            std::fs::write(&path, &bytes).map_err(|e| {
                ClientError::local(
                    format!("can't write {}: {e}", path.display()),
                    Some("Pick another place with --output."),
                )
            })?;
            ctx.emit(
                &serde_json::json!({ "saved": path, "size_bytes": bytes.len() }),
                format!("Saved {} ({} bytes).\n", path.display(), bytes.len()),
            );
        }
    }
    Ok(())
}
