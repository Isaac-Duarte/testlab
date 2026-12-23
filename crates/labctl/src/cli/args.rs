//! `clap` argument, subcommand, and help text definitions for `labctl`.
//!
//! The `--help` output generated from these types is verified against the published reference
//! page by `tests/help_reference.rs`.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use uuid::Uuid;

const AUTH_HELP: &str = "\
Authentication:
  labctl authenticates to labd using a scoped Bearer API token (minted in the Testlab web
  portal or on the host via `labd token create`):
  - Pass --url / LABCTL_URL (e.g. https://testlab.example.com) and --token / LABCTL_TOKEN.
  - Or store defaults in ~/.config/labctl/config.toml (mode 0600) with keys `url`, `token`,
    and optional `ca_cert` (via `labctl login <url>`).
  - For local development without auth, run labd with `dev_user = \"you@example.com\"`
    (LABD_DEV_USER=you@example.com). Never use dev mode in production.

Exit codes: 0 = OK.
            exec: propagates the guest command's exit code (1 if the request failed).
            Other commands: 1 = the request failed (the error and a hint are printed).";

/// Testlab command-line tool: drive labd's API and run a local stdio MCP server.
#[derive(Debug, Parser)]
#[command(name = "labctl", version, after_long_help = AUTH_HELP)]
pub struct Cli {
    /// labd's base URL (falls back to `~/.config/labctl/config.toml`, then `http://127.0.0.1:7610`).
    #[arg(long, global = true, env = "LABCTL_URL")]
    pub url: Option<String>,
    /// Scoped Bearer API token (`Authorization: Bearer ...`).
    #[arg(long, global = true, env = "LABCTL_TOKEN", hide_env_values = true)]
    pub token: Option<String>,
    /// Print raw JSON instead of tables (for scripts).
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Command,
}

/// Value accepted by `labctl exec --shell [SHELL]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CliExecShell {
    /// Guest OS default shell (`/bin/sh` on Linux, PowerShell on Windows).
    Default,
    /// Windows PowerShell.
    Powershell,
    /// Windows Command Prompt (`cmd.exe`).
    Cmd,
    /// POSIX `/bin/sh`.
    Sh,
}

