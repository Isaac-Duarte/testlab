//! OS service management (`lab-node service install|uninstall|restart`).
//!
//! Renders hardened Linux systemd unit files (`lab-node.service` + optional
//! `testlab-docker-user.service`) and macOS LaunchAgent plists
//! (`~/Library/LaunchAgents/io.testlab.node.plist`), supporting `--dry-run` and full
//! cross-platform template unit tests.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use lab_core::xml::esc as xml_esc;
use lab_node_proto::process::{BoundedCommandError, run_bounded_command};

use crate::config::{WorkerConfig, write_atomic_file};

const SERVICE_CMD_MAX_BYTES: usize = 64 * 1024;

/// Default systemd service unit path on Linux.
pub const SYSTEMD_UNIT_PATH: &str = "/etc/systemd/system/lab-node.service";
/// Systemd path unit watching `<data_dir>/updates/apply.request` on Linux.
pub const SYSTEMD_UPDATER_PATH_UNIT: &str = "/etc/systemd/system/lab-node-updater.path";
/// Systemd oneshot root applier service unit on Linux.
pub const SYSTEMD_UPDATER_SERVICE_UNIT: &str = "/etc/systemd/system/lab-node-updater.service";
/// Optional companion systemd unit path for Docker `DOCKER-USER` rules on Linux.
pub const DOCKER_USER_UNIT_PATH: &str = "/etc/systemd/system/testlab-docker-user.service";
/// Directory holding auxiliary helper scripts on Linux KVM hosts.
pub const DOCKER_USER_HELPER_DIR: &str = "/usr/local/libexec/testlab";
/// Installed path of the `testlab-docker-user` helper script on Linux KVM hosts.
pub const DOCKER_USER_HELPER_PATH: &str = "/usr/local/libexec/testlab/testlab-docker-user";
/// Rollback backup path for the `testlab-docker-user` helper script.
pub const DOCKER_USER_HELPER_PREV_PATH: &str =
    "/usr/local/libexec/testlab/.testlab-docker-user.prev";
/// Embedded `deploy/libexec/testlab-docker-user` helper script so remote Linux KVM workers
/// work standalone via `lab-node service install --with-docker-user` without `deploy/install.sh`.
pub const DOCKER_USER_HELPER_SCRIPT: &str =
    include_str!("../../../deploy/libexec/testlab-docker-user");
/// LaunchAgent label on macOS.
pub const LAUNCHD_LABEL: &str = "io.testlab.node";
/// Standard Homebrew + system `PATH` embedded in the macOS LaunchAgent plist.
pub const MACOS_LAUNCHD_PATH: &str =
    "/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// Options for rendering the Linux systemd unit `lab-node.service`.
#[derive(Debug, Clone)]
pub struct SystemdUnitOptions {
    pub binary_path: PathBuf,
    pub config_path: PathBuf,
    pub data_dir: PathBuf,
    pub local_artifact_dir: Option<PathBuf>,
    pub user: String,
    pub group: String,
}

impl SystemdUnitOptions {
    /// Build systemd unit options from a loaded [`WorkerConfig`].
    pub fn from_config(binary_path: PathBuf, config_path: PathBuf, cfg: &WorkerConfig) -> Self {
        Self {
            binary_path,
            config_path,
            data_dir: cfg.data_dir.clone(),
            local_artifact_dir: cfg.local_artifact_dir.clone(),
            user: "lab-node".into(),
            group: "lab-node".into(),
        }
    }
}

/// Options for rendering the macOS LaunchAgent plist `io.testlab.node.plist`.
#[derive(Debug, Clone)]
pub struct LaunchAgentOptions {
    pub binary_path: PathBuf,
    pub config_path: PathBuf,
    pub home_dir: PathBuf,
}

