//! OS service management (`lab-node service install|uninstall|restart`).
//!
//! Renders hardened Linux systemd unit files (`lab-node.service` + optional
//! `testlab-docker-user.service`) and macOS LaunchAgent plists
//! (`~/Library/LaunchAgents/io.testlab.node.plist`), supporting `--dry-run` and full
//! cross-platform template unit tests.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, bail};
use lab_core::xml::esc as xml_esc;

use crate::config::{WorkerConfig, write_atomic_file};

/// Default systemd service unit path on Linux.
pub const SYSTEMD_UNIT_PATH: &str = "/etc/systemd/system/lab-node.service";
/// Optional companion systemd unit path for Docker `DOCKER-USER` rules on Linux.
pub const DOCKER_USER_UNIT_PATH: &str = "/etc/systemd/system/testlab-docker-user.service";
/// Installed path of the `testlab-docker-user` helper script on Linux KVM hosts.
pub const DOCKER_USER_HELPER_PATH: &str = "/usr/local/libexec/testlab/testlab-docker-user";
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
    let mut rw_paths = vec![opts.data_dir.display().to_string()];
    if let Some(cfg_dir) = opts.config_path.parent()
        && !cfg_dir.as_os_str().is_empty()
    {
        let _ = cfg_dir; // config is read-only at runtime; data_dir is the sole ReadWritePaths
    }
    rw_paths.sort();
    rw_paths.dedup();
    let read_write_paths = rw_paths.join(" ");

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

/// Atomically install the embedded `testlab-docker-user` helper script at `dest` with mode `0755`.
pub fn write_docker_user_helper(dest: &Path) -> anyhow::Result<()> {
    write_atomic_file(dest, DOCKER_USER_HELPER_SCRIPT.as_bytes(), 0o755)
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
                "# Would run: systemctl enable lab-node.service && systemctl restart lab-node.service"
            )?;
            return Ok(());
        }

        ensure_linux_service_ownership(config_path, cfg, &opts.user, &opts.group).await?;

        write_atomic_file(Path::new(SYSTEMD_UNIT_PATH), unit.as_bytes(), 0o644)?;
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
        if plist_path.exists() {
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
                "# Would disable/stop lab-node.service and remove {SYSTEMD_UNIT_PATH}"
            )?;
            return Ok(());
        }
        let _ = run_service_cmd("systemctl", &["disable", "--now", "lab-node.service"]).await;
        let unit = Path::new(SYSTEMD_UNIT_PATH);
        if unit.exists() {
            std::fs::remove_file(unit)
                .with_context(|| format!("failed to remove {}", unit.display()))?;
        }
        let docker_unit = Path::new(DOCKER_USER_UNIT_PATH);
        if docker_unit.exists() {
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
        let mut cmd = tokio::process::Command::new("launchctl");
        cmd.args(["print", &target])
            .stdin(Stdio::null())
            .kill_on_drop(true);
        match tokio::time::timeout(SERVICE_QUERY_TIMEOUT, cmd.output()).await {
            Ok(Ok(out)) if out.status.success() => "loaded (launchd)".into(),
            Ok(Ok(_)) => "not loaded".into(),
            Ok(Err(_)) => "unknown (launchctl unavailable)".into(),
            Err(_) => "unknown (launchctl timed out)".into(),
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let mut cmd = tokio::process::Command::new("systemctl");
        cmd.args(["--no-ask-password", "is-active", "lab-node.service"])
            .stdin(Stdio::null())
            .kill_on_drop(true);
        match tokio::time::timeout(SERVICE_QUERY_TIMEOUT, cmd.output()).await {
            Ok(Ok(out)) => {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                if s.is_empty() { "inactive".into() } else { s }
            }
            Ok(Err(_)) => "unknown (systemctl unavailable)".into(),
            Err(_) => "unknown (systemctl timed out)".into(),
        }
    }
}

async fn run_service_cmd(program: &str, args: &[&str]) -> anyhow::Result<()> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args).stdin(Stdio::null()).kill_on_drop(true);
    let out = tokio::time::timeout(SERVICE_CMD_TIMEOUT, cmd.output())
        .await
        .with_context(|| {
            format!(
                "`{program} {}` timed out after {}s",
                args.join(" "),
                SERVICE_CMD_TIMEOUT.as_secs()
            )
        })?
        .with_context(|| format!("failed to run `{program} {}`", args.join(" ")))?;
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
    }
}