#[derive(Debug, Subcommand)]
#[expect(
    clippy::large_enum_variant,
    reason = "top-level clap Subcommand enum is parsed once at CLI startup"
)]
pub enum Command {
    /// Who labd thinks you are, and your quota.
    Me,
    /// List machines visible to you (private machines, group machines, and shared machines).
    Machines {
        /// No effect any more: every visible machine is listed. Kept so scripts keep working.
        #[arg(long, hide = true)]
        all: bool,
        /// Filter to machines placed on this compute node id.
        #[arg(long)]
        node: Option<String>,
        /// Filter to machines belonging to this group UUID (see `labctl groups`).
        #[arg(long = "group", value_name = "GROUP_ID")]
        group: Option<Uuid>,
        /// Filter to machines carrying this tag (case-insensitive).
        #[arg(long = "tag", value_name = "TAG")]
        tag: Option<String>,
    },
    /// Show one machine and its snapshots.
    Machine {
        /// Machine name, id, or id prefix (as shown by `labctl machines`).
        machine: String,
    },
    /// Create a machine, or several at once with --count (named NAME-1 to NAME-N; quota
    /// and host RAM are checked for all of them first). Examples:
    /// `labctl create test-vm --os ubuntu-24.04-server --count 3 --net offline --wait`,
    /// `labctl create win-iso --iso "Windows 11" --disk-bus sata --wait`.
    Create(CreateArgs),
    /// Show or change a machine's network condition, live (no restart). Examples:
    /// `labctl net web-1 offline`, `labctl net web-1 slow_wan`,
    /// `labctl net web-1 slow --delay 200 --loss 2 --rate 1000`,
    /// `labctl net web-1 isolated --group lab1`, `labctl net web-1 normal`.
    Net(NetArgs),
    /// The slow-network presets, the bounds of custom values, and what this host supports.
    NetConditions,
    /// Manage virtual IPMI thermal sensors on KVM machines (Linux and Windows).
    Thermal {
        #[command(subcommand)]
        command: ThermalCommand,
    },
    /// Manage virtual ACPI battery and AC adapter emulation on KVM machines (Linux and Windows).
    Battery {
        #[command(subcommand)]
        command: BatteryCommand,
    },
    /// Manage physical USB Wi-Fi adapter passthrough on KVM machines (Linux and Windows).
    Wifi {
        #[command(subcommand)]
        command: WifiCommand,
    },
    /// Start a stopped machine, or resume a hibernated machine.
    Start {
        /// Machine name, id, or id prefix.
        machine: String,
    },
    /// Shut a machine down (asks the guest OS; --force powers it off or discards saved hibernation state).
    Stop {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Power off immediately instead of a graceful shutdown (or discard saved hibernation state).
        #[arg(long)]
        force: bool,
    },
    /// Hibernate a running machine: save its memory state to disk and power it off (holds no RAM or vCPUs).
    /// Start it again to resume where it left off, or use `labctl stop --force` to discard saved state.
    Hibernate {
        /// Machine name, id, or id prefix.
        machine: String,
    },
    /// Reboot a running machine.
    Reboot {
        /// Machine name, id, or id prefix.
        machine: String,
    },
    /// Change a machine's vCPUs, memory, and/or disk size (disk is grow-only). The machine must
    /// be stopped unless `--restart` is passed. Examples:
    /// `labctl resize web-1 --size medium --wait`,
    /// `labctl resize web-1 --cpus 4 --memory-gib 8 --restart --wait`,
    /// `labctl resize web-1 --disk-gib 80 --wait`.
    Resize(ResizeArgs),
    /// Fork/clone an existing machine (running or stopped) or one of its snapshots into a new
    /// independent copy-on-write machine. Examples:
    /// `labctl clone win11-base win11-repro --wait`,
    /// `labctl clone win11-base win11-clean --snapshot clean --start --wait`.
    Clone(CloneArgs),
    /// Save a Windows or Linux machine as a reusable custom base image (owner or admin).
    /// By default (`--mode auto`), catalog machines are generalized (Sysprep on Windows,
    /// cloud-init on Linux) under a safety snapshot and restored, while ISO-booted or raw
    /// machines copy their disk as-is; the new image shows up in `labctl images`.
    MakeImage {
        /// Machine name, id, or id prefix.
        machine: String,
        /// The image's name, e.g. "Win11 + Office".
        name: String,
        /// Optional description.
        #[arg(long, short, default_value = "")]
        description: String,
        /// Preparation mode: `auto` (default), `generalize` (Sysprep / cloud-init), or `raw`
        /// (copy disk as-is).
        #[arg(long, default_value = "auto", value_parser = ["auto", "generalize", "raw"])]
        mode: String,
        /// Wait for the image to be ready.
        #[arg(long)]
        wait: bool,
    },
    /// Manage virtual optical drives (CD-ROM / ISO media) on a machine (`list`, `attach`, `eject`).
    Media {
        #[command(subcommand)]
        command: MediaCommand,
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
    /// Rename a machine's display name in Testlab (owner or admin). Does not change the
    /// hypervisor backend handle or guest OS hostname. Example: `labctl rename win11-test win11-clean`.
    Rename {
        /// Machine name, id, or id prefix.
        machine: String,
        /// New machine name (1-48 chars, [A-Za-z0-9._-], starting with a letter or digit).
        name: String,
    },
    /// List recorded console sessions for a machine (newest first).
    Recordings {
        /// Machine name, id, or id prefix.
        machine: String,
    },
    /// Show recent CPU, RAM, and host disk usage samples for a machine.
    Metrics {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Maximum number of samples to return (1-360, newest samples).
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=360))]
        limit: Option<u32>,
    },
    /// Move a machine to another compatible compute node (exports disk, imports on target, removes source).
    /// Waits for the migration job to finish by default; pass `--no-wait` to return immediately.
    Move(MoveArgs),
    /// Take a snapshot of a machine.
    Snapshot {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Snapshot name: letters, digits, `.`, `_`, `-` (e.g. before-pack-install).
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
    /// Host capacity: memory, disk, CPU, and any connected remote compute nodes.
    Capacity,
    /// Compute nodes: status, RAM, disk, and VM slots (alias for `labctl node list`).
    Nodes,
    /// List project/team groups (id, slug, member count, and optional quotas).
    Groups,
    /// Inspect distributed compute nodes (`list`, `inspect`, `metrics`, `updates`).
    Node {
        #[command(subcommand)]
        command: NodeCommand,
    },
    /// What can be created right now (and why not), with the size presets.
    Catalog,
    /// The image library: installer discs and golden images.
    Images,
    /// Sign in to a Testlab server (`labctl login https://...`), saving mode-0600 credentials to
    /// `~/.config/labctl/config.toml` and verifying `/api/me`.
    Login {
        /// Server base URL (`https://...` or `http://...`).
        url: String,
        /// Read the Bearer API token from stdin (for scripts and CI).
        #[arg(long)]
        token_stdin: bool,
        /// Optional path to a custom PEM CA certificate bundle to save in labctl's config.
        #[arg(long)]
        ca_cert: Option<PathBuf>,
        /// Optional path to write the config file (default: `~/.config/labctl/config.toml`).
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Run a command inside a running machine via the guest agent.
    ///
    /// Without `--shell`, the first token is the executable and the rest are its arguments.
    /// With `--shell` (`-s`), tokens are joined with spaces and run via the guest OS default shell
    /// (`/bin/sh -lc` on Linux, PowerShell on Windows), or pass an explicit interpreter
    /// (`--shell powershell`, `--shell cmd`, `--shell sh`).
    /// Pass `--interactive` (`-i`) to run inside the active logged-in desktop session (`labadmin`).
    /// Exits with the guest command's exit code so scripts can branch on it directly.
    ///
    /// Examples:
    ///   `labctl exec web-1 -- uname -a`
    ///   `labctl exec web-1 -s -- "systemctl status nginx | head -n 5"`
    ///   `labctl exec win11-1 --shell cmd -- "quser"`
    ///   `labctl exec win11-1 -s --interactive -- "Get-Process explorer"`
    Exec(ExecArgs),
    /// Wait until a running machine's QEMU guest agent answers `guest-ping`.
    ///
    /// Exits `0` when the guest agent is ready, or `1` if the timeout expires first.
    WaitGuest {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Maximum seconds to wait for the guest agent to respond (1..=600, default 120).
        #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u32).range(1..=600))]
        timeout: Option<u32>,
        /// Wait up to 25s for the guest agent to drop first (reboot in progress), then wait until it responds again.
        #[arg(long)]
        wait_for_reboot: bool,
    },
    /// Capture a PNG screenshot of a running machine's display.
    ///
    /// Writes `<machine>-screenshot.png` in the current directory by default, or raw PNG bytes
    /// to stdout when `-o -` is passed. Pass `--grid` to overlay full-screen pixel coordinates
    /// and `--region X,Y,W,H` to crop to a specific rectangle.
    Screenshot(ScreenshotArgs),
    /// Copy a single file between this computer and a running machine (up to 16 MiB).
    ///
    /// Prefix either the source or destination with `<machine>:` (like `scp` / `docker cp`).
    /// Use `-` as the local path to push from stdin or pull to stdout.
    ///
    /// Examples:
    ///   `labctl cp ./script.sh web-1:/tmp/script.sh`
    ///   `labctl cp ./install.ps1 win11-1:C:\Temp\install.ps1`
    ///   `labctl cp web-1:/var/log/syslog ./syslog`
    ///   `labctl cp win11-1:C:\Temp\out.txt ./out.txt`
    Cp {
        // Use `help = "..."` so `<machine>:<path>` renders verbatim without rustdoc HTML warnings.
        #[arg(help = "Source: local path (or `-` for stdin) or <machine>:<guest_path>")]
        src: String,
        #[arg(help = "Destination: local path (or `-` for stdout) or <machine>:<guest_path>")]
        dst: String,
        /// Maximum bytes to pull from the guest (pull only; 1..=16777216, default 4 MiB).
        #[arg(
            long,
            value_name = "BYTES",
            value_parser = clap::value_parser!(u32).range(1..=16_777_216)
        )]
        max_bytes: Option<u32>,
    },
    /// Unlock or sign into a running machine's graphical console desktop server-side.
    ///
    /// Reattaches disconnected Windows sessions via `tscon`, unlocks Linux sessions via
    /// `loginctl`, or signs in via the virtual keyboard using labd's stored guest credentials
    /// (without exposing the password).
    Unlock {
        /// Machine name, id, or id prefix.
        machine: String,
    },
    /// Send named keyboard chords and/or printable ASCII text to a running machine's console.
    ///
    /// Examples:
    ///   `labctl send-keys win11-1 Enter`
    ///   `labctl send-keys win11-1 Ctrl+Alt+Delete`
    ///   `labctl send-keys win11-1 Win+R --text "notepad.exe\n"`
    SendKeys(SendKeysArgs),
    /// Send mouse actions (`click`, `double_click`, `triple_click`, `right_click`, `middle_click`,
    /// `move`, `mouse_down`, `mouse_up`, `drag`, `scroll`) in framebuffer pixel coordinates or by
    /// UI tree `--target-ref` to a running machine's console.
    ///
    /// Examples:
    ///   `labctl mouse win11-1 click 640 400`
    ///   `labctl mouse win11-1 drag 100 100 --to-x 400 --to-y 300`
    ///   `labctl mouse win11-1 scroll 500 500 --scroll-delta -3`
    Mouse(MouseArgs),
    /// Inspect visible desktop windows and interactive UI elements with pixel bounds and centers.
    ///
    /// Requires an unlocked graphical session (`labctl unlock <machine>` first).
    UiTree(UiTreeArgs),
    /// Read or write the active guest desktop clipboard (`get` or `set`).
    Clipboard {
        /// Machine name, id, or id prefix.
        machine: String,
        #[command(subcommand)]
        action: ClipboardCommand,
    },
    /// List and inspect software packs.
    Pack {
        #[command(subcommand)]
        command: PackCommand,
    },
    /// List and inspect software pack profiles.
    PackProfile {
        #[command(subcommand)]
        command: PackProfileCommand,
    },
    /// Manage software packs installed on a machine (list, install, uninstall, check, logs, action).
    Software {
        #[command(subcommand)]
        command: SoftwareCommand,
    },
    /// List and run standalone runbook scripts on a machine.
    Runbook {
        #[command(subcommand)]
        command: RunbookCommand,
    },
    /// Run a stdio Model Context Protocol (MCP) server for AI-driven VM and software testing.
    ///
    /// Speaks newline-delimited JSON-RPC 2.0 on stdin/stdout; diagnostics go to stderr.
    /// Pass `--prefix` (for example `--prefix e2e-`) to restrict machine creation and all
    /// mutating or guest-accessing tools to machines whose names start with that prefix.
    Mcp {
        /// Restrict creation and mutating/guest tools to machines whose names start with this
        /// prefix (e.g. `e2e-`). Also filters `list_machines` to matching machines by default.
        #[arg(long)]
        prefix: Option<String>,
        /// Selectable MCP tool surface profile (`full`, `cua`, or `infra`; default: `full`).
        #[arg(long, default_value = "full", value_parser = ["full", "cua", "infra"])]
        profile: String,
    },
}