/// Render a hardened systemd service unit for `lab-node` on Linux KVM hosts.
pub fn render_systemd_unit(opts: &SystemdUnitOptions) -> String {
    let read_write_paths = opts.data_dir.display().to_string();

    let read_only_line = opts
        .local_artifact_dir
        .as_ref()
        .map(|d| format!("ReadOnlyPaths={}\n", d.display()))
        .unwrap_or_default();

    format!(
        "\
# Managed by `lab-node service install`.
[Unit]
Description=Testlab worker node daemon (lab-node)
Wants=network-online.target
After=network-online.target libvirtd.service virtqemud.service docker.service testlab-docker-user.service
StartLimitIntervalSec=60s
StartLimitBurst=5

[Service]
Type=simple
User={user}
Group={group}
SupplementaryGroups=libvirt
ExecStart={bin} run --config {cfg}
Environment=RUST_LOG=info
Restart=on-failure
RestartSec=5s
TimeoutStopSec=30s
UMask=0022

# --- Hardening ---
NoNewPrivileges=yes
CapabilityBoundingSet=CAP_NET_ADMIN
AmbientCapabilities=CAP_NET_ADMIN
ProtectSystem=strict
ReadWritePaths={rw}
{ro}ProtectHome=read-only
PrivateTmp=yes
PrivateDevices=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectKernelLogs=yes
ProtectControlGroups=yes
ProtectClock=yes
ProtectHostname=yes
ProtectProc=invisible
RestrictSUIDSGID=yes
RestrictRealtime=yes
RestrictNamespaces=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
KeyringMode=private
RemoveIPC=yes
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK
SystemCallArchitectures=native
SystemCallFilter=@system-service
SystemCallErrorNumber=EPERM

[Install]
WantedBy=multi-user.target
",
        user = opts.user,
        group = opts.group,
        bin = opts.binary_path.display(),
        cfg = opts.config_path.display(),
        rw = read_write_paths,
        ro = read_only_line,
    )
}

/// Render the optional companion `testlab-docker-user.service` systemd unit for Linux hosts
/// that also run Docker so `virbr+` VM traffic is permitted through `DOCKER-USER`.
pub fn render_docker_user_unit() -> String {
    "\
# Managed by `lab-node service install`.
[Unit]
Description=Testlab: let libvirt VM traffic through Docker's DOCKER-USER chain
After=docker.service libvirtd.service virtqemud.service
PartOf=docker.service
ConditionPathExists=/usr/local/libexec/testlab/testlab-docker-user

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/local/libexec/testlab/testlab-docker-user

NoNewPrivileges=yes
CapabilityBoundingSet=CAP_NET_ADMIN CAP_NET_RAW
ProtectSystem=full
ProtectHome=yes
PrivateTmp=yes
ProtectKernelTunables=yes
ProtectKernelLogs=yes
ProtectControlGroups=yes
ProtectClock=yes
ProtectHostname=yes
RestrictNamespaces=yes
RestrictRealtime=yes
RestrictSUIDSGID=yes
LockPersonality=yes
SystemCallArchitectures=native

[Install]
WantedBy=docker.service
"
    .to_owned()
}

/// Render the Linux `lab-node-updater.path` unit that triggers the root applier when the
/// unprivileged `lab-node` worker writes `<data_dir>/updates/apply.request`.
pub fn render_systemd_updater_path(opts: &SystemdUnitOptions) -> String {
    let apply_request = opts.data_dir.join("updates").join("apply.request");
    format!(
        "\
# Managed by `lab-node service install`.
[Unit]
Description=Testlab worker node staged update watcher

[Path]
PathExists={req}
TriggerLimitBurst=5
TriggerLimitIntervalSec=300s

[Install]
WantedBy=multi-user.target
",
        req = apply_request.display(),
    )
}

/// Render the networkless root `lab-node-updater.service` oneshot applier unit on Linux.
pub fn render_systemd_updater_service(opts: &SystemdUnitOptions) -> String {
    let bin_dir = opts
        .binary_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("/usr/local/bin"));
    let updates_dir = opts.data_dir.join("updates");
    format!(
        "\
# Managed by `lab-node service install`.
[Unit]
Description=Testlab worker node staged update applier

[Service]
Type=oneshot
User=root
TimeoutStartSec=120s
ExecStart={bin} apply-staged-update --config {cfg}
RestrictAddressFamilies=AF_UNIX
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
ReadWritePaths={bin_dir} {helper_dir} {updates_dir}
",
        bin = opts.binary_path.display(),
        cfg = opts.config_path.display(),
        bin_dir = bin_dir.display(),
        helper_dir = DOCKER_USER_HELPER_DIR,
        updates_dir = updates_dir.display(),
    )
}

/// Atomically install the embedded `testlab-docker-user` helper script at `dest` with mode `0755`.
pub fn write_docker_user_helper(dest: &Path) -> anyhow::Result<()> {
    write_atomic_file(dest, DOCKER_USER_HELPER_SCRIPT.as_bytes(), 0o755)
}

