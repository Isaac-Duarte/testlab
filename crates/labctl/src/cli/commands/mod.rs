//! Domain-grouped subcommand handlers and shared execution context for `labctl`.
//!
//! - [`host`]: local doctor/migration commands and host-wide API views (`me`, `capacity`, `nodes`, `catalog`, `jobs`).
//! - [`machines`]: machine creation, lifecycle, snapshots, archiving, expiry, and login reveal.
//! - [`network`]: live network condition management and preset listing.
//! - [`images`]: image library management and build logs.
//! - [`packs`]: software packs, pack profiles, machine software lifecycle, and runbooks.
//! - [`guest`]: direct guest operations (`exec`, `screenshot`, `cp`).

pub mod guest;
pub mod host;
pub mod images;
pub mod login;
pub mod machines;
pub mod network;
pub mod nodes;
pub mod packs;

use std::io::Write;
use std::time::Duration;

use lab_core::JobState;
use serde_json::Value;

use crate::cli::args::Command;
use crate::client::{Client, ClientError};
use crate::render;

/// Default wait limit for `--wait` on standard machine and pack jobs.
pub const WAIT_TIMEOUT: Duration = Duration::from_mins(30);

/// Extended wait limit for long-running image builds, downloads, archives, and restores.
pub const BUILD_WAIT_TIMEOUT: Duration = Duration::from_hours(3);

/// Shared API client, output format flag, and stdout/stderr sinks threaded through command handlers.
pub(crate) struct Context<'a> {
    pub client: &'a Client,
    pub json: bool,
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
}

/// Parameters describing how to report or await a newly queued `labd` [`lab_core::Job`].
pub(crate) struct PendingJob<'a> {
    pub job: lab_core::Job,
    pub raw: Value,
    pub what: &'a str,
    pub wait: bool,
    pub timeout: Duration,
}

impl<'a> PendingJob<'a> {
    /// Construct a [`PendingJob`] using the standard [`WAIT_TIMEOUT`].
    pub(crate) fn new(job: lab_core::Job, raw: Value, what: &'a str, wait: bool) -> Self {
        Self {
            job,
            raw,
            what,
            wait,
            timeout: WAIT_TIMEOUT,
        }
    }

    /// Construct a [`PendingJob`] using the extended [`BUILD_WAIT_TIMEOUT`].
    pub(crate) fn long(job: lab_core::Job, raw: Value, what: &'a str, wait: bool) -> Self {
        Self {
            job,
            raw,
            what,
            wait,
            timeout: BUILD_WAIT_TIMEOUT,
        }
    }
}

impl Context<'_> {
    /// Write either pretty-printed raw JSON (when `--json` is set) or rendered human text.
    pub(crate) fn emit(&mut self, raw: &Value, text: String) {
        let s = if self.json {
            serde_json::to_string_pretty(raw).unwrap_or_default() + "\n"
        } else {
            text
        };
        let _ = self.out.write_all(s.as_bytes());
    }

    /// Report a queued job immediately, or poll until completion when `pending.wait` is true.
    ///
    /// A failed or cancelled job returns [`ClientError::Local`] carrying the server's error
    /// message and hint.
    pub(crate) async fn finish_job(&mut self, pending: PendingJob<'_>) -> Result<(), ClientError> {
        let PendingJob {
            job,
            raw,
            what,
            wait,
            timeout,
        } = pending;
        if !wait {
            let text = format!(
                "{what}: queued as job {}. Follow it with `labctl jobs`, or pass --wait.\n",
                render::short_id(&job.id)
            );
            self.emit(&raw, text);
            return Ok(());
        }
        let job = self.client.wait_job(job.id, timeout).await?;
        let raw = serde_json::to_value(&job).unwrap_or(Value::Null);
        if job.state == JobState::Succeeded {
            self.emit(&raw, format!("{what}: done.\n"));
            Ok(())
        } else {
            if self.json {
                self.emit(&raw, String::new());
            }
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
    }
}