/// Parsed arguments for `labctl create`.
#[derive(Debug, Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI flag struct mirrors clap's parsed `labctl create` options"
)]
pub struct CreateArgs {
    /// Machine name (with --count: the base of the names).
    pub name: String,
    /// Catalog id of the OS, e.g. ubuntu-24.04-server or win11-24h2 (see `labctl
    /// catalog`). Optional with --image or --iso.
    #[arg(long)]
    pub os: Option<String>,
    /// OS family for ISO boot (`linux` or `windows`; defaults to the ISO's OS when known).
    #[arg(long, value_parser = ["linux", "windows"])]
    pub os_family: Option<String>,
    /// Size preset: small, medium, or large (defaults to the smallest preset that fits the OS;
    /// see `labctl catalog`).
    #[arg(long, value_parser = ["small", "medium", "large"])]
    pub size: Option<String>,
    /// Custom size: vCPUs (with --memory-gib and --disk-gib; overrides --size).
    #[arg(long, requires_all = ["memory_gib", "disk_gib"])]
    pub cpus: Option<u32>,
    /// Custom size: memory in GiB.
    #[arg(long, requires = "cpus")]
    pub memory_gib: Option<u64>,
    /// Custom size: disk in GiB.
    #[arg(long, requires = "cpus")]
    pub disk_gib: Option<u64>,
    /// A custom base image made from a machine (name or id, see `labctl images`).
    /// Mutually exclusive with --iso.
    #[arg(long, visible_alias = "base-image", conflicts_with = "iso")]
    pub image: Option<String>,
    /// Boot a blank disk from a ready ISO image (name, id, or id prefix; see `labctl images`).
    /// Mutually exclusive with --image.
    #[arg(long, value_name = "NAME_OR_ID", conflicts_with = "image")]
    pub iso: Option<String>,
    /// Primary system disk controller bus (`virtio` or `sata`; defaults to `sata` for
    /// Windows ISO boot and `virtio` otherwise).
    #[arg(long, value_parser = ["virtio", "sata"])]
    pub disk_bus: Option<String>,
    /// Override UEFI Secure Boot (`true` or `false`; omit for OS default).
    #[arg(long, value_name = "BOOL")]
    pub secure_boot: Option<bool>,
    /// Override emulated TPM 2.0 (`true` or `false`; omit for OS default).
    #[arg(long, value_name = "BOOL")]
    pub tpm: Option<bool>,
    /// Attach the `virtio-win` driver ISO as a second optical drive when booting from an ISO.
    #[arg(long, conflicts_with = "no_virtio_win")]
    pub attach_virtio_win: bool,
    /// Do not auto-attach the `virtio-win` driver ISO when booting a Windows ISO.
    #[arg(long, conflicts_with = "attach_virtio_win")]
    pub no_virtio_win: bool,
    /// Install one or more software packs after setup (repeatable: `--pack slug` or
    /// `--pack slug:profile`).
    #[arg(long = "pack", value_name = "SLUG[:PROFILE]")]
    pub packs: Vec<String>,
    /// Don't take the "clean" snapshot after setup.
    #[arg(long)]
    pub no_clean_snapshot: bool,
    /// Delete it automatically after this many days, e.g. 7d.
    #[arg(long)]
    pub expires: Option<String>,
    /// Network condition once it's set up: normal, offline, isolated, or a slow preset
    /// (`slow_wan`, lossy, satellite, `mobile_3g`; see `labctl net-conditions`).
    #[arg(long, default_value = "normal")]
    pub net: String,
    /// Enable virtual IPMI thermal sensors at creation (`on`, `normal`, `warm`, `throttling`,
    /// `overheat`, or `cold`; KVM Linux and Windows only).
    #[arg(long, value_name = "PRESET")]
    pub thermal: Option<String>,
    /// Enable virtual ACPI battery and AC adapter emulation at creation. Pass `--battery` for
    /// defaults or `--battery=<PRESET>` (`on`, `healthy_ac`, `discharging`, `charging`, `low`,
    /// `critical`, `degraded`, `worn_out`, or `missing`; KVM Linux and Windows only).
    #[arg(
        long,
        value_name = "PRESET",
        num_args = 0..=1,
        default_missing_value = "on",
        require_equals = true
    )]
    pub battery: Option<String>,
    /// Enable virtual ACPI battery emulation at creation with a specific preset (`healthy_ac`,
    /// `discharging`, `charging`, `low`, `critical`, `degraded`, `worn_out`, or `missing`).
    #[arg(long, value_name = "PRESET")]
    pub battery_preset: Option<String>,
    /// Attach an available physical USB Wi-Fi passthrough adapter from the KVM compute node on
    /// creation (Linux and Windows KVM only; see `labctl wifi adapters`).
    #[arg(long)]
    pub wifi: bool,
    /// Pin creation to a specific compute node id (default: automatic placement).
    #[arg(long)]
    pub node: Option<String>,
    /// Require compute nodes carrying this label (repeatable, e.g. `--node-label gpu`).
    #[arg(long = "node-label", value_name = "LABEL")]
    pub node_labels: Vec<String>,
    /// Attach a tag to the machine (repeatable, lowercase `[a-z0-9._-]`, e.g. `--tag qa-env`).
    #[arg(long = "tag", value_name = "TAG")]
    pub tags: Vec<String>,
    /// Associate the machine with a project/team group UUID (see `labctl groups`).
    #[arg(long = "group", value_name = "GROUP_ID")]
    pub group: Option<Uuid>,
    /// Initial visibility: `private` (default), `group` (requires `--group`), or `everyone`.
    #[arg(long, value_parser = ["private", "group", "everyone"])]
    pub visibility: Option<String>,
    /// How many to create (2-10).
    #[arg(long)]
    pub count: Option<u32>,
    /// Wait until they're ready.
    #[arg(long)]
    pub wait: bool,
}

