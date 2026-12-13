//! Clap CLI definitions and command dispatcher for `lab-node`.

use std::io::{BufRead, IsTerminal as _, Write};
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use tokio_util::sync::CancellationToken;

use crate::config::{WorkerConfig, default_config_path, default_data_dir, default_token_path};
use crate::{applier, doctor, join, leave, run, service, status, upgrade};

/// Unified Testlab compute worker node daemon and management CLI.
#[derive(Debug, Parser)]
#[command(name = "lab-node", version, about)]
pub struct Cli {
    /// Path to `lab-node` TOML configuration file.
    #[arg(long, short, global = true, env = "LAB_NODE_CONFIG")]
    pub config: Option<PathBuf>,

    /// Path to custom PEM CA certificate bundle trusted for controller HTTPS/WSS.
    #[arg(long, global = true, env = "LAB_NODE_CA_CERT")]
    pub ca_cert: Option<PathBuf>,

    /// Explicitly allow plaintext `http://`/`ws://` to non-loopback hosts.
    #[arg(long, global = true)]
    pub insecure_http: bool,

    /// Explicit storage origin opt-in (e.g. `http://10.0.0.5:9000`) for LAN object stores.
    #[arg(long, global = true, env = "LAB_NODE_ALLOW_STORAGE_ORIGIN")]
    pub allow_storage_origin: Option<String>,

    /// Read-only local artifact directory for co-located `LocalFS` fast-path cloning.
    #[arg(long, global = true, env = "LAB_NODE_LOCAL_ARTIFACT_DIR")]
    pub local_artifact_dir: Option<PathBuf>,

    /// Node data directory for VM disks, cached images (`cache/sha256/`), and transfer staging.
    #[arg(long, global = true, env = "LAB_NODE_DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    /// Host RAM reserve floor in MiB.
    #[arg(long, global = true, env = "LAB_NODE_MEMORY_RESERVE_MIB")]
    pub memory_reserve_mib: Option<u64>,

    /// Optional maximum concurrent running VMs allowed on this node.
    #[arg(long, global = true, env = "LAB_NODE_MAX_VMS")]
    pub max_vms: Option<u32>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the outbound worker node daemon connected to `labd`.
    Run,
    /// Enroll this host into a `labd` controller using a one-time join token.
    Join(JoinArgs),
    /// Run role-scoped KVM (Linux) or Tart (macOS) host readiness checks.
    Doctor(DoctorArgs),
    /// Display node configuration, OS service state, and live controller connectivity.
    Status,
    /// Install, uninstall, or restart the OS service unit (systemd / LaunchAgent).
    Service(ServiceArgs),
    /// Deregister and remove the local service and config without touching VMs.
    Leave(LeaveArgs),
    /// Cryptographically verify (minisign + semver) and atomically upgrade `lab-node`.
    Upgrade(UpgradeArgs),
    /// Internal: verify and apply, commit, or roll back a staged worker update.
    #[command(name = "apply-staged-update", hide = true)]
    ApplyStagedUpdate(ApplyStagedUpdateArgs),
}

#[derive(Debug, Args)]
pub struct JoinArgs {
    /// Controller URL (e.g. `https://testlab.example.com` or `http://127.0.0.1:7610`).
    pub server_url: String,

    /// One-time join token (`labjoin_...`). Prefer `--token-stdin` or `LAB_JOIN_TOKEN` env.
    #[arg(long, conflicts_with = "token_stdin")]
    pub token: Option<String>,

    /// Read the one-time join token from standard input.
    #[arg(long)]
    pub token_stdin: bool,

    /// Human-friendly display name for this node.
    #[arg(long)]
    pub name: Option<String>,

    /// Where to write the persistent `0600` node token file.
    #[arg(long)]
    pub token_file: Option<PathBuf>,

    /// Optional Cloudflare Access Service Token Client ID.
    #[arg(long)]
    pub cf_client_id: Option<String>,

    /// Optional path to a `0600` file containing the Cloudflare Access Service Token Secret.
    #[arg(long)]
    pub cf_client_secret_file: Option<PathBuf>,

    /// Skip preflight `lab-node doctor` checks before enrolling.
    #[arg(long)]
    pub skip_doctor: bool,

