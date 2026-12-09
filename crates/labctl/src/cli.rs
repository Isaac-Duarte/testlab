//! Command-line interface: argument parsing and command dispatch. Output goes to the given
//! writers so tests can run whole commands against a mock labd and check what they print.

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand};
use lab_core::JobState;
use serde_json::Value;

use crate::client::{Client, ClientError, DEFAULT_URL};
use crate::doctor::{self, probe};
use crate::render;

const AUTH_HELP: &str = "\
Authentication:
  labd has no passwords or tokens: it identifies every caller by Tailscale identity
  (it asks tailscaled who owns the connecting address). So:
  - From your own computer on the tailnet, point --url at the portal's tailnet address,
    e.g. --url https://testlab.<your-tailnet>.ts.net (or wherever Caddy/`tailscale serve`
    exposes labd).
  - On the host itself, requests to 127.0.0.1 carry no Tailscale identity and get
    \"Couldn't identify you\". Either use the host's tailnet address (as above), or
    run labd in dev mode (`dev_user = \"you@example.com\"` in labd.toml, or
    LABD_DEV_USER=you@example.com), which treats every request as that user. Never use
    dev mode in production.
  Set LABCTL_URL once instead of passing --url every time.

  `labctl doctor` needs none of this: it checks the host directly (labd is optional).

Exit codes: 0 = OK. doctor: 1 = warnings only, 2 = at least one failure.
            Other commands: 1 = the request failed (the error and a hint are printed).";