/// Subcommands for `labctl thermal`.
#[derive(Debug, Subcommand)]
pub enum ThermalCommand {
    /// List built-in thermal presets (`normal`, `warm`, `throttling`, `overheat`, `cold`) and bounds.
    Presets,
    /// Inspect virtual thermal sensors on a machine.
    Get {
        /// Machine name, id, or id prefix.
        machine: String,
    },
    /// Enable virtual IPMI thermal sensors on a machine (stopped VM to attach hardware).
    Enable {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Optional initial preset (`normal`, `warm`, `throttling`, `overheat`, `cold`).
        #[arg(long)]
        preset: Option<String>,
    },
    /// Disable and detach virtual IPMI thermal hardware on a stopped machine.
    Disable {
        /// Machine name, id, or id prefix.
        machine: String,
    },
    /// Switch an enabled machine's sensors to a built-in preset live.
    Preset {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Preset id (`normal`, `warm`, `throttling`, `overheat`, `cold`).
        preset: String,
    },
    /// Live-update a single virtual thermal sensor's temperature, thresholds, name, or fault state.
    Set {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Target sensor id or name (e.g. `cpu`, `ambient`, `exhaust`).
        sensor: String,
        /// New temperature in degrees Celsius (-128 to 127).
        #[arg(long, allow_hyphen_values = true)]
        temp: Option<f32>,
        /// New warning (Upper Non-Critical) threshold (°C).
        #[arg(long, allow_hyphen_values = true)]
        warning: Option<f32>,
        /// Clear the warning threshold.
        #[arg(long, conflicts_with = "warning")]
        clear_warning: bool,
        /// New critical (Upper Critical) threshold (°C).
        #[arg(long, allow_hyphen_values = true)]
        critical: Option<f32>,
        /// Clear the critical threshold.
        #[arg(long, conflicts_with = "critical")]
        clear_critical: bool,
        /// Rename the sensor (1-16 printable ASCII chars).
        #[arg(long)]
        name: Option<String>,
        /// Simulate a faulted/unavailable sensor (`true`) or restore normal reading (`false`).
        #[arg(long, value_name = "BOOL")]
        fault: Option<bool>,
    },
}

/// Operational battery state accepted by `labctl battery set` and `labctl battery update`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
#[value(rename_all = "snake_case")]
pub enum CliBatteryState {
    /// Battery is at full charge on AC power.
    Full,
    /// Battery is actively charging from AC power.
    Charging,
    /// Battery is actively discharging under system load.
    Discharging,
    /// Connected to AC power without charging or discharging (or battery removed).
    #[value(alias = "not-charging")]
    NotCharging,
    /// Battery is critically low.
    Critical,
}

impl From<CliBatteryState> for lab_core::BatteryState {
    fn from(value: CliBatteryState) -> Self {
        match value {
            CliBatteryState::Full => Self::Full,
            CliBatteryState::Charging => Self::Charging,
            CliBatteryState::Discharging => Self::Discharging,
            CliBatteryState::NotCharging => Self::NotCharging,
            CliBatteryState::Critical => Self::Critical,
        }
    }
}

