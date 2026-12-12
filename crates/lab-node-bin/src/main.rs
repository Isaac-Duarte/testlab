//! `lab-node` binary entrypoint.

use std::process::ExitCode;

use clap::Parser as _;
use lab_node_bin::cli::{Cli, Command, dispatch};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let shutdown = CancellationToken::new();
    // Only trap SIGINT/SIGTERM for the long-running `run` daemon so interactive CLI commands
    // (`join`, `upgrade`, `status`, `doctor`, `service`, `leave`) keep immediate Ctrl-C termination.
    if matches!(cli.command, Command::Run) {
        let sig_shutdown = shutdown.clone();
        tokio::spawn(async move {
            wait_for_signal().await;
            tracing::info!("received shutdown signal");
            sig_shutdown.cancel();
        });
    }

    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    let code = if matches!(cli.command, Command::Join(_)) {
        let stdin = std::io::stdin();
        let mut stdin_lock = stdin.lock();
        dispatch(cli, &mut stdin_lock, &mut stdout, &mut stderr, shutdown).await
    } else {
        let mut empty = std::io::empty();
        dispatch(cli, &mut empty, &mut stdout, &mut stderr, shutdown).await
    };
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

async fn wait_for_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        if let Ok(mut term) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {
                _ = ctrl_c => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = ctrl_c.await;
}
