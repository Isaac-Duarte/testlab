//! labd-e2e: labd in E2E FAKE MODE for browser tests and demos. See `labd_e2e::e2e` and
//! web/e2e/README.md. Fake VMs, identity from a test header/cookie, `POST /__test/reset`.
//! Listens on 127.0.0.1 only. Never deploy this.

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Context;
use clap::Parser;
use labd_e2e::e2e::{FAKE_MODE_MARKER, FakeLab, Options};
use tracing_subscriber::EnvFilter;

/// Testlab in fake mode, for browser tests and demos. Not for production.
#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// Port on 127.0.0.1 (0 = any free port; the address is printed).
    #[arg(long, default_value_t = 0)]
    port: u16,
    /// Folder of fixture files (`<name>.json`).
    #[arg(long)]
    fixtures: PathBuf,
    /// Fixture loaded at startup.
    #[arg(long, default_value = "default")]
    fixture: String,
    /// Overrides every fixture's `job_delay_ms`.
    #[arg(long)]
    job_delay_ms: Option<u64>,
    /// Where state goes (default: a new temp folder, removed on exit).
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

fn main() -> anyhow::Result<()> {
    // No network to the outside: anything labd would download (images, agent installers)
    // fails closed immediately without touching the network. Keep the dead proxy env vars
    // for any non-SSRF HTTP client, plus TESTLAB_E2E_BLOCK_OUTBOUND for `.no_proxy()`
    // SSRF-hardened download clients. Set before any thread starts.
    #[expect(
        unsafe_code,
        clippy::disallowed_methods,
        reason = "single-threaded startup before tokio runtime starts; blocks outbound network in E2E fake mode"
    )]
    // SAFETY: single-threaded here; the runtime is built below.
    unsafe {
        std::env::set_var("TESTLAB_E2E_BLOCK_OUTBOUND", "1");
        for k in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            std::env::set_var(k, "http://127.0.0.1:9");
        }
        std::env::remove_var("NO_PROXY");
        std::env::remove_var("no_proxy");
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("warn,labd=info,sqlx=warn")),
        )
        .init();
    let args = Args::parse();
    tracing::warn!(
        "!!! {FAKE_MODE_MARKER}: fake machines, identity from a test header, /__test/reset. Never use this in production. !!!"
    );

    let temp;
    let data_dir = if let Some(d) = args.data_dir {
        std::fs::create_dir_all(&d)?;
        d
    } else {
        temp = tempfile::Builder::new().prefix("labd-e2e-").tempdir()?;
        temp.path().to_owned()
    };
    let lab = FakeLab::new(Options {
        data_dir,
        fixtures_dir: args.fixtures,
        job_delay_ms: args.job_delay_ms,
    });
    lab.reset(&args.fixture, None)
        .await
        .context("couldn't load the startup fixture")?;

    // Loopback only, whatever the arguments.
    let addr = SocketAddr::from(([127, 0, 0, 1], args.port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("can't listen on {addr}"))?;
    let addr = listener.local_addr()?;
    #[expect(
        clippy::print_stdout,
        reason = "Playwright webServer / CLI launcher reads the bound address from stdout"
    )]
    {
        println!("labd-e2e listening on http://{addr}");
    }
    axum::serve(
        listener,
        lab.app()
            .into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown({
        let lab = lab.clone();
        async move {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("install SIGTERM handler");
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            lab.shutdown();
        }
    })
    .await?;
    Ok(())
}