/// Shared battery override flags for `labctl battery set` and `labctl battery update`.
#[derive(Debug, Default, Args)]
pub struct BatteryFieldArgs {
    /// Built-in battery preset id (`healthy_ac`, `discharging`, `charging`, `low`, `critical`,
    /// `degraded`, `worn_out`, or `missing`) applied before any explicit field overrides.
    #[arg(long, value_name = "PRESET")]
    pub preset: Option<String>,
    /// State-of-charge percentage (`0` to `100`).
    #[arg(long, value_name = "PCT")]
    pub charge: Option<f32>,
    /// Battery health percentage (`1` to `150`; computes full-charge capacity from design
    /// capacity, mutually exclusive with `--full-mwh`).
    #[arg(long, value_name = "PCT", conflicts_with = "full_mwh")]
    pub health: Option<f32>,
    /// Cumulative charge/discharge cycle count (`0` to `100000`).
    #[arg(long, value_name = "N")]
    pub cycles: Option<u32>,
    /// Virtual AC adapter state (`true` = online, `false` = unplugged).
    #[arg(long, value_name = "BOOL")]
    pub ac: Option<bool>,
    /// Battery pack presence (`true` = inserted, `false` = removed).
    #[arg(long, value_name = "BOOL")]
    pub present: Option<bool>,
    /// Operational battery state (`full`, `charging`, `discharging`, `not_charging`, `critical`).
    #[arg(long, value_name = "STATE")]
    pub state: Option<CliBatteryState>,
    /// Instantaneous charge or discharge power rate in mW (`0` to `500000`).
    #[arg(long, value_name = "MW")]
    pub rate_mw: Option<u32>,
    /// Factory design capacity in mWh (`100` to `1000000`).
    #[arg(long, value_name = "MWH")]
    pub design_mwh: Option<u32>,
    /// Current full-charge capacity in mWh (`100` to `1000000`; mutually exclusive with `--health`).
    #[arg(long, value_name = "MWH", conflicts_with = "health")]
    pub full_mwh: Option<u32>,
    /// Current terminal voltage in mV (`1000` to `60000`, or `0` when absent).
    #[arg(long, value_name = "MV")]
    pub voltage_mv: Option<u32>,
    /// Nominal design voltage in mV (`1000` to `60000`).
    #[arg(long, value_name = "MV")]
    pub design_voltage_mv: Option<u32>,
    /// Low-battery warning threshold percentage (`0` to `100`).
    #[arg(long, value_name = "PCT")]
    pub warning: Option<u8>,
    /// Critical low-battery threshold percentage (`0` to `100`).
    #[arg(long, value_name = "PCT")]
    pub low: Option<u8>,
    /// ACPI `_BIX` model identifier (1-32 printable ASCII chars).
    #[arg(long)]
    pub model: Option<String>,
    /// ACPI `_BIX` serial number (1-32 printable ASCII chars).
    #[arg(long)]
    pub serial: Option<String>,
    /// ACPI `_BIX` chemistry string (e.g. `LION`, 1-32 printable ASCII chars).
    #[arg(long)]
    pub chemistry: Option<String>,
    /// ACPI `_BIX` OEM / manufacturer name (1-32 printable ASCII chars).
    #[arg(long)]
    pub oem: Option<String>,
}

/// Subcommands for `labctl battery`.
#[derive(Debug, Subcommand)]
pub enum BatteryCommand {
    /// List built-in battery presets (`healthy_ac`, `discharging`, `charging`, `low`, `critical`,
    /// `degraded`, `worn_out`, `missing`) and bounds.
    Presets,
    /// Inspect virtual ACPI battery and AC adapter state on a machine.
    Get {
        /// Machine name, id, or id prefix.
        machine: String,
    },
    /// Enable, disable, or configure virtual ACPI battery emulation on a machine (attaching or
    /// detaching hardware requires the machine to be stopped; once attached, updates apply live).
    Set {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Enable virtual ACPI battery and AC adapter hardware.
        #[arg(long, conflicts_with = "disable")]
        enable: bool,
        /// Disable and detach virtual ACPI battery and AC adapter hardware.
        #[arg(long, conflicts_with = "enable")]
        disable: bool,
        #[command(flatten)]
        fields: BatteryFieldArgs,
    },
    /// Live-update battery charge, AC state, presence, wear/health, cycles, capacities, voltage,
    /// thresholds, identity, or preset on an enabled machine.
    Update {
        /// Machine name, id, or id prefix.
        machine: String,
        #[command(flatten)]
        fields: BatteryFieldArgs,
    },
}

/// Subcommands for `labctl wifi`.
#[derive(Debug, Subcommand)]
pub enum WifiCommand {
    /// List physical USB Wi-Fi adapters detected across compute nodes and their availability.
    Adapters,
    /// Inspect a machine's attached USB Wi-Fi adapter and its compute node's adapter pool.
    Get {
        /// Machine name, id, or id prefix.
        machine: String,
    },
    /// Attach (or hot-plug) a physical USB Wi-Fi adapter from the machine's compute node.
    Attach {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Optional physical USB port path (e.g. `1-9`). Omit to claim the first free adapter.
        #[arg(long, value_name = "PORT_ID")]
        adapter: Option<String>,
    },
    /// Detach (or hot-unplug) any physical USB Wi-Fi adapter from a machine.
    Detach {
        /// Machine name, id, or id prefix.
        machine: String,
    },
}

/// Parsed arguments for `labctl net`.
#[derive(Debug, Args)]
pub struct NetArgs {
    /// Machine name, id, or id prefix.
    pub machine: String,
    /// normal, offline, isolated, slow (with --delay/--jitter/--loss/--rate), or a slow
    /// preset (see `labctl net-conditions`). Leave out to show the current one.
    pub condition: Option<String>,
    /// isolated: machines with the same group reach each other (default: your other
    /// isolated machines without a group).
    #[arg(long)]
    pub group: Option<String>,
    /// slow: added round-trip latency in ms.
    #[arg(long)]
    pub delay: Option<u32>,
    /// slow: latency variation in ms.
    #[arg(long)]
    pub jitter: Option<u32>,
    /// slow: packet loss in percent.
    #[arg(long)]
    pub loss: Option<f32>,
    /// slow: bandwidth cap each way in kbit/s.
    #[arg(long)]
    pub rate: Option<u32>,
}

