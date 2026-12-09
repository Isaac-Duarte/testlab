//! `labd` binary entrypoint: loads configuration, initializes SQLite and encryption keys,
//! starts background reconciler/lifecycle/network tasks, and serves the HTTP API and embedded UI.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use clap::Parser;
use labd::auth::{DevIdentity, IdentityResolver, TailscaleIdentity};
use labd::capacity::SystemProbe;
use labd::catalog::Catalog;
use labd::config::{Config, DEFAULT_CONFIG_PATH};
use labd::images::golden::KeySender;
use labd::images::{FakeImages, ImageCatalog, ImageLibrary, store as image_store};
use labd::secrets::{self, KeyOrigin, SecretBox};
use labd::{AppState, Deps, db, providers, reconciler};
use tracing_subscriber::EnvFilter;

/// Testlab daemon: JSON API, jobs, Tailscale auth, embedded web UI.
#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// Config file (TOML). `LABD_*` env vars override it.
    #[arg(long, short, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Move a storage location to another folder or disk (labd must be stopped; run as
    /// root). Copies, verifies, re-points VMs and the database, updates labd.toml, and
    /// keeps the old copy until you remove it. See /docs/admin/storage/ on your Testlab.
    #[command(group(clap::ArgGroup::new("what").required(true).args(["data_dir", "library_dir", "archive_dir"])))]
    MigrateStorage {
        /// New folder for `data_dir` (VM disks, golden images, database). Must stay fast (NVMe/SSD).
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// New folder for `library_dir` (ISOs and downloaded installers).
        #[arg(long)]
        library_dir: Option<PathBuf>,
        /// New folder for `archive_dir` (machine archives, golden-image backups).
        #[arg(long)]
        archive_dir: Option<PathBuf>,
        /// The removable drive's mountpoint the new folder is on (library/archive only):
        /// labd then never writes there while the drive is missing.
        #[arg(long)]
        mount: Option<PathBuf>,
        /// Print what would happen; change nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,sqlx=warn")),
        )
        .init();

    let args = Args::parse();
    let (path, explicit) = match args.config {
        Some(p) => (p, true),
        None => (PathBuf::from(DEFAULT_CONFIG_PATH), false),
    };
    let config = Config::load(&path, explicit)?;
    if let Some(Cmd::MigrateStorage {
        data_dir,
        library_dir,
        archive_dir,
        mount,
        dry_run,
    }) = args.command
    {
        use lab_core::StorageKind;
        let (kind, to) = match (data_dir, library_dir, archive_dir) {
            (Some(p), _, _) => (StorageKind::Data, p),
            (_, Some(p), _) => (StorageKind::Library, p),
            (_, _, Some(p)) => (StorageKind::Archive, p),
            _ => unreachable!("clap requires one"),
        };
        let req = labd::storage::migrate::Request {
            config_path: path,
            kind,
            to,
            mount,
            dry_run,
        };
        return migrate_storage(req, config).await;
    }
    tracing::info!(version = env!("CARGO_PKG_VERSION"), listen = %config.listen, data_dir = %config.data_dir.display(), "starting labd");

    let db_path = config.db_path();
    let db = db::open(&db_path)
        .await
        .with_context(|| format!("can't open database {}", db_path.display()))?;
    // Secrets at rest: load or create the encryption key first so any legacy plaintext
    // guest passwords are sealed before anything reads them.
    let (secret_box, origin) = SecretBox::load_or_create(&config.key_file)?;
    match origin {
        KeyOrigin::Created => tracing::warn!(
            key_file = %config.key_file.display(),
            "created a new encryption key for registration codes and guest passwords; back it up with the database (deploy/README.md, \"Backing up the key\")"
        ),
        KeyOrigin::Loaded => {
            tracing::info!(key_file = %config.key_file.display(), "loaded the encryption key");
        }
    }
    let sealed = secrets::seal_plaintext_guest_passwords(&db, &secret_box)
        .await
        .context("couldn't encrypt the stored guest passwords")?;
    if sealed > 0 {
        tracing::info!(sealed, "encrypted guest passwords stored in plain text");
    }
    labd::agent::fail_interrupted_installs(&db).await?;
    let failed = db::fail_interrupted_jobs(&db).await?;
    if failed > 0 {
        tracing::warn!(
            failed,
            "marked jobs interrupted by the last restart as failed"
        );
    }

    let auth: Arc<dyn IdentityResolver> = match &config.dev_user {
        Some(login) => {
            for _ in 0..3 {
                tracing::warn!(
                    "!!! DEV MODE: dev_user = {login:?}: EVERY request is treated as this user, with no Tailscale check. Never use this in production. !!!"
                );
            }
            Arc::new(DevIdentity::new(login))
        }
        None => Arc::new(TailscaleIdentity::new(
            config.tailscale_socket.clone(),
            config.trusted_proxies.clone(),
        )),
    };
    let stale = image_store::fail_interrupted_images(&db).await?;
    if stale > 0 {
        tracing::warn!(
            stale,
            "marked image downloads/builds interrupted by the last restart as failed"
        );
    }
    let probe = Arc::new(SystemProbe {
        data_dir: config.data_dir.clone(),
        memory_reserve_mib: config.memory_reserve_mib,
    });
    // Several labds may share this libvirt host; this id marks our machines.
    let instance_id = db::instance_id(&db).await?;
    tracing::info!(%instance_id, "labd instance");
    let (registry, libvirt) = providers::build(&config, &instance_id).await?;
    if stale > 0
        && let Some(p) = registry.get(&lab_core::ProviderKind::Libvirt)
    {
        for vm in labd::images::golden::remove_interrupted_builds(p, &config.data_dir).await {
            tracing::warn!(vm, "deleted the build VM of an interrupted image build");
        }
    }
    let images: Arc<dyn ImageCatalog> = if config.dev_fake_provider {
        Arc::new(FakeImages)
    } else {
        let keys = libvirt.map(|l| Arc::new(l) as Arc<dyn KeySender>);
        Arc::new(ImageLibrary::new(
            Catalog::embedded().clone(),
            config.data_dir.clone(),
            keys,
        ))
    };
    let listen = config.listen;

    let state = AppState::new(Deps {
        config,
        db,
        providers: registry,
        auth,
        probe,
        images,
        secrets: Arc::new(secret_box),
    });
    let reconciler = reconciler::spawn(state.clone());
    labd::lifecycle::init(&state).await?;
    let lifecycle = labd::lifecycle::spawn(state.clone());
    let _netcond = labd::netcond::spawn(state.clone());

    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("can't listen on {listen}"))?;
    tracing::info!("listening on http://{listen}");

    let shutdown = state.shutdown.clone();
    axum::serve(
        listener,
        labd::app(state.clone()).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        wait_for_signal().await;
        tracing::info!("shutting down");
        // Ends SSE streams (so open connections can drain) and the reconciler.
        shutdown.cancel();
    })
    .await?;

    let _ = reconciler.await;
    let _ = lifecycle.await;
    // Jobs still running are marked failed (with a "try again" hint) on next startup.
    if state.jobs.active_count() > 0 {
        tracing::warn!(
            active = state.jobs.active_count(),
            "exiting with jobs still running"
        );
    }
    state.db.close().await;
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

