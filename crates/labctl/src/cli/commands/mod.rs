//! Domain-grouped subcommand handlers and shared execution context for `labctl`.
//!
//! - [`host`]: host-wide API views (`me`, `capacity`, `nodes`, `groups`, `catalog`, `images`, `jobs`).
//! - [`machines`]: machine creation, lifecycle, snapshots, resizing, cloning, and expiry.
//! - [`network`]: live network condition management and preset listing.
//! - [`nodes`]: read-only compute node listing and inspection.
//! - [`packs`]: software packs, pack profiles, machine software lifecycle, and runbooks.
//! - [`guest`]: direct guest operations (`exec`, `screenshot`, `cp`, desktop input).

pub mod battery;
pub mod guest;
pub mod host;
pub mod login;
pub mod machines;
pub mod network;
pub mod nodes;
pub mod packs;
pub mod thermal;
pub mod wifi;

use std::io::Write;
use std::time::Duration;

use lab_core::JobState;

use crate::cli::args::Command;
use crate::client::{Client, ClientError};
use crate::render;

/// Default wait limit for `--wait` on standard machine and pack jobs.
pub const WAIT_TIMEOUT: Duration = Duration::from_mins(30);

/// Extended wait limit for long-running machine creation and base-image generalization.
pub const BUILD_WAIT_TIMEOUT: Duration = Duration::from_hours(3);

/// Shared API client, output format flag, and stdout/stderr sinks threaded through command handlers.
pub(crate) struct Context<'a> {
    pub client: &'a Client,
    pub json: bool,
    /// When true, treat stdin as non-interactive even if the host process has a TTY (used by tests).
    pub non_interactive: bool,
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
}

/// Parameters describing how to report or await a newly queued `labd` [`lab_core::Job`].
pub(crate) struct PendingJob<'a> {
    pub job: lab_core::Job,
    pub what: &'a str,
    pub wait: bool,
    pub timeout: Duration,
}

impl<'a> PendingJob<'a> {
    /// Construct a [`PendingJob`] using the standard [`WAIT_TIMEOUT`].
    pub(crate) fn new(job: lab_core::Job, what: &'a str, wait: bool) -> Self {
        Self {
            job,
            what,
            wait,
            timeout: WAIT_TIMEOUT,
        }
    }
}

/// Format a terminal failed/cancelled [`lab_core::Job`] into an actionable [`ClientError`].
pub(crate) fn job_failure_err(what: &str, job: &lab_core::Job) -> ClientError {
    let (message, hint) = match &job.error {
        Some(e) => (e.message.clone(), e.hint.clone()),
        None => (
            format!("the job ended as {}", render::label(&job.state)),
            None,
        ),
    };
    ClientError::Local {
        message: format!("{what} failed: {message}"),
        hint,
    }
}

impl Context<'_> {
    /// Write either pretty-printed JSON (when `--json` is set) or rendered human text.
    pub(crate) fn emit<T: serde::Serialize + ?Sized>(&mut self, val: &T, text: String) {
        let s = if self.json {
            serde_json::to_string_pretty(val).unwrap_or_default() + "\n"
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
            what,
            wait,
            timeout,
        } = pending;
        if !wait {
            let text = format!(
                "{what}: queued as job {}. Follow it with `labctl jobs`, or pass --wait.\n",
                render::short_id(&job.id)
            );
            self.emit(&job, text);
            return Ok(());
        }
        let job = self.client.wait_job(job.id, timeout).await?;
        if job.state == JobState::Succeeded {
            self.emit(&job, format!("{what}: done.\n"));
            Ok(())
        } else {
            if self.json {
                self.emit(&job, String::new());
            }
            Err(job_failure_err(what, &job))
        }
    }
}

/// Dispatch any API-backed [`Command`] to its domain handler and return its exit code.
pub(crate) async fn dispatch_api(
    ctx: &mut Context<'_>,
    command: Command,
) -> Result<i32, ClientError> {
    match command {
        Command::Login { .. } | Command::Mcp { .. } => {
            unreachable!("handled in run()")
        }
        Command::Me => host::me(ctx).await?,
        Command::Capacity => host::capacity(ctx).await?,
        Command::Nodes => host::nodes(ctx).await?,
        Command::Groups => host::groups(ctx).await?,
        Command::Node { command } => nodes::run(ctx, command).await?,
        Command::Catalog => host::catalog(ctx).await?,
        Command::Jobs { machine } => host::jobs(ctx, machine).await?,
        Command::Machines {
            all,
            node,
            group,
            tag,
        } => machines::list(ctx, all, node, group, tag).await?,
        Command::Machine { machine } => machines::show(ctx, &machine).await?,
        Command::Create(args) => machines::create(ctx, args).await?,
        Command::Start { machine } => machines::start(ctx, &machine).await?,
        Command::Stop { machine, force } => machines::stop(ctx, &machine, force).await?,
        Command::Hibernate { machine } => machines::hibernate(ctx, &machine).await?,
        Command::Reboot { machine } => machines::reboot(ctx, &machine).await?,
        Command::Resize(args) => machines::resize(ctx, args).await?,
        Command::Recordings { machine } => machines::recordings(ctx, &machine).await?,
        Command::Metrics { machine, limit } => machines::metrics(ctx, &machine, limit).await?,
        Command::Move(args) => machines::move_machine(ctx, args).await?,
        Command::Clone(args) => machines::clone(ctx, args).await?,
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
            mode,
            wait,
        } => machines::make_image(ctx, &machine, &name, &description, &mode, wait).await?,
        Command::Media { command } => machines::media(ctx, command).await?,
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
        Command::Rename { machine, name } => {
            machines::rename(ctx, &machine, &name).await?;
        }
        Command::Exec(args) => return guest::exec(ctx, args).await,
        Command::WaitGuest {
            machine,
            timeout,
            wait_for_reboot,
        } => return guest::wait_guest(ctx, &machine, timeout, wait_for_reboot).await,
        Command::Screenshot(args) => guest::screenshot(ctx, args).await?,
        Command::Cp {
            src,
            dst,
            max_bytes,
        } => guest::cp(ctx, &src, &dst, max_bytes).await?,
        Command::Unlock { machine } => guest::unlock(ctx, &machine).await?,
        Command::SendKeys(args) => guest::send_keys(ctx, args).await?,
        Command::Mouse(args) => guest::mouse(ctx, args).await?,
        Command::UiTree(args) => guest::ui_tree(ctx, args).await?,
        Command::Clipboard { machine, action } => guest::clipboard(ctx, &machine, action).await?,
        Command::Net(args) => network::net(ctx, args).await?,
        Command::NetConditions => network::net_conditions(ctx).await?,
        Command::Thermal { command } => thermal::run(ctx, command).await?,
        Command::Battery { command } => battery::run(ctx, command).await?,
        Command::Wifi { command } => wifi::run(ctx, command).await?,
        Command::Images => host::images(ctx).await?,
        Command::Pack { command } => packs::run_pack(ctx, command).await?,
        Command::PackProfile { command } => packs::run_pack_profile(ctx, command).await?,
        Command::Software { command } => packs::run_software(ctx, command).await?,
        Command::Runbook { command } => packs::run_runbook(ctx, command).await?,
    }
    Ok(0)
}
