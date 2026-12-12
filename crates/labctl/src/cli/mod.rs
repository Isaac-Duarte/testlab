//! Command-line interface: argument parsing and command dispatch.
//!
//! Output goes to caller-supplied [`Write`] sinks so integration tests can invoke full commands
//! against a mock `labd` and assert on exact stdout/stderr text.
//!
//! - [`args`]: `clap` command, subcommand, and flag definitions.
//! - [`commands`]: domain-grouped command handlers and shared job-polling context.

pub mod args;
pub mod commands;

use std::io::Write;
use std::path::PathBuf;

pub use args::{
    Cli, Command, ImageCommand, PackCommand, PackProfileCommand, RunbookCommand, SoftwareCommand,
};
pub use commands::guest::{
    CpEndpoint, CpPlan, default_screenshot_filename, map_guest_exit_code, parse_cp_endpoint,
    plan_cp,
};
pub use commands::host::migrate_root_problem;
pub use commands::machines::{
    ResizeSpec, check_confirmation, default_size_for, parse_days, parse_size_preset,
    resolve_resize_request,
};
pub use commands::network::parse_condition;
pub use commands::packs::{parse_kv, resolve_pack, resolve_pack_profile, resolve_runbook};
pub use commands::{BUILD_WAIT_TIMEOUT, WAIT_TIMEOUT};

use crate::client::{Client, ClientAuth, DEFAULT_URL};
use crate::doctor::probe;
use commands::Context;

/// Optional user config file at `~/.config/labctl/config.toml` (mode 0600).
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
struct UserConfig {
    url: Option<String>,
    token: Option<String>,
    cf_access_client_id: Option<String>,
    cf_access_client_secret: Option<String>,
    ca_cert: Option<PathBuf>,
}

fn load_user_config() -> UserConfig {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    let Some(path) = base.map(|d| d.join("labctl").join("config.toml")) else {
        return UserConfig::default();
    };
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| toml::from_str(&text).ok())
        .unwrap_or_default()
}

fn build_client(cli: &Cli) -> Result<Client, crate::client::ClientError> {
    let file_cfg = load_user_config();
    let url = if cli.url == DEFAULT_URL
        && std::env::var_os("LABCTL_URL").is_none()
        && let Some(u) = file_cfg.url
        && !u.trim().is_empty()
    {
        u
    } else {
        cli.url.clone()
    };
    let auth = ClientAuth {
        token: cli.token.clone().or(file_cfg.token),
        cf_client_id: cli.cf_client_id.clone().or(file_cfg.cf_access_client_id),
        cf_client_secret: cli
            .cf_client_secret
            .clone()
            .or(file_cfg.cf_access_client_secret),
        ca_cert: file_cfg.ca_cert,
    };
    Client::with_auth(&url, auth)
}

/// Run a parsed [`Cli`] command and return the process exit code.
pub async fn run(cli: Cli, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if let Command::Doctor { data_dir, config } = &cli.command {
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
            cf_team_domain: probe::cf_team_domain_from_toml(&text),
        };
        return commands::host::run_doctor(&opts, cli.json, out).await;
    }
    if let Command::MigrateStorage { args } = &cli.command {
        return commands::host::exec_migrate(args, err);
    }
    if let Command::Login {
        target,
        token_stdin,
        ca_cert,
        config,
    } = &cli.command
        && (target.starts_with("https://")
            || target.starts_with("http://")
            || *token_stdin
            || ca_cert.is_some()
            || config.is_some())
    {
        let args = commands::login::LoginArgs {
            url: target.clone(),
            token: cli.token.clone(),
            token_stdin: *token_stdin,
            cf_client_id: cli.cf_client_id.clone(),
            cf_client_secret: cli.cf_client_secret.clone(),
            ca_cert: ca_cert.clone(),
            config_path: config.clone(),
            json: cli.json,
        };
        return match commands::login::run_login(args, out).await {
            Ok(code) => code,
            Err(e) => {
                let _ = err.write_all(e.render().as_bytes());
                1
            }
        };
    }
    if let Command::Mcp { prefix, profile } = &cli.command {
        let parsed_profile = match profile.parse::<lab_core::McpProfile>() {
            Ok(p) => p,
            Err(msg) => {
                let _ = writeln!(err, "error: {msg}");
                return 1;
            }
        };
        let config = match crate::mcp::McpConfig::new(prefix.clone()) {
            Ok(c) => c.with_profile(parsed_profile),
            Err(e) => {
                let _ = err.write_all(e.render().as_bytes());
                return 1;
            }
        };
        let client = match build_client(&cli) {
            Ok(c) => c,
            Err(e) => {
                let _ = err.write_all(e.render().as_bytes());
                return 1;
            }
        };
        return match crate::mcp::serve_stdio(client, config).await {
            Ok(()) => 0,
            Err(e) => {
                let _ = writeln!(err, "error: MCP server I/O error: {e}");
                1
            }
        };
    }
    let client = match build_client(&cli) {
        Ok(c) => c,
        Err(e) => {
            let _ = err.write_all(e.render().as_bytes());
            return 1;
        }
    };
    let mut ctx = Context {
        client: &client,
        json: cli.json,
        out,
        err,
    };
    match commands::dispatch_api(&mut ctx, cli.command).await {
        Ok(code) => code,
        Err(e) => {
            let _ = ctx.err.write_all(e.render().as_bytes());
            1
        }
    }
}