/// Atomically refresh `helper_path` to match the embedded `testlab-docker-user` script if changed,
/// backing up the prior file to `prev_path` (mode `0755`) for rollback.
///
/// Returns `Ok(true)` if the helper was updated (or would be updated in `dry_run`), or `Ok(false)`
/// if it already matches the embedded script.
pub fn refresh_helpers(
    helper_path: &Path,
    prev_path: &Path,
    dry_run: bool,
    out: &mut dyn Write,
) -> anyhow::Result<bool> {
    let expected = DOCKER_USER_HELPER_SCRIPT.as_bytes();
    let existing = match std::fs::read(helper_path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(e)
                .with_context(|| format!("failed to read helper {}", helper_path.display()));
        }
    };
    if existing.as_deref() == Some(expected) {
        writeln!(
            out,
            "Helper {} is already up to date.",
            helper_path.display()
        )?;
        return Ok(false);
    }
    if dry_run {
        if existing.is_some() {
            writeln!(
                out,
                "# Would back up {} to {} (0755)",
                helper_path.display(),
                prev_path.display()
            )?;
        }
        writeln!(out, "# Would update {} (0755)", helper_path.display())?;
        return Ok(true);
    }
    if let Some(old_bytes) = existing {
        write_atomic_file(prev_path, &old_bytes, 0o755)?;
    }
    write_docker_user_helper(helper_path)?;
    writeln!(out, "Refreshed helper {}", helper_path.display())?;
    Ok(true)
}

/// Execute `lab-node service refresh-helpers` against the default Linux helper path.
pub fn run_refresh_helpers(dry_run: bool, out: &mut dyn Write) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let _ = dry_run;
        writeln!(out, "No platform helper scripts to refresh on macOS.")?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = refresh_helpers(
            Path::new(DOCKER_USER_HELPER_PATH),
            Path::new(DOCKER_USER_HELPER_PREV_PATH),
            dry_run,
            out,
        )?;
        Ok(())
    }
}

/// Evaluate whether a macOS `lab-node` executable path is eligible for remote self-updates:
/// its parent directory must be writable by the current user and the binary must not reside under
/// Homebrew prefixes (`/opt/homebrew` or `/usr/local/Cellar`).
pub fn is_macos_path_remote_updatable(exe_path: &Path) -> Result<(), String> {
    let check_prefix = |p: &Path| -> Result<(), String> {
        if p.starts_with("/opt/homebrew") || p.starts_with("/usr/local/Cellar") {
            return Err(format!(
                "{} is managed by Homebrew (update via `brew upgrade` or reinstall to ~/.local/share/lab-node/bin)",
                p.display()
            ));
        }
        Ok(())
    };
    check_prefix(exe_path)?;
    if let Ok(canon) = std::fs::canonicalize(exe_path) {
        check_prefix(&canon)?;
    }
    let parent = exe_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| format!("executable {} has no parent directory", exe_path.display()))?;
    if !parent.is_dir() {
        return Err(format!(
            "executable directory {} does not exist",
            parent.display()
        ));
    }
    #[cfg(unix)]
    {
        if rustix::fs::access(
            parent,
            rustix::fs::Access::WRITE_OK | rustix::fs::Access::EXEC_OK,
        )
        .is_err()
        {
            return Err(format!(
                "executable directory {} is not writable by current user",
                parent.display()
            ));
        }
    }
    Ok(())
}

/// Query whether Linux `lab-node-updater.path` is currently active via `systemctl is-active`.
pub async fn is_linux_updater_path_active() -> bool {
    match run_bounded_command(
        "systemctl",
        &["--no-ask-password", "is-active", "lab-node-updater.path"],
        None,
        SERVICE_CMD_MAX_BYTES,
        SERVICE_CMD_MAX_BYTES,
        SERVICE_QUERY_TIMEOUT,
    )
    .await
    {
        Ok(out) => out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "active",
        Err(_) => false,
    }
}

/// Probe whether this worker is currently capable of executing controller-orchestrated remote
/// updates (`NodeCapabilities.remote_update`).
pub async fn probe_remote_update_capable(auto_update: bool) -> bool {
    if !auto_update {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        std::env::current_exe()
            .ok()
            .is_some_and(|p| is_macos_path_remote_updatable(&p).is_ok())
    }
    #[cfg(not(target_os = "macos"))]
    {
        is_linux_updater_path_active().await
    }
}

/// Resolve the macOS LaunchAgent plist path under `$HOME`.
pub fn launchd_plist_path(home_dir: &Path) -> PathBuf {
    home_dir
        .join("Library/LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist"))
}