/// Parsed arguments for `labctl resize`.
#[derive(Debug, Args)]
pub struct ResizeArgs {
    /// Machine name, id, or id prefix.
    pub machine: String,
    /// Size preset: small, medium, or large (keeps current disk if the preset's disk is
    /// smaller; see `labctl catalog`).
    #[arg(long, value_parser = ["small", "medium", "large"])]
    pub size: Option<String>,
    /// New vCPU count (overrides --size if both given).
    #[arg(long)]
    pub cpus: Option<u32>,
    /// New memory in GiB (overrides --size if both given).
    #[arg(long)]
    pub memory_gib: Option<u64>,
    /// New disk size in GiB, grow-only (overrides --size if both given).
    #[arg(long)]
    pub disk_gib: Option<u64>,
    /// If the machine is running, stop it first, apply the new size, and start it again.
    #[arg(long)]
    pub restart: bool,
    /// Wait for the resize to finish.
    #[arg(long)]
    pub wait: bool,
}

/// Parsed arguments for `labctl clone`.
#[derive(Debug, Args)]
pub struct CloneArgs {
    /// Source machine name, id, or id prefix.
    pub source: String,
    /// Name for the new forked machine (1-48 chars, [A-Za-z0-9._-]).
    pub name: String,
    /// Optional snapshot name on the source machine to fork from.
    #[arg(long)]
    pub snapshot: Option<String>,
    /// Alias for `--snapshot` used by checkpoint-oriented CUA callers.
    #[arg(long)]
    pub from_snapshot: Option<String>,
    /// Allow cloning a hibernated machine's quiescent disk (cold boot on start; saved RAM state is not cloned).
    #[arg(long)]
    pub warm_checkpoint: bool,
    /// Start the forked machine once disk cloning finishes.
    #[arg(long)]
    pub start: bool,
    /// Optional notes for the forked machine.
    #[arg(long)]
    pub notes: Option<String>,
    /// Auto-delete after this many days (1d-365d, or `never`).
    #[arg(long)]
    pub expires: Option<String>,
    /// Wait for the clone job to finish.
    #[arg(long)]
    pub wait: bool,
}

/// Parsed arguments for `labctl move`.
#[derive(Debug, Args)]
pub struct MoveArgs {
    /// Machine name, id, or id prefix.
    pub machine: String,
    /// Target compute node id (as shown by `labctl node list`).
    #[arg(long)]
    pub node: String,
    /// Keep the machine running on the target node after transfer (defaults to preserving prior run state).
    #[arg(long)]
    pub keep_running: bool,
    /// Confirm moving a machine out of a node-local isolated network even when sibling VMs stay on the source node.
    #[arg(long)]
    pub force_break_isolated: bool,
    /// Queue the move job and exit immediately instead of waiting for completion.
    #[arg(long)]
    pub no_wait: bool,
}

/// Parsed arguments for `labctl exec`.
#[derive(Debug, Args)]
pub struct ExecArgs {
    /// Machine name, id, or id prefix.
    pub machine: String,
    /// Run the command through a guest shell (omit value for OS default, or pass `powershell`, `cmd`, or `sh`).
    #[arg(
        short,
        long,
        value_name = "SHELL",
        num_args = 0..=1,
        default_missing_value = "default"
    )]
    pub shell: Option<CliExecShell>,
    /// Run inside the active logged-in desktop session (e.g. `labadmin`) instead of the background service session.
    #[arg(short, long)]
    pub interactive: bool,
    /// Maximum seconds to wait for the command to finish (1..=600, default 60).
    #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u32).range(1..=600))]
    pub timeout: Option<u32>,
    /// Command and arguments to run inside the guest (separate from labctl options with `--`).
    #[arg(required = true, trailing_var_arg = true, num_args = 1..)]
    pub command: Vec<String>,
}

/// Parsed arguments for `labctl screenshot`.
#[derive(Debug, Args)]
pub struct ScreenshotArgs {
    /// Machine name, id, or id prefix.
    pub machine: String,
    // Use `help = "..."` instead of a doc comment so `<machine>` is rendered verbatim in
    // `--help` without triggering `rustdoc::invalid_html_tags`.
    #[arg(
        short,
        long,
        value_name = "PATH",
        help = "Where to save the PNG (file, directory, or `-` for raw PNG bytes on stdout; default: <machine>-screenshot.png)"
    )]
    pub output: Option<PathBuf>,
    /// Overlay 50px/100px alignment grid lines and full-screen pixel coordinate labels.
    #[arg(long)]
    pub grid: bool,
    /// Crop rectangle in full-screen pixels as `X,Y,W,H` (e.g. `100,100,400,300`).
    #[arg(long, value_name = "X,Y,W,H")]
    pub region: Option<String>,
    /// Optional maximum long-edge pixel dimension for aspect-preserving downscaling (e.g. `1280`).
    #[arg(long, value_name = "PX", value_parser = clap::value_parser!(u32).range(64..=8192))]
    pub max_long_edge: Option<u32>,
    /// Lossless image format (`png` or `webp`; default: `png`).
    #[arg(long, value_parser = ["png", "webp"])]
    pub format: Option<String>,
}

/// Parsed arguments for `labctl send-keys`.
#[derive(Debug, Args)]
pub struct SendKeysArgs {
    /// Machine name, id, or id prefix.
    pub machine: String,
    /// Printable US-ASCII text to type after any named keys.
    #[arg(long)]
    pub text: Option<String>,
    /// Milliseconds between keyboard events (0..=500, default 40).
    #[arg(long, value_name = "MS", value_parser = clap::value_parser!(u32).range(0..=500))]
    pub delay_ms: Option<u32>,
    /// Text typing strategy (`ascii`, `clipboard`, or `auto`).
    #[arg(long, value_parser = ["ascii", "clipboard", "auto"])]
    pub unicode_mode: Option<String>,
    /// Release all currently held keys, modifiers, and mouse buttons.
    #[arg(long)]
    pub release_all: bool,
    /// Named keys or `+`-joined chords to press (e.g. `Enter`, `Escape`, `Ctrl+Alt+Delete`, `Win+R`).
    pub keys: Vec<String>,
}

