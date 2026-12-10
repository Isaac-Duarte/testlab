//! `lab-tart-node`: outbound macOS Tart node daemon for Testlab.
//!
//! Runs on an Apple Silicon Mac, connects outbound to `labd` over `wss://` (with Cloudflare
//! Access Service Token headers and a node bearer token), executes Tart VM operations, and
//! multiplexes local VNC TCP streams back to `labd` for `guacd` browser consoles.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use clap::{Parser, Subcommand};
use lab_tart::node::{
    DEFAULT_NODE_CONFIG_PATH, HostMetrics, MacOsMetrics, NodeConfig, RealTartRunner, run_forever,
};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

/// Testlab remote macOS Tart node daemon.
#[derive(Parser)]
#[command(name = "lab-tart-node", version, about)]
struct Args {
    /// Path to TOML configuration file (`LAB_TART_*` env vars override it).
    #[arg(long, short, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Connect to `labd` and serve Tart VM RPCs and VNC tunnels (default when omitted).
    Run,
    /// Check local prerequisites (`tart` CLI, architecture, host capacity, and config validity).
    Check,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let (config_path, explicit) = match args.config {
        Some(p) => (p, true),
        None => (PathBuf::from(DEFAULT_NODE_CONFIG_PATH), false),
    };

    match args.command.unwrap_or(Cmd::Run) {
        Cmd::Run => {
            let config = NodeConfig::load(&config_path, explicit)?;
            let runner = Arc::new(RealTartRunner::new(&config));
            let metrics = Arc::new(MacOsMetrics::new(config.memory_reserve_mib));
            let shutdown = CancellationToken::new();

            let sig_shutdown = shutdown.clone();
            tokio::spawn(async move {
                wait_for_signal().await;
                tracing::info!("received shutdown signal");
                sig_shutdown.cancel();
            });

            run_forever(config, runner, metrics, shutdown).await
        }
        Cmd::Check => run_check(&config_path, explicit).await,
    }
}

async fn run_check(config_path: &Path, explicit: bool) -> anyhow::Result<()> {
    let mut out = std::io::stdout();
    writeln!(out, "lab-tart-node preflight check")?;
    writeln!(
        out,
        "  os / arch: {} / {}",
        std::env::consts::OS,
        std::env::consts::ARCH
    )?;
    if std::env::consts::OS != "macos" || std::env::consts::ARCH != "aarch64" {
        writeln!(
            out,
            "  warning: Tart macOS VMs require Apple Silicon macOS (macos/aarch64)"
        )?;
    }

    let config = match NodeConfig::load(config_path, explicit) {
        Ok(c) => {
            writeln!(out, "  config:    ok ({})", config_path.display())?;
            writeln!(out, "  server:    {}", c.server_url)?;
            writeln!(out, "  node_id:   {} (max_vms={})", c.node_id, c.max_vms)?;
            if let Err(e) = c.resolve_token() {
                writeln!(out, "  token:     MISSING ({e})")?;
            } else {
                writeln!(out, "  token:     configured")?;
            }
            match c.resolve_cf_service_token() {
                Ok(Some((cid, _))) => writeln!(out, "  cf_access: configured ({cid})")?,
                Ok(None) => writeln!(out, "  cf_access: not configured (optional)")?,
                Err(e) => writeln!(out, "  cf_access: INVALID ({e})")?,
            }
            c
        }
        Err(e) => {
            writeln!(out, "  config:    ERROR ({e})")?;
            return Err(e);
        }
    };

    match which::which(&config.tart_bin) {
        Ok(path) => {
            let ver = tokio::process::Command::new(&path)
                .arg("--version")
                .output()
                .await
                .context("failed running `tart --version`")?;
            let ver_str = String::from_utf8_lossy(&ver.stdout).trim().to_owned();
            writeln!(out, "  tart:      {} ({ver_str})", path.display())?;
        }
        Err(e) => {
            writeln!(
                out,
                "  tart:      MISSING ({e}) — install via `brew install cirruslabs/cli/tart`"
            )?;
        }
    }

    let metrics = MacOsMetrics::new(config.memory_reserve_mib);
    let cap = metrics.sample(config.max_vms, 0, Vec::new()).await;
    writeln!(
        out,
        "  host:      {} ({} CPUs, {} MiB total / {} MiB avail / {} MiB reserved, {} GiB free of {} GiB)",
        cap.hostname,
        cap.cpu_threads,
        cap.memory_total_mib,
        cap.memory_available_mib,
        cap.memory_reserved_mib,
        cap.disk_free_gib,
        cap.disk_total_gib,
    )?;
    Ok(())
}

async fn wait_for_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler");
        tokio::select! {
            _ = ctrl_c => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = ctrl_c.await;
}