/// Render the macOS LaunchAgent plist (`~/Library/LaunchAgents/io.testlab.node.plist`) with
/// resolved `$HOME` and Homebrew `PATH`.
pub fn render_launchd_plist(opts: &LaunchAgentOptions) -> String {
    let bin = xml_esc(&opts.binary_path.display().to_string());
    let cfg = xml_esc(&opts.config_path.display().to_string());
    let home = xml_esc(&opts.home_dir.display().to_string());
    let stdout_log = xml_esc(
        &opts
            .home_dir
            .join("Library/Logs/lab-node.stdout.log")
            .display()
            .to_string(),
    );
    let stderr_log = xml_esc(
        &opts
            .home_dir
            .join("Library/Logs/lab-node.stderr.log")
            .display()
            .to_string(),
    );
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LAUNCHD_LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{bin}</string>
    <string>run</string>
    <string>--config</string>
    <string>{cfg}</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>HOME</key>
    <string>{home}</string>
    <key>PATH</key>
    <string>{MACOS_LAUNCHD_PATH}</string>
    <key>RUST_LOG</key>
    <string>info</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>StandardOutPath</key>
  <string>{stdout_log}</string>
  <key>StandardErrorPath</key>
  <string>{stderr_log}</string>
</dict>
</plist>
"#
    )
}

/// Install the platform OS service (`lab-node.service` on Linux, LaunchAgent plist on macOS).
pub async fn install_service(
    config_path: &Path,
    cfg: &WorkerConfig,
    dry_run: bool,
    with_docker_user: bool,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let bin = std::env::current_exe().context("failed to resolve current lab-node executable")?;

    #[cfg(target_os = "macos")]
    {
        let _ = with_docker_user;
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| anyhow::anyhow!("HOME environment variable is not set"))?;
        let plist_path = launchd_plist_path(&home);
        let rendered = render_launchd_plist(&LaunchAgentOptions {
            binary_path: bin,
            config_path: config_path.to_path_buf(),
            home_dir: home,
        });
        if dry_run {
            writeln!(out, "# Would write {}", plist_path.display())?;
            write!(out, "{rendered}")?;
            return Ok(());
        }
        write_atomic_file(&plist_path, rendered.as_bytes(), 0o644)?;
        let uid = rustix::process::getuid().as_raw();
        let domain = format!("gui/{uid}");
        let plist_str = plist_path.to_string_lossy().into_owned();
        let _ = run_service_cmd("launchctl", &["bootout", &domain, &plist_str]).await;
        run_service_cmd("launchctl", &["bootstrap", &domain, &plist_str]).await?;
        let target = format!("{domain}/{LAUNCHD_LABEL}");
        run_service_cmd("launchctl", &["kickstart", "-k", &target]).await?;
        writeln!(
            out,
            "Installed and started LaunchAgent {}",
            plist_path.display()
        )?;
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    {
        let opts = SystemdUnitOptions::from_config(bin, config_path.to_path_buf(), cfg);
        let unit = render_systemd_unit(&opts);
        let updater_path_unit = render_systemd_updater_path(&opts);
        let updater_service_unit = render_systemd_updater_service(&opts);
        let install_docker_unit = with_docker_user || which::which("docker").is_ok();
        let docker_unit = install_docker_unit.then(render_docker_user_unit);

        if dry_run {
            writeln!(
                out,
                "# Would ensure system user/group {}:{} and ownership on {} and {}",
                opts.user,
                opts.group,
                cfg.data_dir.display(),
                cfg.token_file.display()
            )?;
            writeln!(out, "# Would write {SYSTEMD_UNIT_PATH}")?;
            write!(out, "{unit}")?;
            writeln!(out, "\n# Would write {SYSTEMD_UPDATER_PATH_UNIT}")?;
            write!(out, "{updater_path_unit}")?;
            writeln!(out, "\n# Would write {SYSTEMD_UPDATER_SERVICE_UNIT}")?;
            write!(out, "{updater_service_unit}")?;
            if let Some(du) = docker_unit {
                writeln!(out, "\n# Would write {DOCKER_USER_HELPER_PATH} (0755)")?;
                writeln!(out, "\n# Would write {DOCKER_USER_UNIT_PATH}")?;
                write!(out, "{du}")?;
                writeln!(
                    out,
                    "# Would run: systemctl enable --now testlab-docker-user.service"
                )?;
            }
            writeln!(
                out,
                "# Would run: systemctl enable --now lab-node-updater.path"
            )?;
            writeln!(
                out,
                "# Would run: systemctl enable lab-node.service && systemctl restart lab-node.service"
            )?;
            return Ok(());
        }

        ensure_linux_service_ownership(config_path, cfg, &opts.user, &opts.group).await?;
        tokio::fs::create_dir_all(DOCKER_USER_HELPER_DIR)
            .await
            .with_context(|| format!("failed to create {DOCKER_USER_HELPER_DIR}"))?;

        write_atomic_file(Path::new(SYSTEMD_UNIT_PATH), unit.as_bytes(), 0o644)?;
        write_atomic_file(
            Path::new(SYSTEMD_UPDATER_PATH_UNIT),
            updater_path_unit.as_bytes(),
            0o644,
        )?;
        write_atomic_file(
            Path::new(SYSTEMD_UPDATER_SERVICE_UNIT),
            updater_service_unit.as_bytes(),
            0o644,
        )?;
        if let Some(du) = &docker_unit {
            write_docker_user_helper(Path::new(DOCKER_USER_HELPER_PATH))?;
            write_atomic_file(Path::new(DOCKER_USER_UNIT_PATH), du.as_bytes(), 0o644)?;
        }
        run_service_cmd("systemctl", &["--no-ask-password", "daemon-reload"]).await?;
        if docker_unit.is_some() {
            run_service_cmd(
                "systemctl",
                &["--no-ask-password", "enable", "testlab-docker-user.service"],
            )
            .await?;
            let _ = run_service_cmd(
                "systemctl",
                &["--no-ask-password", "start", "testlab-docker-user.service"],
            )
            .await;
        }
        run_service_cmd(
            "systemctl",
            &[
                "--no-ask-password",
                "enable",
                "--now",
                "lab-node-updater.path",
            ],
        )
        .await?;
        run_service_cmd(
            "systemctl",
            &["--no-ask-password", "enable", "lab-node.service"],
        )
        .await?;
        run_service_cmd(
            "systemctl",
            &["--no-ask-password", "restart", "lab-node.service"],
        )
        .await?;
        writeln!(out, "Installed and started {SYSTEMD_UNIT_PATH}")?;
        Ok(())
    }
}