/// Testlab command-line tool: check the host (`doctor`) and drive labd's API.
#[derive(Debug, Parser)]
#[command(name = "labctl", version, after_long_help = AUTH_HELP)]
pub struct Cli {
    /// labd's base URL.
    #[arg(long, global = true, env = "LABCTL_URL", default_value = DEFAULT_URL)]
    pub url: String,
    /// Print raw JSON instead of tables (for scripts).
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Check that this host is ready for Testlab (KVM, libvirt, TPM, GPU, Tailscale, disk...),
    /// with a "Fix:" line for anything that isn't.
    ///
    /// Exit code 0 = all passed, 1 = warnings only, 2 = at least one failure. Run it with sudo
    /// to also verify Docker's firewall rules.
    Doctor {
        /// Where Testlab keeps VM disks and images (labd's data_dir). Default: data_dir from
        /// --config, else /srv/controlup/testlab-data.
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// labd's config, read (if readable) for data_dir, library_dir, archive_dir and their
        /// drives.
        #[arg(long, default_value = "/etc/labd/labd.toml")]
        config: PathBuf,
        /// tailscaled's LocalAPI socket (labd's tailscale_socket).
        #[arg(long, default_value = probe::DEFAULT_TAILSCALE_SOCKET)]
        tailscale_socket: PathBuf,
    },
    /// Who labd thinks you are, and your quota.
    Me,
    /// List the team's machines (everyone sees every machine).
    Machines {
        /// No effect any more: every machine is listed. Kept so scripts keep working.
        #[arg(long, hide = true)]
        all: bool,
    },
    /// Show one machine and its snapshots.
    Machine {
        /// Machine name, id, or id prefix (as shown by `labctl machines`).
        machine: String,
    },
    /// Create a machine, or several at once with --count (named NAME-1 to NAME-N; quota
    /// and host RAM are checked for all of them first). Example:
    /// `labctl create agent-test --os ubuntu-24.04-server --count 3 --net offline --wait`.
    Create {
        /// Machine name (with --count: the base of the names).
        name: String,
        /// Catalog id of the OS, e.g. ubuntu-24.04-server or win11-24h2 (see `labctl
        /// catalog`). Optional with --image.
        #[arg(long)]
        os: Option<String>,
        /// small, medium or large (see `labctl catalog`).
        #[arg(long, default_value = "small", value_parser = ["small", "medium", "large"])]
        size: String,
        /// Custom size: vCPUs (with --memory-gib and --disk-gib; overrides --size).
        #[arg(long, requires_all = ["memory_gib", "disk_gib"])]
        cpus: Option<u32>,
        /// Custom size: memory in GiB.
        #[arg(long, requires = "cpus")]
        memory_gib: Option<u64>,
        /// Custom size: disk in GiB.
        #[arg(long, requires = "cpus")]
        disk_gib: Option<u64>,
        /// A base image made from a machine (name or id, see `labctl images`).
        #[arg(long)]
        image: Option<String>,
        /// Install the ControlUp agent with this profile (name or id) after setup.
        #[arg(long)]
        agent: Option<String>,
        /// Don't take the "clean" snapshot after setup.
        #[arg(long)]
        no_clean_snapshot: bool,
        /// Delete it automatically after this many days, e.g. 7d.
        #[arg(long)]
        expires: Option<String>,
        /// Network condition once it's set up: normal, offline, isolated, or a slow preset
        /// (slow_wan, lossy, satellite, mobile_3g; see `labctl net-conditions`).
        #[arg(long, default_value = "normal")]
        net: String,
        /// How many to create (2-10).
        #[arg(long)]
        count: Option<u32>,
        /// Wait until they're ready.
        #[arg(long)]
        wait: bool,
    },
    /// Show or change a machine's network condition, live (no restart). Examples:
    /// `labctl net web-1 offline`, `labctl net web-1 slow_wan`,
    /// `labctl net web-1 slow --delay 200 --loss 2 --rate 1000`,
    /// `labctl net web-1 isolated --group lab1`, `labctl net web-1 normal`.
    Net {
        /// Machine name, id, or id prefix.
        machine: String,
        /// normal, offline, isolated, slow (with --delay/--jitter/--loss/--rate), or a slow
        /// preset (see `labctl net-conditions`). Leave out to show the current one.
        condition: Option<String>,
        /// isolated: machines with the same group reach each other (default: your other
        /// isolated machines without a group).
        #[arg(long)]
        group: Option<String>,
        /// slow: added round-trip latency in ms.
        #[arg(long)]
        delay: Option<u32>,
        /// slow: latency variation in ms.
        #[arg(long)]
        jitter: Option<u32>,
        /// slow: packet loss in percent.
        #[arg(long)]
        loss: Option<f32>,
        /// slow: bandwidth cap each way in kbit/s.
        #[arg(long)]
        rate: Option<u32>,
    },
    /// The slow-network presets, the bounds of custom values, and what this host supports.
    NetConditions,
    /// Start a machine.
    Start {
        /// Machine name, id, or id prefix.
        machine: String,
    },
    /// Shut a machine down (asks the guest OS; --force powers it off).
    Stop {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Power off immediately instead of a graceful shutdown.
        #[arg(long)]
        force: bool,
    },
    /// Reboot a running machine.
    Reboot {
        /// Machine name, id, or id prefix.
        machine: String,
    },
    /// Archive a machine: stop it, copy it (compressed, self-contained) into the archive
    /// folder, and remove it from the host. It stays listed as archived until restored.
    Archive {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Wait for the archive to finish.
        #[arg(long)]
        wait: bool,
    },
    /// Bring an archived machine back onto the host (the archive copy is then removed).
    Restore {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Start it once it's back.
        #[arg(long)]
        start: bool,
        /// Wait for the restore to finish.
        #[arg(long)]
        wait: bool,
    },
    /// Make a base image from a Windows machine (its owner or an admin; about 15 minutes).
    /// The machine is generalized with sysprep under a safety snapshot and put back as it
    /// was; the new image shows up in `labctl images` and the New machine wizard.
    MakeImage {
        /// Machine name, id, or id prefix.
        machine: String,
        /// The image's name, e.g. "Win11 + Office".
        name: String,
        /// Optional description.
        #[arg(long, short, default_value = "")]
        description: String,
        /// Wait for the image to be ready.
        #[arg(long)]
        wait: bool,
    },
    /// Delete a machine with its disks and snapshots (owner or admin). Asks you to type the
    /// machine's name unless --yes is given; without a terminal, --yes is required.
    Delete {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Don't ask for confirmation.
        #[arg(long, short)]
        yes: bool,
        /// Wait for the delete to finish.
        #[arg(long)]
        wait: bool,
    },
    /// Set when a machine deletes itself: `7d` (7 days from now, 1d-365d), or `never`.
    /// Owner or admin. Example: `labctl extend win11-test 7d`.
    Extend {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Days from now, like `7d` or `7`, or `never` to clear the date.
        when: String,
    },
    /// Keep a machine running even when idle (for long-running tests), or allow idle stop
    /// again. Owner or admin. Example: `labctl keep-running win11-test on`.
    KeepRunning {
        /// Machine name, id, or id prefix.
        machine: String,
        /// `on` or `off`.
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Take a snapshot of a machine.
    Snapshot {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Snapshot name: letters, digits, `.`, `_`, `-` (e.g. before-agent-install).
        name: String,
        /// Optional description.
        #[arg(long, short, default_value = "")]
        description: String,
        /// Wait for the snapshot to finish.
        #[arg(long)]
        wait: bool,
    },
    /// Revert a machine to a snapshot.
    Revert {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Snapshot name.
        name: String,
        /// Wait for the revert to finish.
        #[arg(long)]
        wait: bool,
    },
    /// Recent jobs (newest first).
    Jobs {
        /// Only jobs for this machine (name, id, or id prefix).
        #[arg(long)]
        machine: Option<String>,
    },
    /// Host capacity: memory, disk, CPU, GPU.
    Capacity,
    /// What can be created right now (and why not), with the size presets.
    Catalog,
    /// The image library: installer discs and golden images.
    Images,
    /// Manage the image library (admins): add, download, build, delete.
    Image {
        #[command(subcommand)]
        command: ImageCommand,
    },
    /// Show the local account inside a machine (anyone who can use it: owner, admins, everyone if shared; the reveal is audited).
    Login {
        /// Machine name, id, or id prefix.
        machine: String,
    },
    /// The ControlUp agent on a machine: install, uninstall, status, logs.
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },
    /// List agent profiles (members see names and methods; the tenant is admins only).
    AgentProfiles,
    /// Move data_dir, library_dir or archive_dir to another folder or disk (runs
    /// `labd migrate-storage`; stop labd first and run with sudo). Example:
    /// `sudo labctl migrate-storage --library-dir /mnt/labstore/library --mount /mnt/labstore --dry-run`.
    /// See /docs/admin/storage/ on your Testlab.
    #[command(disable_help_flag = true)]
    MigrateStorage {
        /// Passed to `labd migrate-storage` (--data-dir, --library-dir, --archive-dir,
        /// --mount, --dry-run, --config; --help for details).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

/// `labd` next to this labctl, else from PATH.
fn labd_binary() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("labd")))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("labd"))
}