    /// Do not install or start the OS service after enrolling.
    #[arg(long)]
    pub no_service: bool,
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Emit machine-readable JSON array of check results.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct ServiceArgs {
    #[command(subcommand)]
    pub action: ServiceAction,
}

#[derive(Debug, Subcommand)]
pub enum ServiceAction {
    /// Render and install the hardened OS service unit and start it.
    Install {
        /// Print rendered service files without writing to disk or calling systemctl/launchctl.
        #[arg(long)]
        dry_run: bool,
        /// Force-install companion `testlab-docker-user.service` on Linux.
        #[arg(long)]
        with_docker_user: bool,
    },
    /// Stop, disable, and remove the OS service unit without touching VMs.
    Uninstall {
        /// Print actions without modifying the system.
        #[arg(long)]
        dry_run: bool,
    },
    /// Restart the OS service unit.
    Restart {
        /// Print actions without calling systemctl/launchctl.
        #[arg(long)]
        dry_run: bool,
    },
    /// Atomically refresh embedded platform helper scripts (e.g. `testlab-docker-user`).
    #[command(name = "refresh-helpers")]
    RefreshHelpers {
        /// Print actions without modifying helper scripts on disk.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Args)]
pub struct LeaveArgs {
    /// Skip OS service removal.
    #[arg(long)]
    pub no_service: bool,
    /// Print actions without removing any files or services.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct UpgradeArgs {
    /// Target release semver version (e.g. `0.2.0` or `v0.2.0`).
    #[arg(long = "version", alias = "to")]
    pub target_version: String,

    /// Controller base URL override (defaults to `server_url` from `config.toml`).
    #[arg(long, env = "LAB_NODE_SERVER_URL")]
    pub server_url: Option<String>,

    /// Explicitly allow installing a version older than the current binary.
    #[arg(long)]
    pub allow_downgrade: bool,

    /// Validate version policy and print controller release URLs without downloading or swapping.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct ApplyStagedUpdateArgs {
    /// Detached macOS LaunchAgent watchdog mode (`setsid` + `launchctl kickstart -k`).
    #[arg(long)]
    pub launchd: bool,

    /// Explicit action (`apply`, `commit`, or `rollback`).
    #[arg(long, value_parser = ["apply", "commit", "rollback"])]
    pub action: Option<String>,
}

impl Cli {
    fn apply_overrides(&self, cfg: &mut WorkerConfig) {
        if let Some(ca) = &self.ca_cert {
            cfg.ca_cert = Some(ca.clone());
        }
        if self.insecure_http {
            cfg.insecure_http = true;
        }
        if let Some(origin) = &self.allow_storage_origin {
            cfg.allow_storage_origin = Some(origin.clone());
        }
        if let Some(local) = &self.local_artifact_dir {
            cfg.local_artifact_dir = Some(local.clone());
        }
        if let Some(data_dir) = &self.data_dir {
            cfg.data_dir.clone_from(data_dir);
        }
        if let Some(reserve) = self.memory_reserve_mib {
            cfg.memory_reserve_mib = reserve;
        }
        if let Some(max_vms) = self.max_vms {
            cfg.max_vms = Some(max_vms);
        }
    }
}

/// Execute the parsed [`Cli`] command, returning the process exit code.
pub async fn dispatch(
    cli: Cli,
    stdin: &mut dyn BufRead,
    out: &mut dyn Write,
    err_out: &mut dyn Write,
    shutdown: CancellationToken,
) -> i32 {
    let config_path = cli.config.clone().unwrap_or_else(default_config_path);

    let res: anyhow::Result<i32> = match &cli.command {
        Command::Run => {
            match WorkerConfig::load_unvalidated(&config_path).and_then(|mut cfg| {
                cli.apply_overrides(&mut cfg);
                cfg.validate()?;
                Ok(cfg)
            }) {
                Ok(cfg) => run::run_worker(cfg, &config_path, shutdown)
                    .await
                    .map(|()| 0),
                Err(e) => Err(e),
            }
        }
        Command::Join(args) => {
            let token_path = args.token_file.clone().unwrap_or_else(default_token_path);
            let data_dir = cli.data_dir.clone().unwrap_or_else(default_data_dir);
            join::run_join(
                join::JoinOptions {
                    server_url: args.server_url.clone(),
                    token: args.token.clone(),
                    token_stdin: args.token_stdin,
                    node_name: args.name.clone(),
                    config_path,
                    token_path,
                    data_dir,
                    ca_cert: cli.ca_cert.clone(),
                    insecure_http: cli.insecure_http,
                    allow_storage_origin: cli.allow_storage_origin.clone(),
                    local_artifact_dir: cli.local_artifact_dir.clone(),
                    memory_reserve_mib: cli.memory_reserve_mib,
                    max_vms: cli.max_vms,
                    cf_client_id: args.cf_client_id.clone(),
                    cf_client_secret_file: args.cf_client_secret_file.clone(),
                    skip_doctor: args.skip_doctor,
                    no_service: args.no_service,
                },
                stdin,
                out,
            )
            .await
            .map(|_| 0)
        }
        Command::Doctor(args) => {
            let data_dir = if let Some(dir) = cli.data_dir.clone() {
                dir
            } else {
                match WorkerConfig::load_optional_unvalidated(&config_path) {
                    Ok(Some(c)) => c.data_dir,
                    Ok(None) => default_data_dir(),
                    Err(e) => {
                        let _ = writeln!(err_out, "error: {e:#}");
                        return 1;
                    }
                }
            };
            let color = std::io::stdout().is_terminal()
                && std::env::var_os("NO_COLOR").is_none()
                && !args.json;
            doctor::run_doctor(&data_dir, args.json, color, out).await
        }
        Command::Status => {
            status::run_status_with_overrides(
                &config_path,
                cli.ca_cert.as_deref(),
                cli.insecure_http,
                out,
            )
            .await
        }
        Command::Service(args) => match args.action {
            ServiceAction::Install {
                dry_run,
                with_docker_user,
            } => match WorkerConfig::load_optional_unvalidated(&config_path) {
                Ok(maybe_cfg) => {
                    let mut cfg = maybe_cfg.unwrap_or_default();
                    cli.apply_overrides(&mut cfg);
                    service::install_service(&config_path, &cfg, dry_run, with_docker_user, out)
                        .await
                        .map(|()| 0)
                }
                Err(e) => Err(e),
            },
            ServiceAction::Uninstall { dry_run } => {
                service::uninstall_service(dry_run, out).await.map(|()| 0)
            }
            ServiceAction::Restart { dry_run } => {
                service::restart_service(dry_run, out).await.map(|()| 0)
            }
            ServiceAction::RefreshHelpers { dry_run } => {
                service::run_refresh_helpers(dry_run, out).map(|()| 0)
            }
        },
        Command::Leave(args) => leave::run_leave_with_overrides(
            &config_path,
            cli.ca_cert.as_deref(),
            cli.insecure_http,
            args.no_service,
            args.dry_run,
            out,
        )
        .await
        .map(|()| 0),
        Command::Upgrade(args) => {
            async {
                let mut cfg = WorkerConfig::load_optional_unvalidated(&config_path)?
                    .unwrap_or_default();
                cli.apply_overrides(&mut cfg);
                if let Some(url) = args.server_url.as_deref() {
                    cfg.server_url = url.trim().to_owned();
                }
                if cfg.server_url.trim().is_empty() {
                    anyhow::bail!(
                        "controller server_url is required (pass --server-url https://... or configure config.toml)"
                    );
                }
                let (node_token, cf_service_token) = if args.dry_run {
                    (None, None)
                } else {
                    let tok = crate::config::read_secret_file(&cfg.token_file).map_err(|e| {
                        anyhow::anyhow!(
                            "failed to read node token {}: {e:#}",
                            cfg.token_file.display()
                        )
                    })?;
                    let cf = match (&cfg.cf_client_id, &cfg.cf_client_secret_file) {
                        (Some(id), Some(path)) => {
                            let sec = crate::config::read_secret_file(path)?;
                            Some((id.clone(), sec))
                        }
                        _ => None,
                    };
                    (Some(tok), cf)
                };
                upgrade::run_upgrade(
                    &cfg.server_url,
                    node_token.as_ref(),
                    cf_service_token.as_ref(),
                    &args.target_version,
                    args.allow_downgrade,
                    args.dry_run,
                    cfg.ca_cert.as_deref(),
                    out,
                )
                .await?;
                Ok(0)
            }
            .await
        }
        Command::ApplyStagedUpdate(args) => applier::run_apply_staged_update(
            &config_path,
            args.launchd,
            args.action.as_deref(),
            out,
        )
        .await
        .map(|()| 0),
    };

    match res {
        Ok(code) => code,
        Err(e) => {
            let _ = writeln!(err_out, "error: {e:#}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[tokio::test]
    async fn service_install_dry_run_renders_unit_via_cli() {
        let cli = Cli::try_parse_from([
            "lab-node",
            "--data-dir",
            "/var/lib/lab-node-test",
            "service",
            "install",
            "--dry-run",
        ])
        .unwrap();
        let mut stdin = Cursor::new(b"" as &[u8]);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = dispatch(
            cli,
            &mut stdin,
            &mut out,
            &mut err,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("lab-node"), "{rendered}");
    }

    #[tokio::test]
    async fn upgrade_dry_run_checks_semver_and_prints_controller_urls() {
        let cli = Cli::try_parse_from([
            "lab-node",
            "upgrade",
            "--server-url",
            "https://testlab.example.com",
            "--version",
            "9.9.9",
            "--dry-run",
        ])
        .unwrap();
        let mut stdin = Cursor::new(b"" as &[u8]);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = dispatch(
            cli,
            &mut stdin,
            &mut out,
            &mut err,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        let rendered = String::from_utf8(out).unwrap();
        assert!(
            rendered.contains("https://testlab.example.com/api/node/releases/v9.9.9/"),
            "{rendered}"
        );
        assert!(rendered.contains(".minisig"), "{rendered}");
    }

    #[test]
    fn cli_insecure_http_override_is_applied_before_config_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let cfg = WorkerConfig {
            server_url: "http://10.0.0.5:7610".into(),
            node_id: "kvm-lan".into(),
            node_name: "LAN Worker".into(),
            insecure_http: false,
            data_dir: tmp.path().join("data"),
            ..WorkerConfig::default()
        };
        cfg.save(&cfg_path).unwrap();

        // Without CLI override, strict validation rejects non-loopback http://.
        assert!(WorkerConfig::load(&cfg_path).is_err());

        // With CLI --insecure-http override applied before validate(), config loads cleanly.
        let cli = Cli::try_parse_from([
            "lab-node",
            "--config",
            cfg_path.to_str().unwrap(),
            "--insecure-http",
            "run",
        ])
        .unwrap();
        let mut loaded = WorkerConfig::load_unvalidated(&cfg_path).unwrap();
        cli.apply_overrides(&mut loaded);
        loaded.validate().unwrap();
        assert!(loaded.insecure_http);
    }

    #[tokio::test]
    async fn service_install_rejects_malformed_config_instead_of_using_default() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        std::fs::write(&cfg_path, "data_dir = [unclosed").unwrap();

        let cli = Cli::try_parse_from([
            "lab-node",
            "--config",
            cfg_path.to_str().unwrap(),
            "service",
            "install",
            "--dry-run",
        ])
        .unwrap();
        let mut stdin = Cursor::new(b"" as &[u8]);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = dispatch(
            cli,
            &mut stdin,
            &mut out,
            &mut err,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(code, 1, "malformed config must fail service install");
        let stderr = String::from_utf8_lossy(&err);
        assert!(stderr.contains("invalid TOML"), "{stderr}");
    }

    #[test]
    fn parses_apply_staged_update_and_refresh_helpers_cli_forms() {
        let linux_cli = Cli::try_parse_from([
            "lab-node",
            "apply-staged-update",
            "--config",
            "/etc/lab-node/config.toml",
        ])
        .unwrap();
        assert_eq!(
            linux_cli.config.as_deref(),
            Some(std::path::Path::new("/etc/lab-node/config.toml"))
        );
        assert!(matches!(
            linux_cli.command,
            Command::ApplyStagedUpdate(ApplyStagedUpdateArgs {
                launchd: false,
                action: None
            })
        ));

        let mac_cli = Cli::try_parse_from([
            "lab-node",
            "apply-staged-update",
            "--launchd",
            "--action",
            "rollback",
            "--config",
            "/Users/alice/.config/lab-node/config.toml",
        ])
        .unwrap();
        assert!(matches!(
            mac_cli.command,
            Command::ApplyStagedUpdate(ApplyStagedUpdateArgs {
                launchd: true,
                action: Some(ref a)
            }) if a == "rollback"
        ));

        let refresh_cli =
            Cli::try_parse_from(["lab-node", "service", "refresh-helpers", "--dry-run"]).unwrap();
        assert!(matches!(
            refresh_cli.command,
            Command::Service(ServiceArgs {
                action: ServiceAction::RefreshHelpers { dry_run: true }
            })
        ));
    }
}