/// Uninstall the platform OS service without touching any VMs or `data_dir`.
pub async fn uninstall_service(dry_run: bool, out: &mut dyn Write) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| anyhow::anyhow!("HOME environment variable is not set"))?;
        let plist_path = launchd_plist_path(&home);
        if dry_run {
            writeln!(out, "# Would bootout and remove {}", plist_path.display())?;
            return Ok(());
        }
        let uid = rustix::process::getuid().as_raw();
        let domain = format!("gui/{uid}");
        let plist_str = plist_path.to_string_lossy().into_owned();
        let _ = run_service_cmd("launchctl", &["bootout", &domain, &plist_str]).await;
        if std::fs::symlink_metadata(&plist_path).is_ok() {
            std::fs::remove_file(&plist_path)
                .with_context(|| format!("failed to remove {}", plist_path.display()))?;
        }
        writeln!(out, "Removed LaunchAgent {}", plist_path.display())?;
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    {
        if dry_run {
            writeln!(
                out,
                "# Would disable/stop lab-node.service and lab-node-updater.path and remove {SYSTEMD_UNIT_PATH}, {SYSTEMD_UPDATER_PATH_UNIT}, {SYSTEMD_UPDATER_SERVICE_UNIT}"
            )?;
            return Ok(());
        }
        let _ = run_service_cmd("systemctl", &["disable", "--now", "lab-node-updater.path"]).await;
        let _ = run_service_cmd("systemctl", &["disable", "--now", "lab-node.service"]).await;
        for unit_str in [
            SYSTEMD_UNIT_PATH,
            SYSTEMD_UPDATER_PATH_UNIT,
            SYSTEMD_UPDATER_SERVICE_UNIT,
        ] {
            let unit = Path::new(unit_str);
            if std::fs::symlink_metadata(unit).is_ok() {
                std::fs::remove_file(unit)
                    .with_context(|| format!("failed to remove {}", unit.display()))?;
            }
        }
        let docker_unit = Path::new(DOCKER_USER_UNIT_PATH);
        if std::fs::symlink_metadata(docker_unit).is_ok() {
            let _ = run_service_cmd("systemctl", &["disable", "testlab-docker-user.service"]).await;
            std::fs::remove_file(docker_unit)
                .with_context(|| format!("failed to remove {}", docker_unit.display()))?;
        }
        let _ = run_service_cmd("systemctl", &["daemon-reload"]).await;
        writeln!(out, "Removed {SYSTEMD_UNIT_PATH}")?;
        Ok(())
    }
}