/// Why `migrate-storage` can't run as this user, if it can't: it copies files owned by labd
/// and qemu, writes labd.toml and redefines VMs, so it must run as root (`--help` needn't).
pub fn migrate_root_problem(euid_is_root: bool, args: &[String]) -> Option<String> {
    let help = args.iter().any(|a| a == "--help" || a == "-h");
    if euid_is_root || help {
        return None;
    }
    Some(
        "Error: labctl migrate-storage must run as root (it copies files owned by labd and qemu, and changes labd.toml)\n\
         Hint: stop labd (`sudo systemctl stop labd`), then run it with sudo: `sudo labctl migrate-storage ...`. Add --dry-run to see the plan first.\n"
            .to_owned(),
    )
}

/// Run `labd migrate-storage ARGS` in place of this process.
fn exec_migrate(args: &[String], err: &mut dyn Write) -> i32 {
    use std::os::unix::process::CommandExt;
    if let Some(msg) = migrate_root_problem(rustix::process::geteuid().is_root(), args) {
        let _ = err.write_all(msg.as_bytes());
        return 1;
    }
    let bin = labd_binary();
    let has_config = args
        .iter()
        .any(|a| a == "--config" || a == "-c" || a.starts_with("--config="));
    let mut cmd = std::process::Command::new(&bin);
    cmd.arg("migrate-storage").args(args);
    if !has_config {
        cmd.args(["--config", "/etc/labd/labd.toml"]);
    }
    let e = cmd.exec();
    let _ = writeln!(
        err,
        "Error: can't run {}: {e}\nHint: install labd (deploy/install.sh) or put it on PATH.",
        bin.display()
    );
    1
}

