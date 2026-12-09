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

pub use args::{AgentCommand, Cli, Command, ImageCommand};
pub use commands::agent::resolve_profile;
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
pub use commands::{BUILD_WAIT_TIMEOUT, WAIT_TIMEOUT};

use crate::client::Client;
use crate::doctor::probe;
use commands::Context;

/// Run a parsed [`Cli`] command and return the process exit code.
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
        return commands::host::run_doctor(&opts, cli.json, out).await;
    }
    if let Command::MigrateStorage { args } = &cli.command {
        return commands::host::exec_migrate(args, err);
    }
    if let Command::Mcp { prefix } = cli.command {
        let config = match crate::mcp::McpConfig::new(prefix) {
            Ok(c) => c,
            Err(e) => {
                let _ = err.write_all(e.render().as_bytes());
                return 1;
            }
        };
        let client = match Client::new(&cli.url) {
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
    let client = match Client::new(&cli.url) {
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