/// Restart the platform OS service.
pub async fn restart_service(dry_run: bool, out: &mut dyn Write) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let uid = rustix::process::getuid().as_raw();
        let target = format!("gui/{uid}/{LAUNCHD_LABEL}");
        if dry_run {
            writeln!(out, "# Would run: launchctl kickstart -k {target}")?;
            return Ok(());
        }
        run_service_cmd("launchctl", &["kickstart", "-k", &target]).await?;
        writeln!(out, "Restarted LaunchAgent {LAUNCHD_LABEL}")?;
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    {
        if dry_run {
            writeln!(out, "# Would run: systemctl restart lab-node.service")?;
            return Ok(());
        }
        run_service_cmd("systemctl", &["restart", "lab-node.service"]).await?;
        writeln!(out, "Restarted lab-node.service")?;
        Ok(())
    }
}

const SERVICE_CMD_TIMEOUT: Duration = Duration::from_secs(15);
const SERVICE_QUERY_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(not(target_os = "macos"))]
async fn ensure_linux_service_ownership(
    config_path: &Path,
    cfg: &WorkerConfig,
    user: &str,
    group: &str,
) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        if !rustix::process::geteuid().is_root() {
            return Ok(());
        }
        // Ensure the system service user exists before starting `User=lab-node`.
        let user_exists = run_service_cmd("id", &["-u", user]).await.is_ok();
        if !user_exists {
            run_service_cmd(
                "useradd",
                &[
                    "--system",
                    "--no-create-home",
                    "--shell",
                    "/usr/sbin/nologin",
                    "--user-group",
                    user,
                ],
            )
            .await
            .with_context(|| {
                format!("failed to create system user `{user}` for lab-node.service")
            })?;
        }

        let owner_spec = format!("{user}:{group}");
        tokio::fs::create_dir_all(&cfg.data_dir)
            .await
            .with_context(|| format!("failed to create data_dir {}", cfg.data_dir.display()))?;
        let data_dir_str = cfg.data_dir.to_string_lossy().into_owned();
        run_service_cmd("chown", &[&owner_spec, &data_dir_str]).await?;
        let updates_dir = cfg.data_dir.join("updates");
        tokio::fs::create_dir_all(&updates_dir)
            .await
            .with_context(|| format!("failed to create updates dir {}", updates_dir.display()))?;
        let updates_dir_str = updates_dir.to_string_lossy().into_owned();
        run_service_cmd("chown", &[&owner_spec, &updates_dir_str]).await?;

        if std::fs::symlink_metadata(&cfg.token_file).is_ok() {
            use std::os::unix::fs::PermissionsExt as _;
            let token_str = cfg.token_file.to_string_lossy().into_owned();
            run_service_cmd("chown", &[&owner_spec, &token_str]).await?;
            std::fs::set_permissions(&cfg.token_file, std::fs::Permissions::from_mode(0o600))
                .with_context(|| {
                    format!("failed to preserve 0600 on {}", cfg.token_file.display())
                })?;
        }
        if let Some(cf_secret) = &cfg.cf_client_secret_file
            && std::fs::symlink_metadata(cf_secret).is_ok()
        {
            let secret_str = cf_secret.to_string_lossy().into_owned();
            if let Err(e) = run_service_cmd("chown", &[&owner_spec, &secret_str]).await {
                tracing::warn!(
                    path = %cf_secret.display(),
                    error = %e,
                    "couldn't chown cf_client_secret_file to service user"
                );
            }
        }
        let _ = config_path;
    }
    #[cfg(not(unix))]
    {
        let _ = (config_path, cfg, user, group);
    }
    Ok(())
}