/// Parsed arguments for `labctl mouse`.
#[derive(Debug, Args)]
pub struct MouseArgs {
    /// Machine name, id, or id prefix.
    pub machine: String,
    /// Pointer action: `click`, `double_click`, `triple_click`, `right_click`, `middle_click`, `move`, `mouse_down`, `mouse_up`, `drag`, or `scroll`.
    #[arg(value_parser = ["click", "double_click", "triple_click", "right_click", "middle_click", "move", "mouse_down", "mouse_up", "drag", "scroll"])]
    pub action: String,
    /// Target X coordinate in framebuffer pixels (omit when using `--target-ref`).
    pub x: Option<u32>,
    /// Target Y coordinate in framebuffer pixels (omit when using `--target-ref`).
    pub y: Option<u32>,
    /// Destination X coordinate in pixels (required for `drag`).
    #[arg(long)]
    pub to_x: Option<u32>,
    /// Destination Y coordinate in pixels (required for `drag`).
    #[arg(long)]
    pub to_y: Option<u32>,
    /// Vertical scroll ticks: positive = up, negative = down, in -20..=20.
    #[arg(long, allow_hyphen_values = true, value_parser = clap::value_parser!(i32).range(-20..=20))]
    pub scroll_delta: Option<i32>,
    /// Horizontal scroll ticks: positive = right, negative = left, in -20..=20.
    #[arg(long, allow_hyphen_values = true, value_parser = clap::value_parser!(i32).range(-20..=20))]
    pub scroll_dx: Option<i32>,
    /// Optional modifier keys held during the pointer action (repeatable, e.g. `--modifier Ctrl`).
    #[arg(long = "modifier", value_name = "KEY")]
    pub modifiers: Vec<String>,
    /// Epoch-scoped UI element reference from `labctl ui-tree` (e.g. `e5`).
    #[arg(long)]
    pub target_ref: Option<String>,
    /// UI tree snapshot epoch paired with `--target-ref`.
    #[arg(long)]
    pub epoch: Option<u64>,
    /// Optional framebuffer width in pixels (omit with --screen-height to auto-detect).
    #[arg(long)]
    pub screen_width: Option<u32>,
    /// Optional framebuffer height in pixels (omit with --screen-width to auto-detect).
    #[arg(long)]
    pub screen_height: Option<u32>,
}

/// Parsed arguments for `labctl ui-tree`.
#[derive(Debug, Args)]
pub struct UiTreeArgs {
    /// Machine name, id, or id prefix.
    pub machine: String,
    /// Output format (`json` or `yaml`).
    #[arg(long, value_parser = ["json", "yaml"])]
    pub format: Option<String>,
    /// Optional case-insensitive window title substring filter.
    #[arg(long, value_name = "SUBSTR")]
    pub window: Option<String>,
    /// Maximum UI tree traversal depth (1..=6, default 3).
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=6))]
    pub max_depth: Option<u32>,
    /// Maximum interactive UI elements to return (1..=500, default 150).
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=500))]
    pub max_elements: Option<u32>,
}