#[derive(Debug, Subcommand)]
pub enum AgentCommand {
    /// Install the agent (Windows). Takes a "before-agent" snapshot first, so you can go
    /// back and install again. Waits for it to finish.
    Install {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Agent profile name, id or id prefix (default: the only profile, if there's one).
        #[arg(long)]
        profile: Option<String>,
        /// ONLYSTARTONBOOT=1: the agent registers on the machine's next boot rather than
        /// now. For a machine you'll use as a base image.
        #[arg(long)]
        start_on_first_boot: bool,
    },
    /// Uninstall the agent (msiexec /x). Waits for it to finish.
    Uninstall {
        /// Machine name, id, or id prefix.
        machine: String,
    },
    /// Check the agent in the machine (installed? version? service running?) and show it.
    Status {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Show what Testlab last recorded, without asking the machine.
        #[arg(long)]
        cached: bool,
    },
    /// Collect the installer's and the agent's logs into a zip (secrets scrubbed) and
    /// download it.
    Logs {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Where to save the zip: a file, or a folder to save agent-logs-<machine>.zip in (default: here).
        #[arg(long, short)]
        output: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ImageCommand {
    /// Register a file that's already on the host, e.g. a Windows ISO you downloaded
    /// (never moved, modified or deleted by Testlab).
    Add {
        /// Catalog id (see `labctl catalog`), e.g. win11-24h2 or virtio-win.
        catalog_id: String,
        /// Absolute path on the host.
        path: String,
        /// Wait for the checksum to finish.
        #[arg(long)]
        wait: bool,
    },
    /// Download a catalog entry's file (checked against its published SHA-256).
    Download {
        /// Catalog id, e.g. ubuntu-24.04-server or virtio-win.
        catalog_id: String,
        /// Wait for the download to finish.
        #[arg(long)]
        wait: bool,
    },
    /// Build the golden image machines are cloned from (Windows: about 15 minutes,
    /// fully unattended; cloud images: the download).
    Build {
        /// Catalog id, e.g. win11-24h2.
        catalog_id: String,
        /// Wait for the build to finish (up to 3 hours).
        #[arg(long)]
        wait: bool,
        /// If the build fails, keep the stopped build VM to look at.
        #[arg(long)]
        keep_vm_on_failure: bool,
    },
    /// Delete an image (refused while machines or golden images depend on it).
    Delete {
        /// Image id or id prefix (as shown by `labctl images`).
        image: String,
    },
    /// Copy a golden image into the archive folder (admins).
    Backup {
        /// Image id or id prefix (as shown by `labctl images`).
        image: String,
        /// Wait for the backup to finish.
        #[arg(long)]
        wait: bool,
    },
    /// List golden-image backups in the archive folder (admins).
    Backups,
    /// Put a golden-image backup back into the library, under its old id (admins).
    Restore {
        /// The backup's folder (as shown by `labctl image backups`).
        path: String,
        /// Wait for the restore to finish.
        #[arg(long)]
        wait: bool,
    },
    /// Print a build job's log.
    Log {
        /// Job id or id prefix (as shown by `labctl jobs`).
        job: String,
    },
}

/// The condition `labctl net` / `create --net` asks for: a mode, or a preset id (slow).
pub fn parse_condition(
    word: &str,
    group: Option<String>,
    shaping: Option<lab_core::NetShaping>,
) -> Result<lab_core::NetworkCondition, ClientError> {
    use lab_core::{NetworkCondition, NetworkMode};
    let w = word.trim().to_ascii_lowercase().replace('-', "_");
    let mut c = match w.as_str() {
        "normal" => NetworkCondition::of(NetworkMode::Normal),
        "offline" => NetworkCondition::of(NetworkMode::Offline),
        "isolated" => NetworkCondition::of(NetworkMode::Isolated),
        "slow" | "custom" => NetworkCondition::of(NetworkMode::Slow),
        id => NetworkCondition {
            preset: Some(id.to_owned()),
            ..NetworkCondition::of(NetworkMode::Slow)
        },
    };
    if group.is_some() && c.mode != NetworkMode::Isolated {
        return Err(ClientError::local(
            "--group only goes with isolated",
            Some("Use `labctl net MACHINE isolated --group NAME`."),
        ));
    }
    if shaping.is_some() && c.mode != NetworkMode::Slow {
        return Err(ClientError::local(
            "--delay, --jitter, --loss and --rate only go with slow",
            Some("Use `labctl net MACHINE slow --delay 200 --loss 2`."),
        ));
    }
    c.group = group;
    if c.mode == NetworkMode::Slow && c.preset.is_none() {
        c.shaping = Some(shaping.ok_or_else(|| {
            ClientError::local(
                "slow needs a preset or custom values",
                Some("Name a preset (`labctl net-conditions`), or add --delay, --loss or --rate."),
            )
        })?);
    } else if shaping.is_some() {
        return Err(ClientError::local(
            "a preset has its own values",
            Some("Use `slow --delay ...` for custom values."),
        ));
    }
    Ok(c)
}

/// `labctl extend`'s argument: `7d` / `7` → Some(7), `never` → None.
pub fn parse_days(s: &str) -> Result<Option<u32>, ClientError> {
    let s = s.trim().to_ascii_lowercase();
    if matches!(s.as_str(), "never" | "none" | "off") {
        return Ok(None);
    }
    s.strip_suffix('d')
        .unwrap_or(&s)
        .parse::<u32>()
        .ok()
        .filter(|d| (1..=365).contains(d))
        .map(Some)
        .ok_or_else(|| {
            ClientError::local(
                format!("\"{s}\" isn't between 1d and 365d"),
                Some("Use 1d to 365d (e.g. 7d), or never to clear the date."),
            )
        })
}

/// `labctl delete` without --yes: the person types the machine's name (like the portal's
/// delete dialog). Without a terminal there's no one to ask.
fn confirm_name(name: &str) -> Result<(), ClientError> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        return Err(ClientError::local(
            format!("Deleting {name} needs confirmation"),
            Some("Pass --yes to delete without a prompt (scripts), or run it in a terminal."),
        ));
    }
    eprint!("This deletes {name} with its disks and snapshots. Type its name to confirm: ");
    let mut line = String::new();
    stdin
        .read_line(&mut line)
        .map_err(|e| ClientError::local(format!("couldn't read the confirmation: {e}"), None))?;
    check_confirmation(name, &line)
}

/// The typed confirmation must be the machine's name.
pub fn check_confirmation(name: &str, typed: &str) -> Result<(), ClientError> {
    if typed.trim() == name {
        Ok(())
    } else {
        Err(ClientError::local(
            format!("Not deleted: \"{}\" isn't {name}", typed.trim()),
            Some("Type the machine's name exactly, or pass --yes."),
        ))
    }
}

/// How long `--wait` waits for a job.
pub const WAIT_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Run a parsed command. Returns the process exit code.
pub async fn run(cli: Cli, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if let Command::Doctor {
        data_dir,
        config,
        tailscale_socket,
    } = &cli.command
    {
        let text = std::fs::read_to_string(config).unwrap_or_default();
        let get = |k: &str| probe::toml_get(&text, k).map(PathBuf::from);
        let opts = probe::Options {
            data_dir: data_dir
                .clone()
                .or_else(|| get("data_dir"))
                .unwrap_or_else(|| probe::DEFAULT_DATA_DIR.into()),
            library_dir: get("library_dir"),
            library_mount: get("library_mount"),
            archive_dir: get("archive_dir"),
            archive_mount: get("archive_mount"),
            labd_url: cli.url.clone(),
            tailscale_socket: tailscale_socket.clone(),
        };
        return run_doctor(&opts, cli.json, out).await;
    }
    if let Command::MigrateStorage { args } = &cli.command {
        return exec_migrate(args, err);
    }
    let client = match Client::new(&cli.url) {
        Ok(c) => c,
        Err(e) => {
            let _ = err.write_all(e.render().as_bytes());
            return 1;
        }
    };
    match run_api(&client, cli.command, cli.json, out).await {
        Ok(()) => 0,
        Err(e) => {
            let _ = err.write_all(e.render().as_bytes());
            1
        }
    }
}

async fn run_doctor(opts: &probe::Options, json: bool, out: &mut dyn Write) -> i32 {
    let results = doctor::run(opts).await;
    let text = if json {
        serde_json::to_string_pretty(&results).unwrap_or_default() + "\n"
    } else {
        let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
        format!(
            "Testlab doctor: checking that this host is ready for test machines\n\n{}",
            doctor::render_text(&results, color)
        )
    };
    let _ = out.write_all(text.as_bytes());
    doctor::exit_code(&results)
}

fn emit(out: &mut dyn Write, json: bool, raw: &Value, text: String) {
    let s = if json {
        serde_json::to_string_pretty(raw).unwrap_or_default() + "\n"
    } else {
        text
    };
    let _ = out.write_all(s.as_bytes());
}

/// Print a job, optionally waiting for it. A failed job is an error.
async fn finish_job(
    client: &Client,
    job: lab_core::Job,
    raw: Value,
    wait: bool,
    json: bool,
    what: &str,
    out: &mut dyn Write,
) -> Result<(), ClientError> {
    finish_job_within(client, job, raw, wait, json, what, out, WAIT_TIMEOUT).await
}

/// How long `labctl image build --wait` waits.
pub const BUILD_WAIT_TIMEOUT: Duration = Duration::from_secs(3 * 60 * 60);

#[allow(clippy::too_many_arguments)]
async fn finish_job_within(
    client: &Client,
    job: lab_core::Job,
    raw: Value,
    wait: bool,
    json: bool,
    what: &str,
    out: &mut dyn Write,
    timeout: Duration,
) -> Result<(), ClientError> {
    if !wait {
        let text = format!(
            "{what}: queued as job {}. Follow it with `labctl jobs`, or pass --wait.\n",
            render::short_id(&job.id)
        );
        emit(out, json, &raw, text);
        return Ok(());
    }
    let job = client.wait_job(job.id, timeout).await?;
    let raw = serde_json::to_value(&job).unwrap_or(Value::Null);
    match job.state {
        JobState::Succeeded => {
            emit(out, json, &raw, format!("{what}: done.\n"));
            Ok(())
        }
        _ => {
            if json {
                emit(out, true, &raw, String::new());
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

async fn run_api(
    client: &Client,
    command: Command,
    json: bool,
    out: &mut dyn Write,
) -> Result<(), ClientError> {
    match command {
        Command::Doctor { .. } | Command::MigrateStorage { .. } => unreachable!("handled in run()"),
        Command::Me => {
            let (u, raw) = client.me().await?;
            emit(out, json, &raw, render::user(&u));
        }
        Command::Machines { all } => {
            let (ms, raw) = client.machines(all).await?;
            emit(out, json, &raw, render::machines(&ms));
        }
        Command::Machine { machine } => {
            let m = client.resolve(&machine).await?;
            let (m, raw) = client.machine(m.id).await?;
            let (snaps, raw_snaps) = client.snapshots(m.id).await?;
            let mut raw = raw;
            if let Value::Object(o) = &mut raw {
                o.insert("snapshots".into(), raw_snaps);
            }
            emit(out, json, &raw, render::machine(&m, &snaps));
        }
        Command::Create {
            name,
            os,
            size,
            cpus,
            memory_gib,
            disk_gib,
            image,
            agent,
            no_clean_snapshot,
            expires,
            net,
            count,
            wait,
        } => {
            let (catalog, _) = client.catalog().await?;
            let base_image = match &image {
                Some(q) => {
                    let (is, _) = client.images().await?;
                    Some(crate::client::resolve_image(&is, q)?.clone())
                }
                None => None,
            };
            let variant = match (&os, &base_image) {
                (Some(v), _) => v.clone(),
                (None, Some(i)) => i.catalog_id.clone(),
                (None, None) => {
                    return Err(ClientError::local(
                        "say which OS with --os",
                        Some("See `labctl catalog` for the ids, e.g. --os ubuntu-24.04-server."),
                    ));
                }
            };
            let entry = catalog.os.iter().find(|o| o.id == variant).ok_or_else(|| {
                ClientError::local(
                    format!("there's no OS \"{variant}\" in the catalog"),
                    Some("See `labctl catalog` for the ids."),
                )
            })?;
            let profile_id = match &agent {
                Some(q) => {
                    let (ps, _) = client.agent_profiles().await?;
                    Some(resolve_profile(&ps, Some(q))?.id)
                }
                None => None,
            };
            let expires_in_days = match &expires {
                Some(e) => parse_days(e)?,
                None => None,
            };
            let condition = parse_condition(&net, None, None)?;
            let mut body = serde_json::json!({
                "name": name,
                "os": entry.os,
                "os_variant": variant,
                "size": if cpus.is_some() { "custom" } else { size.as_str() },
                "take_clean_snapshot": !no_clean_snapshot,
            });
            if let (Some(c), Some(m), Some(d)) = (cpus, memory_gib, disk_gib) {
                body["resources"] =
                    serde_json::json!({ "vcpus": c, "memory_mib": m * 1024, "disk_gib": d });
            }
            if let Some(i) = &base_image {
                body["base_image_id"] = serde_json::json!(i.id);
            }
            if let Some(p) = profile_id {
                body["agent_profile_id"] = serde_json::json!(p);
            }
            if let Some(d) = expires_in_days {
                body["expires_in_days"] = serde_json::json!(d);
            }
            if !condition.is_normal() {
                body["network_condition"] = serde_json::to_value(&condition).unwrap_or_default();
            }
            let created: Vec<lab_core::CreateMachineResponse> = match count {
                None | Some(1) => {
                    let (c, _): (lab_core::CreateMachineResponse, Value) =
                        client.post("/api/machines", Some(body)).await?;
                    vec![c]
                }
                Some(n) => {
                    let (r, _): (lab_core::CreateMachinesResponse, Value) = client
                        .post(
                            "/api/machines/batch",
                            Some(serde_json::json!({ "machine": body, "count": n })),
                        )
                        .await?;
                    r.machines
                }
            };
            let names: Vec<&str> = created.iter().map(|c| c.machine.name.as_str()).collect();
            let raw = serde_json::to_value(&created).unwrap_or(Value::Null);
            if !wait {
                emit(
                    out,
                    json,
                    &raw,
                    format!(
                        "Creating {}: queued. Follow it with `labctl jobs`, or pass --wait.\n",
                        names.join(", ")
                    ),
                );
                return Ok(());
            }
            let mut failed = Vec::new();
            for c in &created {
                let job = client.wait_job(c.job.id, BUILD_WAIT_TIMEOUT).await?;
                if job.state == JobState::Succeeded {
                    if !json {
                        let _ = writeln!(out, "{}: ready.", c.machine.name);
                    }
                } else {
                    let why = job
                        .error
                        .as_ref()
                        .map(|e| e.message.clone())
                        .unwrap_or_else(|| render::label(&job.state));
                    if !json {
                        let _ = writeln!(out, "{}: failed: {why}", c.machine.name);
                    }
                    failed.push(c.machine.name.clone());
                }
            }
            if json {
                emit(out, true, &raw, String::new());
            }
            if !failed.is_empty() {
                return Err(ClientError::local(
                    format!(
                        "{} of {} didn't get created: {}",
                        failed.len(),
                        created.len(),
                        failed.join(", ")
                    ),
                    Some("See `labctl jobs` for what happened."),
                ));
            }
        }
        Command::Net {
            machine,
            condition,
            group,
            delay,
            jitter,
            loss,
            rate,
        } => {
            let m = client.resolve(&machine).await?;
            let Some(word) = condition else {
                let (m, raw) = client.machine(m.id).await?;
                emit(out, json, &raw, render::network(&m));
                return Ok(());
            };
            let custom = (delay.is_some() || jitter.is_some() || loss.is_some() || rate.is_some())
                .then(|| lab_core::NetShaping {
                    delay_ms: delay.unwrap_or(0),
                    jitter_ms: jitter.unwrap_or(0),
                    loss_pct: loss.unwrap_or(0.0),
                    rate_kbit: rate,
                });
            let c = parse_condition(&word, group, custom)?;
            let (m, raw): (lab_core::Machine, Value) = client
                .put(
                    &format!("/api/machines/{}/network", m.id),
                    serde_json::to_value(&c).unwrap_or_default(),
                )
                .await?;
            emit(out, json, &raw, render::network(&m));
        }
        Command::NetConditions => {
            let (o, raw): (lab_core::NetworkOptions, Value) =
                client.get("/api/network-conditions").await?;
            emit(out, json, &raw, render::network_options(&o));
        }
        Command::Start { machine } => {
            let m = client.resolve(&machine).await?;
            let (job, raw) = client.start(m.id).await?;
            let what = format!("Start {}", m.name);
            finish_job(client, job, raw, true, json, &what, out).await?;
        }
        Command::Stop { machine, force } => {
            let m = client.resolve(&machine).await?;
            let (job, raw) = client.stop(m.id, force).await?;
            let what = if force {
                format!("Force stop {}", m.name)
            } else {
                format!("Stop {}", m.name)
            };
            finish_job(client, job, raw, true, json, &what, out).await?;
        }
        Command::Reboot { machine } => {
            let m = client.resolve(&machine).await?;
            let (job, raw) = client.reboot(m.id).await?;
            let what = format!("Reboot {}", m.name);
            finish_job(client, job, raw, true, json, &what, out).await?;
        }
        Command::Snapshot {
            machine,
            name,
            description,
            wait,
        } => {
            let m = client.resolve(&machine).await?;
            let (job, raw) = client.snapshot(m.id, &name, &description).await?;
            let what = format!("Snapshot '{name}' of {}", m.name);
            finish_job(client, job, raw, wait, json, &what, out).await?;
        }
        Command::MakeImage {
            machine,
            name,
            description,
            wait,
        } => {
            let m = client.resolve(&machine).await?;
            let (resp, raw): (lab_core::MakeImageResponse, Value) = client
                .post(
                    &format!("/api/machines/{}/make-image", m.id),
                    Some(serde_json::json!({ "name": name, "description": description })),
                )
                .await?;
            let job_raw = raw.get("job").cloned().unwrap_or(Value::Null);
            let what = format!("Base image \"{name}\" from {}", m.name);
            finish_job_within(
                client,
                resp.job,
                job_raw,
                wait,
                json,
                &what,
                out,
                BUILD_WAIT_TIMEOUT,
            )
            .await?;
        }
        Command::Archive { machine, wait } => {
            let m = client.resolve(&machine).await?;
            let (job, raw) = client
                .post(&format!("/api/machines/{}/archive", m.id), None)
                .await?;
            let what = format!("Archive of {}", m.name);
            finish_job_within(client, job, raw, wait, json, &what, out, BUILD_WAIT_TIMEOUT).await?;
        }
        Command::Restore {
            machine,
            start,
            wait,
        } => {
            let m = client.resolve(&machine).await?;
            let (job, raw) = client
                .post(
                    &format!("/api/machines/{}/restore", m.id),
                    Some(serde_json::json!({ "start": start })),
                )
                .await?;
            let what = format!("Restore of {}", m.name);
            finish_job_within(client, job, raw, wait, json, &what, out, BUILD_WAIT_TIMEOUT).await?;
        }
        Command::Revert {
            machine,
            name,
            wait,
        } => {
            let m = client.resolve(&machine).await?;
            let (job, raw) = client.revert(m.id, &name).await?;
            let what = format!("Revert of {} to '{name}'", m.name);
            finish_job(client, job, raw, wait, json, &what, out).await?;
        }
        Command::Jobs { machine } => {
            let id = match machine {
                Some(q) => Some(client.resolve(&q).await?.id),
                None => None,
            };
            let (js, raw) = client.jobs(id).await?;
            emit(out, json, &raw, render::jobs(&js));
        }
        Command::Capacity => {
            let (c, raw) = client.capacity().await?;
            emit(out, json, &raw, render::capacity(&c));
        }
        Command::Catalog => {
            let (c, raw) = client.catalog().await?;
            emit(out, json, &raw, render::catalog(&c));
        }
        Command::Images => {
            let (is, raw) = client.images().await?;
            emit(out, json, &raw, render::images(&is));
        }
        Command::Delete { machine, yes, wait } => {
            let m = client.resolve(&machine).await?;
            if !yes {
                confirm_name(&m.name)?;
            }
            let raw = client
                .request(
                    reqwest::Method::DELETE,
                    &format!("/api/machines/{}", m.id),
                    Some(serde_json::json!({ "confirm_name": m.name })),
                )
                .await?;
            let job: lab_core::Job = serde_json::from_value(raw.clone()).map_err(|e| {
                ClientError::local(
                    format!("labd sent a response labctl doesn't understand: {e}"),
                    Some("labctl and labd may be different versions."),
                )
            })?;
            let what = format!("Delete {}", m.name);
            finish_job(client, job, raw, wait, json, &what, out).await?;
        }
        Command::Extend { machine, when } => {
            let days = parse_days(&when)?;
            let m = client.resolve(&machine).await?;
            let (m, raw) = client
                .put(
                    &format!("/api/machines/{}/expiry", m.id),
                    serde_json::json!({ "expires_in_days": days }),
                )
                .await?;
            emit(out, json, &raw, render::expiry(&m));
        }
        Command::KeepRunning { machine, state } => {
            let m = client.resolve(&machine).await?;
            let (m, raw) = client
                .put(
                    &format!("/api/machines/{}/keep-running", m.id),
                    serde_json::json!({ "keep_running": state == "on" }),
                )
                .await?;
            emit(out, json, &raw, render::keep_running(&m));
        }
        Command::Login { machine } => {
            let m = client.resolve(&machine).await?;
            let (l, raw) = client.login(m.id).await?;
            emit(out, json, &raw, render::login(&m, &l));
        }
        Command::Image { command } => run_image(client, command, json, out).await?,
        Command::Agent { command } => run_agent(client, command, json, out).await?,
        Command::AgentProfiles => {
            let (ps, raw) = client.agent_profiles().await?;
            emit(out, json, &raw, render::agent_profiles(&ps));
        }
    }
    Ok(())
}

/// Pick a profile by name, id or id prefix; with no query, the only one.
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

async fn run_agent(
    client: &Client,
    command: AgentCommand,
    json: bool,
    out: &mut dyn Write,
) -> Result<(), ClientError> {
    match command {
        AgentCommand::Install {
            machine,
            profile,
            start_on_first_boot,
        } => {
            let m = client.resolve(&machine).await?;
            let (ps, _) = client.agent_profiles().await?;
            let p = resolve_profile(&ps, profile.as_deref())?;
            let (job, raw) = client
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
            finish_job(client, job, raw, true, json, &what, out).await?;
            let (a, _) = client.machine_agent(m.id).await?;
            if !json {
                let _ = out.write_all(render::machine_agent(&m, &a).as_bytes());
            }
        }
        AgentCommand::Uninstall { machine } => {
            let m = client.resolve(&machine).await?;
            let (job, raw) = client.agent_action(m.id, "uninstall", None).await?;
            let what = format!("Agent uninstall on {}", m.name);
            finish_job(client, job, raw, true, json, &what, out).await?;
        }
        AgentCommand::Status { machine, cached } => {
            let m = client.resolve(&machine).await?;
            if !cached {
                let (job, _) = client.agent_action(m.id, "check", None).await?;
                let job = client.wait_job(job.id, WAIT_TIMEOUT).await?;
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
            let (a, raw) = client.machine_agent(m.id).await?;
            emit(out, json, &raw, render::machine_agent(&m, &a));
        }
        AgentCommand::Logs { machine, output } => {
            let m = client.resolve(&machine).await?;
            let (job, raw) = client.agent_action(m.id, "logs", None).await?;
            let what = format!("Collecting the agent's logs on {}", m.name);
            finish_job(client, job, raw, true, json, &what, out).await?;
            let (a, _) = client.machine_agent(m.id).await?;
            let Some(l) = a.logs else {
                return Err(ClientError::local(
                    "labd collected the logs but has no zip to download",
                    Some("Try again; check `labctl jobs` for the job's messages."),
                ));
            };
            let bytes = client.download(&l.download_url).await?;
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
            emit(
                out,
                json,
                &serde_json::json!({ "saved": path, "size_bytes": bytes.len() }),
                format!("Saved {} ({} bytes).\n", path.display(), bytes.len()),
            );
        }
    }
    Ok(())
}

async fn run_image(
    client: &Client,
    command: ImageCommand,
    json: bool,
    out: &mut dyn Write,
) -> Result<(), ClientError> {
    match command {
        ImageCommand::Add {
            catalog_id,
            path,
            wait,
        } => {
            let (job, raw) = client.register_image(&catalog_id, &path).await?;
            let what = format!("Add {path} as {catalog_id}");
            finish_job(client, job, raw, wait, json, &what, out).await
        }
        ImageCommand::Download { catalog_id, wait } => {
            let (job, raw) = client.download_image(&catalog_id).await?;
            let what = format!("Download of {catalog_id}");
            finish_job_within(client, job, raw, wait, json, &what, out, BUILD_WAIT_TIMEOUT).await
        }
        ImageCommand::Build {
            catalog_id,
            wait,
            keep_vm_on_failure,
        } => {
            let (job, raw) = client.build_image(&catalog_id, keep_vm_on_failure).await?;
            let what = format!("Build of the {catalog_id} golden image");
            finish_job_within(client, job, raw, wait, json, &what, out, BUILD_WAIT_TIMEOUT).await
        }
        ImageCommand::Delete { image } => {
            let (is, _) = client.images().await?;
            let img = crate::client::resolve_image(&is, &image)?;
            client
                .request(
                    reqwest::Method::DELETE,
                    &format!("/api/images/{}", img.id),
                    None,
                )
                .await?;
            emit(
                out,
                json,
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
            let (is, _) = client.images().await?;
            let img = crate::client::resolve_image(&is, &image)?;
            let (job, raw) = client
                .post(&format!("/api/images/{}/backup", img.id), None)
                .await?;
            let what = format!("Backup of {}", img.name);
            finish_job_within(client, job, raw, wait, json, &what, out, BUILD_WAIT_TIMEOUT).await
        }
        ImageCommand::Backups => {
            let (bs, raw): (Vec<lab_core::ImageBackup>, _) =
                client.get("/api/images/backups").await?;
            emit(out, json, &raw, render::image_backups(&bs));
            Ok(())
        }
        ImageCommand::Restore { path, wait } => {
            let (job, raw) = client
                .post(
                    "/api/images/restore",
                    Some(serde_json::json!({ "path": path })),
                )
                .await?;
            let what = format!("Restore of {path}");
            finish_job_within(client, job, raw, wait, json, &what, out, BUILD_WAIT_TIMEOUT).await
        }
        ImageCommand::Log { job } => {
            let (js, _) = client.jobs(None).await?;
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
            let text = client.build_log(j.id).await?;
            let _ = out.write_all(text.as_bytes());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn net_conditions_parse() {
        use lab_core::NetworkMode;
        assert_eq!(
            parse_condition("offline", None, None).unwrap().mode,
            NetworkMode::Offline
        );
        let c = parse_condition("slow-wan", None, None).unwrap();
        assert_eq!(
            (c.mode, c.preset.as_deref()),
            (NetworkMode::Slow, Some("slow_wan"))
        );
        let s = lab_core::NetShaping {
            delay_ms: 200,
            jitter_ms: 0,
            loss_pct: 2.0,
            rate_kbit: None,
        };
        let c = parse_condition("slow", None, Some(s.clone())).unwrap();
        assert_eq!(c.shaping, Some(s.clone()));
        let c = parse_condition("isolated", Some("lab1".into()), None).unwrap();
        assert_eq!(c.group.as_deref(), Some("lab1"));
        assert!(parse_condition("slow", None, None).is_err());
        assert!(parse_condition("offline", Some("g".into()), None).is_err());
        assert!(parse_condition("offline", None, Some(s.clone())).is_err());
        assert!(parse_condition("lossy", None, Some(s)).is_err());
    }

    #[test]
    fn migrate_storage_refuses_non_root_with_the_fix() {
        let msg = migrate_root_problem(false, &args(&["--data-dir", "/mnt/fast", "--dry-run"]))
            .expect("refused without root");
        assert!(
            msg.starts_with("Error: labctl migrate-storage must run as root"),
            "{msg}"
        );
        assert!(
            msg.contains("Hint: stop labd") && msg.contains("sudo labctl migrate-storage"),
            "{msg}"
        );
        assert_eq!(
            migrate_root_problem(true, &args(&["--data-dir", "/mnt/fast"])),
            None
        );
        // Reading the help needs no root.
        assert_eq!(migrate_root_problem(false, &args(&["--help"])), None);
    }

    #[test]
    fn migrate_storage_help_has_no_host_paths() {
        use clap::CommandFactory;
        let mut cmd = Cli::command();
        let help = cmd
            .find_subcommand_mut("migrate-storage")
            .unwrap()
            .render_long_help()
            .to_string();
        assert!(
            help.contains("/mnt/labstore") && help.contains("/docs/admin/storage/"),
            "{help}"
        );
        assert!(
            !help.contains("/srv/labstore") && !help.contains("docs/storage.md"),
            "{help}"
        );
    }
}