/// Query a short human-readable OS service state string for `lab-node status`.
pub async fn query_service_state() -> String {
    #[cfg(target_os = "macos")]
    {
        let uid = rustix::process::getuid().as_raw();
        let target = format!("gui/{uid}/{LAUNCHD_LABEL}");
        match run_bounded_command(
            "launchctl",
            &["print", &target],
            None,
            SERVICE_CMD_MAX_BYTES,
            SERVICE_CMD_MAX_BYTES,
            SERVICE_QUERY_TIMEOUT,
        )
        .await
        {
            Ok(out) if out.status.success() => "loaded (launchd)".into(),
            Ok(_) => "not loaded".into(),
            Err(BoundedCommandError::Timeout(_)) => "unknown (launchctl timed out)".into(),
            Err(_) => "unknown (launchctl unavailable)".into(),
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        match run_bounded_command(
            "systemctl",
            &["--no-ask-password", "is-active", "lab-node.service"],
            None,
            SERVICE_CMD_MAX_BYTES,
            SERVICE_CMD_MAX_BYTES,
            SERVICE_QUERY_TIMEOUT,
        )
        .await
        {
            Ok(out) => {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                if s.is_empty() { "inactive".into() } else { s }
            }
            Err(BoundedCommandError::Timeout(_)) => "unknown (systemctl timed out)".into(),
            Err(_) => "unknown (systemctl unavailable)".into(),
        }
    }
}

async fn run_service_cmd(program: &str, args: &[&str]) -> anyhow::Result<()> {
    let out = run_bounded_command(
        program,
        args,
        None,
        SERVICE_CMD_MAX_BYTES,
        SERVICE_CMD_MAX_BYTES,
        SERVICE_CMD_TIMEOUT,
    )
    .await
    .map_err(|e| match e {
        BoundedCommandError::Timeout(d) => anyhow::anyhow!(
            "`{program} {}` timed out after {}s",
            args.join(" "),
            d.as_secs()
        ),
        BoundedCommandError::Spawn(err) | BoundedCommandError::Io(err) => {
            anyhow::anyhow!("failed to run `{program} {}`: {err}", args.join(" "))
        }
    })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "`{program} {}` exited with {}: {}",
            args.join(" "),
            out.status,
            stderr.trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_hardened_systemd_unit_with_required_directives() {
        let unit = render_systemd_unit(&SystemdUnitOptions {
            binary_path: PathBuf::from("/usr/local/bin/lab-node"),
            config_path: PathBuf::from("/etc/lab-node/config.toml"),
            data_dir: PathBuf::from("/var/lib/lab-node"),
            local_artifact_dir: Some(PathBuf::from("/var/lib/testlab/goldens")),
            user: "lab-node".into(),
            group: "lab-node".into(),
        });

        assert!(unit.contains("SupplementaryGroups=libvirt"));
        assert!(unit.contains("CapabilityBoundingSet=CAP_NET_ADMIN"));
        assert!(unit.contains("AmbientCapabilities=CAP_NET_ADMIN"));
        assert!(unit.contains("ProtectSystem=strict"));
        assert!(unit.contains("ReadWritePaths=/var/lib/lab-node"));
        assert!(unit.contains("ReadOnlyPaths=/var/lib/testlab/goldens"));
        assert!(
            unit.contains(
                "ExecStart=/usr/local/bin/lab-node run --config /etc/lab-node/config.toml"
            )
        );
        assert!(unit.contains("NoNewPrivileges=yes"));
        assert!(unit.contains("WantedBy=multi-user.target"));

        let docker_unit = render_docker_user_unit();
        assert!(docker_unit.contains("PartOf=docker.service"));
        assert!(docker_unit.contains("CapabilityBoundingSet=CAP_NET_ADMIN CAP_NET_RAW"));
    }

    #[test]
    fn renders_macos_launchagent_plist_with_resolved_home_and_homebrew_path() {
        let plist = render_launchd_plist(&LaunchAgentOptions {
            binary_path: PathBuf::from("/opt/homebrew/bin/lab-node"),
            config_path: PathBuf::from("/Users/alice/.config/lab-node/config.toml"),
            home_dir: PathBuf::from("/Users/alice"),
        });

        assert!(plist.contains("<string>io.testlab.node</string>"));
        assert!(plist.contains("<string>/opt/homebrew/bin/lab-node</string>"));
        assert!(plist.contains("<string>/Users/alice/.config/lab-node/config.toml</string>"));
        assert!(plist.contains("<key>HOME</key>\n    <string>/Users/alice</string>"));
        assert!(plist.contains("/opt/homebrew/bin:/opt/homebrew/sbin:"));
        assert!(plist.contains("/Users/alice/Library/Logs/lab-node.stdout.log"));
        assert_eq!(
            launchd_plist_path(Path::new("/Users/alice")),
            PathBuf::from("/Users/alice/Library/LaunchAgents/io.testlab.node.plist")
        );
    }

    #[test]
    fn embeds_and_writes_docker_user_helper_atomically_as_0755() {
        assert!(DOCKER_USER_HELPER_SCRIPT.starts_with("#!/usr/bin/env bash"));
        assert!(DOCKER_USER_HELPER_SCRIPT.contains("DOCKER-USER"));
        assert!(DOCKER_USER_HELPER_SCRIPT.contains("virbr+"));

        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("libexec/testlab/testlab-docker-user");
        write_docker_user_helper(&dest).unwrap();

        assert_eq!(
            std::fs::read_to_string(&dest).unwrap(),
            DOCKER_USER_HELPER_SCRIPT
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn install_service_dry_run_with_docker_user_lists_helper_and_unit() {
        let cfg = WorkerConfig::default();
        let mut out = Vec::new();
        install_service(
            Path::new("/etc/lab-node/config.toml"),
            &cfg,
            true,
            true,
            &mut out,
        )
        .await
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("lab-node:lab-node"), "{text}");
        assert!(text.contains(DOCKER_USER_HELPER_PATH), "{text}");
        assert!(text.contains(DOCKER_USER_UNIT_PATH), "{text}");
        assert!(text.contains("testlab-docker-user.service"), "{text}");
        assert!(text.contains(SYSTEMD_UNIT_PATH), "{text}");
        assert!(text.contains(SYSTEMD_UPDATER_PATH_UNIT), "{text}");
        assert!(text.contains(SYSTEMD_UPDATER_SERVICE_UNIT), "{text}");
        assert!(text.contains("lab-node-updater.path"), "{text}");
    }

    #[test]
    fn renders_systemd_updater_path_and_service_units() {
        let opts = SystemdUnitOptions {
            binary_path: PathBuf::from("/usr/local/bin/lab-node"),
            config_path: PathBuf::from("/etc/lab-node/config.toml"),
            data_dir: PathBuf::from("/var/lib/lab-node"),
            local_artifact_dir: None,
            user: "lab-node".into(),
            group: "lab-node".into(),
        };

        let path_unit = render_systemd_updater_path(&opts);
        assert!(path_unit.contains("PathExists=/var/lib/lab-node/updates/apply.request"));
        assert!(path_unit.contains("TriggerLimitBurst=5"));
        assert!(path_unit.contains("TriggerLimitIntervalSec=300s"));
        assert!(path_unit.contains("WantedBy=multi-user.target"));

        let svc_unit = render_systemd_updater_service(&opts);
        assert!(svc_unit.contains("Type=oneshot"));
        assert!(svc_unit.contains("User=root"));
        assert!(svc_unit.contains("TimeoutStartSec=120s"));
        assert!(
            svc_unit.contains(
                "ExecStart=/usr/local/bin/lab-node apply-staged-update --config /etc/lab-node/config.toml"
            )
        );
        assert!(svc_unit.contains("RestrictAddressFamilies=AF_UNIX"));
        assert!(svc_unit.contains("ProtectSystem=strict"));
        assert!(svc_unit.contains("ProtectHome=yes"));
        assert!(svc_unit.contains("PrivateTmp=yes"));
        assert!(svc_unit.contains(
            "ReadWritePaths=/usr/local/bin /usr/local/libexec/testlab /var/lib/lab-node/updates"
        ));
    }

    #[test]
    fn refresh_helpers_backs_up_changed_helper_and_skips_identical() {
        let tmp = tempfile::tempdir().unwrap();
        let helper = tmp.path().join("testlab-docker-user");
        let prev = tmp.path().join(".testlab-docker-user.prev");

        std::fs::write(&helper, "#!/usr/bin/env bash\n# old version\n").unwrap();
        let mut out = Vec::new();
        assert!(refresh_helpers(&helper, &prev, false, &mut out).unwrap());
        assert_eq!(
            std::fs::read_to_string(&helper).unwrap(),
            DOCKER_USER_HELPER_SCRIPT
        );
        assert_eq!(
            std::fs::read_to_string(&prev).unwrap(),
            "#!/usr/bin/env bash\n# old version\n"
        );

        // Second run with identical contents must be a no-op and preserve `.prev`.
        out.clear();
        assert!(!refresh_helpers(&helper, &prev, false, &mut out).unwrap());
        assert_eq!(
            std::fs::read_to_string(&prev).unwrap(),
            "#!/usr/bin/env bash\n# old version\n"
        );
    }

    #[test]
    fn macos_remote_updatable_rejects_homebrew_and_accepts_writable_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let writable_bin = tmp.path().join("lab-node");
        std::fs::write(&writable_bin, b"bin").unwrap();
        assert!(is_macos_path_remote_updatable(&writable_bin).is_ok());

        let hb = Path::new("/opt/homebrew/bin/lab-node");
        assert!(
            is_macos_path_remote_updatable(hb)
                .unwrap_err()
                .contains("Homebrew")
        );
        let cellar = Path::new("/usr/local/Cellar/lab-node/0.1.0/bin/lab-node");
        assert!(
            is_macos_path_remote_updatable(cellar)
                .unwrap_err()
                .contains("Homebrew")
        );
    }
}