/// Dispatch any API-backed [`Command`] to its domain handler and return its exit code.
pub(crate) async fn dispatch_api(
    ctx: &mut Context<'_>,
    command: Command,
) -> Result<i32, ClientError> {
    match command {
        Command::Doctor { .. } | Command::MigrateStorage { .. } | Command::Mcp { .. } => {
            unreachable!("handled in run()")
        }
        Command::Me => host::me(ctx).await?,
        Command::Capacity => host::capacity(ctx).await?,
        Command::Nodes => host::nodes(ctx).await?,
        Command::Node { command } => nodes::run(ctx, command).await?,
        Command::Catalog => host::catalog(ctx).await?,
        Command::Jobs { machine } => host::jobs(ctx, machine).await?,
        Command::Machines { all, node } => machines::list(ctx, all, node).await?,
        Command::Machine { machine } => machines::show(ctx, &machine).await?,
        Command::Create {
            name,
            os,
            size,
            cpus,
            memory_gib,
            disk_gib,
            image,
            packs,
            no_clean_snapshot,
            expires,
            net,
            node,
            count,
            wait,
        } => {
            machines::create(
                ctx,
                machines::CreateArgs {
                    name,
                    os,
                    size,
                    cpus,
                    memory_gib,
                    disk_gib,
                    image,
                    packs,
                    no_clean_snapshot,
                    expires,
                    net,
                    node,
                    count,
                    wait,
                },
            )
            .await?;
        }
        Command::Start { machine } => machines::start(ctx, &machine).await?,
        Command::Stop { machine, force } => machines::stop(ctx, &machine, force).await?,
        Command::Hibernate { machine } => machines::hibernate(ctx, &machine).await?,
        Command::Reboot { machine } => machines::reboot(ctx, &machine).await?,
        Command::Resize {
            machine,
            size,
            cpus,
            memory_gib,
            disk_gib,
            restart,
            wait,
        } => {
            machines::resize(
                ctx,
                machines::ResizeArgs {
                    machine,
                    size,
                    cpus,
                    memory_gib,
                    disk_gib,
                    restart,
                    wait,
                },
            )
            .await?;
        }
        Command::Recordings { machine } => machines::recordings(ctx, &machine).await?,
        Command::Clone {
            source,
            name,
            snapshot,
            from_snapshot,
            warm_checkpoint,
            start,
            notes,
            expires,
            wait,
        } => {
            machines::clone(
                ctx,
                machines::CloneArgs {
                    source,
                    name,
                    snapshot,
                    from_snapshot,
                    warm_checkpoint,
                    start,
                    notes,
                    expires,
                    wait,
                },
            )
            .await?;
        }
        Command::Snapshot {
            machine,
            name,
            description,
            wait,
        } => machines::snapshot(ctx, &machine, &name, &description, wait).await?,
        Command::MakeImage {
            machine,
            name,
            description,
            wait,
        } => machines::make_image(ctx, &machine, &name, &description, wait).await?,
        Command::Archive { machine, wait } => machines::archive(ctx, &machine, wait).await?,
        Command::Restore {
            machine,
            start,
            wait,
        } => machines::restore(ctx, &machine, start, wait).await?,
        Command::Revert {
            machine,
            name,
            wait,
        } => machines::revert(ctx, &machine, &name, wait).await?,
        Command::Delete { machine, yes, wait } => {
            machines::delete(ctx, &machine, yes, wait).await?;
        }
        Command::Extend { machine, when } => machines::extend(ctx, &machine, &when).await?,
        Command::KeepRunning { machine, state } => {
            machines::keep_running(ctx, &machine, &state).await?;
        }
        Command::Login { target, .. } => machines::login(ctx, &target).await?,
        Command::Exec {
            machine,
            shell,
            interactive,
            timeout,
            command,
        } => return guest::exec(ctx, &machine, shell, interactive, timeout, command).await,
        Command::WaitGuest {
            machine,
            timeout,
            wait_for_reboot,
        } => return guest::wait_guest(ctx, &machine, timeout, wait_for_reboot).await,
        Command::Screenshot {
            machine,
            output,
            grid,
            region,
            max_long_edge,
            format,
        } => {
            guest::screenshot(ctx, &machine, output, grid, region, max_long_edge, format).await?;
        }
        Command::Cp {
            src,
            dst,
            max_bytes,
        } => guest::cp(ctx, &src, &dst, max_bytes).await?,
        Command::Unlock { machine } => guest::unlock(ctx, &machine).await?,
        Command::SendKeys {
            machine,
            text,
            delay_ms,
            unicode_mode,
            release_all,
            keys,
        } => {
            guest::send_keys(
                ctx,
                &machine,
                keys,
                text,
                delay_ms,
                unicode_mode,
                release_all,
            )
            .await?;
        }
        Command::Mouse {
            machine,
            action,
            x,
            y,
            to_x,
            to_y,
            scroll_delta,
            scroll_dx,
            modifiers,
            target_ref,
            epoch,
            screen_width,
            screen_height,
        } => {
            guest::mouse(
                ctx,
                guest::MouseArgs {
                    machine,
                    action,
                    x,
                    y,
                    to_x,
                    to_y,
                    scroll_delta,
                    scroll_dx,
                    modifiers,
                    target_ref,
                    epoch,
                    screen_width,
                    screen_height,
                },
            )
            .await?;
        }
        Command::UiTree {
            machine,
            format,
            window,
            max_depth,
            max_elements,
        } => guest::ui_tree(ctx, &machine, format, window, max_depth, max_elements).await?,
        Command::Clipboard { machine, action } => guest::clipboard(ctx, &machine, action).await?,
        Command::Net {
            machine,
            condition,
            group,
            delay,
            jitter,
            loss,
            rate,
        } => {
            network::net(
                ctx,
                network::NetArgs {
                    machine,
                    condition,
                    group,
                    delay,
                    jitter,
                    loss,
                    rate,
                },
            )
            .await?;
        }
        Command::NetConditions => network::net_conditions(ctx).await?,
        Command::Images => images::list(ctx).await?,
        Command::Image { command } => images::run(ctx, command).await?,
        Command::Pack { command } => packs::run_pack(ctx, command).await?,
        Command::PackProfile { command } => packs::run_pack_profile(ctx, command).await?,
        Command::Software { command } => packs::run_software(ctx, command).await?,
        Command::Runbook { command } => packs::run_runbook(ctx, command).await?,
    }
    Ok(0)
}