#[derive(Debug, Subcommand)]
pub enum ClipboardCommand {
    /// Print the active guest desktop clipboard text to stdout (up to 64 KiB UTF-8).
    Get,
    /// Write UTF-8 text (up to 64 KiB) to the active guest desktop clipboard.
    Set {
        /// Text to write to the guest clipboard (omit if passing `--stdin`).
        text: Option<String>,
        /// Read clipboard text from standard input instead of a positional argument.
        #[arg(long)]
        stdin: bool,
        /// Send `Ctrl+V` after writing the clipboard.
        #[arg(long)]
        paste: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum PackCommand {
    /// List available software packs.
    List,
    /// Inspect one software pack (slug, name, or UUID).
    Inspect {
        /// Pack slug, name, or UUID.
        pack: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum PackProfileCommand {
    /// List configured software pack profiles.
    List {
        /// Filter to profiles belonging to this pack (slug, name, or UUID).
        #[arg(long)]
        pack: Option<String>,
    },
    /// Inspect one pack profile (name, UUID, or unique prefix).
    Inspect {
        /// Profile name, UUID, or unique prefix.
        profile: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum SoftwareCommand {
    /// List software packs installed on a machine.
    List {
        /// Machine name, id, or id prefix.
        machine: String,
    },
    /// Install a software pack onto a running machine (takes a safety snapshot when supported).
    Install {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Software pack slug, name, or UUID.
        pack: String,
        /// Pack profile name, UUID, or unique prefix.
        #[arg(long)]
        profile: Option<String>,
        /// Install-time option override as `KEY=VALUE` (repeatable).
        #[arg(long = "opt", value_name = "KEY=VALUE")]
        opt: Vec<String>,
    },
    /// Uninstall a software pack from a running machine.
    Uninstall {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Software pack slug, name, or UUID.
        pack: String,
    },
    /// Run a software pack health check on a machine (or inspect stored state with `--cached`).
    Check {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Software pack slug, name, or UUID.
        pack: String,
        /// Show last stored health result without running a guest check.
        #[arg(long)]
        cached: bool,
    },
    /// Collect scrubbed diagnostic logs for a software pack into a zip file and download it.
    Logs {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Software pack slug, name, or UUID.
        pack: String,
        #[arg(
            long,
            short,
            help = "Where to save the zip: a file, or a folder to save <pack>-logs-<machine>.zip in (default: here)"
        )]
        output: Option<PathBuf>,
    },
    /// Execute a Day-2 action defined by a software pack on a running machine.
    Action {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Software pack slug, name, or UUID.
        pack: String,
        /// Day-2 action slug.
        action: String,
        /// Runtime action parameter as `KEY=VALUE` (repeatable).
        #[arg(long = "param", value_name = "KEY=VALUE")]
        param: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum RunbookCommand {
    /// List available standalone runbook scripts.
    List,
    /// Execute a standalone runbook script on a running machine.
    Run {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Runbook slug, name, or UUID.
        slug: String,
        /// Runtime runbook parameter as `KEY=VALUE` (repeatable).
        #[arg(long = "param", value_name = "KEY=VALUE")]
        param: Vec<String>,
        #[arg(
            long,
            short,
            help = "If the runbook produces a diagnostic bundle zip, save it to this file or folder"
        )]
        output: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum MediaCommand {
    /// List virtual optical drive slots and mounted ISOs on a machine.
    List {
        /// Machine name, id, or id prefix.
        machine: String,
    },
    /// Insert or swap a ready ISO image into a machine's virtual optical drive (running or stopped).
    Attach {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Ready ISO image name, id, or id prefix (see `labctl images`).
        iso: String,
        /// Optional optical drive target device (e.g. `sda`, `sdb`). Omit for the primary slot.
        #[arg(long)]
        dev: Option<String>,
        /// Wait for the attach job to finish.
        #[arg(long)]
        wait: bool,
    },
    /// Eject an inserted ISO image from a machine's virtual optical drive (running or stopped).
    Eject {
        /// Machine name, id, or id prefix.
        machine: String,
        /// Optional optical drive target device (e.g. `sda`, `sdb`). Omit to eject the first
        /// occupied drive.
        #[arg(long)]
        dev: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum NodeCommand {
    /// List all registered compute nodes.
    List,
    /// Inspect one compute node's status, capabilities, labels, and capacity.
    Inspect {
        /// Compute node id (as shown by `labctl node list`).
        id: String,
    },
    /// Show recent host CPU, load, RAM, disk, I/O, and WebSocket RTT samples for a compute node.
    Metrics {
        /// Compute node id (as shown by `labctl node list`).
        id: String,
        /// Maximum number of samples to return (1-360, newest samples).
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=360))]
        limit: Option<u32>,
    },
    /// Show fleet node update policy, active rollout progress, hosted releases, and recent updates.
    Updates,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resize_arg_parsing() {
        let cli = Cli::try_parse_from([
            "labctl",
            "resize",
            "web-1",
            "--size",
            "large",
            "--cpus",
            "6",
            "--memory-gib",
            "12",
            "--disk-gib",
            "100",
            "--restart",
            "--wait",
        ])
        .unwrap();
        match cli.command {
            Command::Resize(ResizeArgs {
                machine,
                size,
                cpus,
                memory_gib,
                disk_gib,
                restart,
                wait,
            }) => {
                assert_eq!(machine, "web-1");
                assert_eq!(size.as_deref(), Some("large"));
                assert_eq!(cpus, Some(6));
                assert_eq!(memory_gib, Some(12));
                assert_eq!(disk_gib, Some(100));
                assert!(restart);
                assert!(wait);
            }
            other => panic!("expected Resize, got {other:?}"),
        }

        // Single-field resize without --size is accepted by clap.
        let cli = Cli::try_parse_from(["labctl", "resize", "web-1", "--disk-gib", "64"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Resize(ResizeArgs {
                size: None,
                cpus: None,
                memory_gib: None,
                disk_gib: Some(64),
                restart: false,
                wait: false,
                ..
            })
        ));

        // Invalid --size preset is rejected by clap.
        assert!(Cli::try_parse_from(["labctl", "resize", "web-1", "--size", "xlarge"]).is_err());
        assert!(Cli::try_parse_from(["labctl", "resize", "web-1", "--size", "custom"]).is_err());
    }

    #[test]
    fn iso_create_make_image_mode_and_media_arg_parsing() {
        let cli = Cli::try_parse_from([
            "labctl",
            "create",
            "win-iso",
            "--iso",
            "Windows 11",
            "--os-family",
            "windows",
            "--disk-bus",
            "sata",
            "--secure-boot",
            "true",
            "--tpm",
            "false",
            "--attach-virtio-win",
            "--wait",
        ])
        .unwrap();
        match cli.command {
            Command::Create(CreateArgs {
                name,
                os,
                os_family,
                iso,
                disk_bus,
                secure_boot,
                tpm,
                attach_virtio_win,
                no_virtio_win,
                wait,
                ..
            }) => {
                assert_eq!(name, "win-iso");
                assert!(os.is_none());
                assert_eq!(os_family.as_deref(), Some("windows"));
                assert_eq!(iso.as_deref(), Some("Windows 11"));
                assert_eq!(disk_bus.as_deref(), Some("sata"));
                assert_eq!(secure_boot, Some(true));
                assert_eq!(tpm, Some(false));
                assert!(attach_virtio_win);
                assert!(!no_virtio_win);
                assert!(wait);
            }
            other => panic!("expected Create, got {other:?}"),
        }

        // --base-image alias works cleanly and conflicts with --iso.
        let cli =
            Cli::try_parse_from(["labctl", "create", "c1", "--base-image", "Debian 13"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Create(CreateArgs {
                image: Some(_),
                iso: None,
                ..
            })
        ));
        assert!(
            Cli::try_parse_from([
                "labctl",
                "create",
                "bad",
                "--iso",
                "a.iso",
                "--base-image",
                "b"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "labctl",
                "create",
                "bad",
                "--iso",
                "a.iso",
                "--attach-virtio-win",
                "--no-virtio-win"
            ])
            .is_err()
        );

        // make-image --mode parses auto/generalize/raw and rejects unknown values.
        let cli =
            Cli::try_parse_from(["labctl", "make-image", "vm1", "Img", "--mode", "raw"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::MakeImage { mode, .. } if mode == "raw"
        ));
        assert!(
            Cli::try_parse_from(["labctl", "make-image", "vm1", "Img", "--mode", "bogus"]).is_err()
        );

        // media list / attach / eject.
        let cli = Cli::try_parse_from(["labctl", "media", "list", "vm1"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Media {
                command: MediaCommand::List { machine }
            } if machine == "vm1"
        ));
        let cli = Cli::try_parse_from([
            "labctl", "media", "attach", "vm1", "Alpine", "--dev", "sdb", "--wait",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Media {
                command: MediaCommand::Attach {
                    machine,
                    iso,
                    dev: Some(dev),
                    wait: true
                }
            } if machine == "vm1" && iso == "Alpine" && dev == "sdb"
        ));
        let cli = Cli::try_parse_from(["labctl", "media", "eject", "vm1", "--dev", "sda"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Media {
                command: MediaCommand::Eject {
                    machine,
                    dev: Some(dev)
                }
            } if machine == "vm1" && dev == "sda"
        ));
    }

    #[test]
    fn node_updates_arg_parsing() {
        let cli = Cli::try_parse_from(["labctl", "node", "updates"]).unwrap();
        assert!(!cli.json);
        assert!(matches!(
            cli.command,
            Command::Node {
                command: NodeCommand::Updates
            }
        ));

        let cli = Cli::try_parse_from(["labctl", "node", "updates", "--json"]).unwrap();
        assert!(cli.json);
        assert!(matches!(
            cli.command,
            Command::Node {
                command: NodeCommand::Updates
            }
        ));
    }
}