/// `labd migrate-storage`: see `labd::storage::migrate`.
async fn migrate_storage(
    req: labd::storage::migrate::Request,
    config: Config,
) -> anyhow::Result<()> {
    use labd::storage::migrate::{Domains, LibvirtDomains, NoDomains};
    if !rustix::process::geteuid().is_root() {
        anyhow::bail!(
            "migrate-storage must run as root (it copies files owned by labd and qemu, and changes labd.toml); stop labd, then run `sudo labctl migrate-storage ...` (add --dry-run to see the plan first)"
        );
    }
    if !req.config_path.is_file() {
        anyhow::bail!(
            "{} doesn't exist; migrate-storage changes the config file, so pass the one labd uses with --config",
            req.config_path.display()
        );
    }
    let domains: Box<dyn Domains> = if config.libvirt_uri.is_empty() || config.dev_fake_provider {
        Box::new(NoDomains)
    } else {
        let db = db::open(&config.db_path())
            .await
            .with_context(|| format!("can't open database {}", config.db_path().display()))?;
        let instance = db::instance_id(&db).await?;
        let known = db::list_machines(&db)
            .await?
            .into_iter()
            .map(|m| m.backend_ref)
            .collect();
        db.close().await;
        Box::new(LibvirtDomains::connect(
            &config.libvirt_uri,
            &instance,
            known,
        )?)
    };
    let mut out = std::io::stdout();
    labd::storage::migrate::run(
        &req,
        &config,
        &labd::storage::fs::RealFs,
        &*domains,
        &mut out,
    )
    .await?;
    Ok(())
}
