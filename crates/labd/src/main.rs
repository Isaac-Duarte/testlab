//! `labd` binary entrypoint: loads configuration, initializes PostgreSQL, leader advisory lock,
//! encryption keys, and compute node registry, starts tracked background tasks, and serves the
//! HTTP API and embedded UI.

use std::io::Write as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Context;
use clap::Parser;
use lab_core::TokenScope;
use labd::auth::{CloudflareAccessAuth, CompositeAuth, DevIdentity, IdentityResolver};
use labd::capacity::SystemProbe;
use labd::catalog::Catalog;
use labd::config::{Config, DEFAULT_CONFIG_PATH};
use labd::images::{FakeImages, ImageCatalog, ImageLibrary, store as image_store};
use labd::secrets::{self, KeyOrigin, SecretBox};
use labd::{AppState, Deps, db, providers, reconciler};
use tracing_subscriber::EnvFilter;

/// Testlab daemon: JSON API, Streamable HTTP MCP, jobs, Cloudflare Access & token auth, embedded web UI.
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
        /// New folder for `data_dir` (VM disks, golden images). Must stay fast (NVMe/SSD).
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
    /// Manage scoped Bearer API tokens directly against the PostgreSQL database (for headless bootstrap).
    Token {
        #[command(subcommand)]
        command: TokenCmd,
    },
    /// Manage remote compute node credentials (e.g. Apple Silicon Mac Tart nodes).
    Node {
        #[command(subcommand)]
        command: NodeCmd,
    },
}

#[derive(Clone, Copy, clap::Subcommand)]
enum NodeCmd {
    /// Generate a 256-bit remote node bearer token (`labnode_...`) and its SHA-256 digest for `labd.toml`.
    TokenGen,
}

#[derive(clap::Subcommand)]
enum TokenCmd {
    /// Mint a new scoped Bearer API token and print its secret once.
    Create {
        /// Owner user email (auto-created as admin if this is the first user in the database).
        #[arg(long)]
        user: String,
        /// Human-readable token label, e.g. `work-laptop-claude-code`.
        #[arg(long)]
        name: String,
        /// Comma-separated scopes (`lab:read,lab:vm,lab:packs,lab:guest`).
        #[arg(long, value_delimiter = ',')]
        scopes: Vec<String>,
        /// Optional server-enforced machine-name prefix (e.g. `ai-`).
        #[arg(long)]
        prefix: Option<String>,
        /// Days until expiration (default: 90, max: 365).
        #[arg(long)]
        expires_days: Option<u32>,
    },
    /// List all API tokens in the database (prefixes and metadata only; never secrets).
    List,
    /// Revoke an API token by UUID or `lab_<8hex>` prefix.
    Revoke {
        /// Token UUID or `lab_<8hex>` prefix.
        id_or_prefix: String,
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
    if let Some(Cmd::Node { command }) = args.command {
        return run_node_cmd(command);
    }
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
    if let Some(Cmd::Token { command }) = args.command {
        return run_token_cmd(command, config).await;
    }
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        listen = %config.listen,
        data_dir = %config.data_dir.display(),
        "starting labd"
    );

    // Enforce single-active controller invariant before opening the pool or mutating DB state (§4.3).
    let leader_lock = db::LeaderLock::acquire(&config.database_url)
        .await
        .context("failed to acquire PostgreSQL single-active leader lock")?;
    let db = db::open(&config.database_url)
        .await
        .context("can't open PostgreSQL database")?;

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
    labd::packs::store::fail_interrupted_pack_installs(&db).await?;
    let failed = db::fail_interrupted_jobs(&db).await?;
    if failed > 0 {
        tracing::warn!(
            failed,
            "marked jobs interrupted by the last restart as failed"
        );
    }
    labd::packs::sync_packs_dir_if_configured(&db, &config).await?;

    let auth: Arc<dyn IdentityResolver> = if let Some(login) = &config.dev_user {
        for _ in 0..3 {
            tracing::warn!(
                "!!! DEV MODE: dev_user = {login:?}: EVERY request is treated as this user, with no Cloudflare Access or API token check. Never use this in production. !!!"
            );
        }
        Arc::new(DevIdentity::new(login))
    } else {
        let cf = if let Some(cf_cfg) = &config.auth.cloudflare_access {
            Some(CloudflareAccessAuth::new(cf_cfg.clone())?)
        } else {
            tracing::warn!(
                "auth.cloudflare_access is not configured: browser sessions will be rejected (only Bearer API tokens will authenticate)"
            );
            None
        };
        Arc::new(CompositeAuth::new(db.clone(), cf))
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
    // Several labds may share one hypervisor host; this id marks our machines.
    let instance_id = db::instance_id(&db).await?;
    tracing::info!(%instance_id, "labd instance");

    let nodes = providers::build_nodes(&config, &db, &instance_id).await?;
    if stale > 0
        && let Some(local) = nodes.first_for_provider(lab_core::ProviderKind::Libvirt)
        && local.is_online()
    {
        let p = local.provider();
        for vm in labd::images::golden::remove_interrupted_builds(&p, &config.data_dir).await {
            let _ = db::clear_active_build_vm(&db, &local.id, &vm).await;
            tracing::warn!(node_id = %local.id, vm, "deleted the build VM of an interrupted image build");
        }
    }
    let images: Arc<dyn ImageCatalog> = if config.dev_fake_provider {
        Arc::new(FakeImages)
    } else {
        Arc::new(
            ImageLibrary::new(Catalog::embedded().clone(), config.data_dir.clone())
                .with_nodes(nodes.clone()),
        )
    };
    let listen = config.listen;

    let state = AppState::new(Deps {
        config,
        db,
        nodes,
        auth,
        probe,
        images,
        secrets: Arc::new(secret_box),
    });

    // Self-fencing leader-lock keepalive + background loops coordinated via TaskTracker (§4.3).
    let fenced = leader_lock.spawn_keepalive(
        state.shutdown.clone(),
        &state.tracker,
        db::LEADER_KEEPALIVE_INTERVAL,
    );
    let reconciler_handle = reconciler::spawn(state.clone());
    state.tracker.spawn(async move {
        let _ = reconciler_handle.await;
    });
    labd::api::recordings::finalize_stale_recordings(&state).await;
    labd::lifecycle::init(&state).await?;
    let lifecycle_handle = labd::lifecycle::spawn(state.clone());
    state.tracker.spawn(async move {
        let _ = lifecycle_handle.await;
    });
    let netcond_handle = labd::netcond::spawn(state.clone());
    state.tracker.spawn(async move {
        let _ = netcond_handle.await;
    });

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
        tokio::select! {
            () = wait_for_signal() => {
                tracing::info!("shutting down");
                shutdown.cancel();
            }
            () = shutdown.cancelled() => {
                tracing::warn!("shutdown triggered internally (e.g. leader lock lost)");
            }
        }
    })
    .await?;

    // Drain every tracked background task before closing the DB pool.
    state.tracker.close();
    state.tracker.wait().await;

    // Jobs still running are marked failed (with a "try again" hint) on next startup.
    if state.jobs.active_count() > 0 {
        tracing::warn!(
            active = state.jobs.active_count(),
            "exiting with jobs still running"
        );
    }
    state.db.close().await;
    if fenced.load(Ordering::SeqCst) {
        anyhow::bail!("labd self-fenced and exited because the PostgreSQL leader lock was lost");
    }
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
        let db = db::open(&config.database_url)
            .await
            .context("can't open PostgreSQL database")?;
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

/// `labd token create|list|revoke`: local host CLI for bootstrapping and managing API tokens.
async fn run_token_cmd(cmd: TokenCmd, config: Config) -> anyhow::Result<()> {
    let db = db::open(&config.database_url)
        .await
        .context("can't open PostgreSQL database")?;
    let mut out = std::io::stdout();

    match cmd {
        TokenCmd::Create {
            user,
            name,
            scopes,
            prefix,
            expires_days,
        } => {
            let email = user.trim().to_lowercase();
            if email.is_empty() || !email.contains('@') {
                anyhow::bail!("--user must be an email address, e.g. you@example.com");
            }
            let parsed_scopes: Vec<TokenScope> = scopes
                .iter()
                .map(|s| s.parse::<TokenScope>())
                .collect::<Result<_, _>>()
                .map_err(|e| anyhow::anyhow!(e))?;
            let (name, scopes, machine_prefix, days) = labd::api::tokens::validate_token_request(
                &name,
                &parsed_scopes,
                prefix.as_deref(),
                expires_days,
            )
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            let display = email.split('@').next().unwrap_or(&email).to_owned();
            let (owner, _) = db::upsert_user(&db, &email, &display).await?;
            let expires_at = db::now() + time::Duration::days(i64::from(days));
            let (token, secret) = db::create_token(
                &db,
                owner.id,
                &name,
                &scopes,
                machine_prefix.as_deref(),
                Some(expires_at),
            )
            .await?;
            db::audit(
                &db,
                Some(&owner),
                "token.create",
                "token",
                Some(token.id.to_string()),
                serde_json::json!({
                    "auth_method": "host_cli",
                    "name": token.name,
                    "token_prefix": token.token_prefix,
                    "scopes": token.scopes,
                    "machine_prefix": token.machine_prefix,
                    "expires_in_days": days,
                }),
            )
            .await?;
            writeln!(
                out,
                "Token created (save this secret — it will not be shown again):"
            )?;
            writeln!(out, "  id:             {}", token.id)?;
            writeln!(out, "  user:           {}", owner.login)?;
            writeln!(out, "  name:           {}", token.name)?;
            writeln!(out, "  prefix:         {}", token.token_prefix)?;
            writeln!(
                out,
                "  scopes:         {}",
                token
                    .scopes
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            )?;
            if let Some(mp) = &token.machine_prefix {
                writeln!(out, "  machine_prefix: {mp}")?;
            }
            writeln!(out, "  expires_days:   {days}")?;
            writeln!(out, "  secret:         {secret}")?;
        }
        TokenCmd::List => {
            let rows = db::list_all_tokens(&db).await?;
            if rows.is_empty() {
                writeln!(out, "No API tokens.")?;
            } else {
                for (t, login) in rows {
                    let status = if t.revoked_at.is_some() {
                        "revoked"
                    } else if t
                        .expires_at
                        .is_some_and(|e| time::OffsetDateTime::now_utc() >= e)
                    {
                        "expired"
                    } else {
                        "active"
                    };
                    let scopes = t
                        .scopes
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(",");
                    let mp = t.machine_prefix.as_deref().unwrap_or("-");
                    writeln!(
                        out,
                        "{}  {}  {}  {}  [{}]  scopes={}  prefix={}",
                        t.id, t.token_prefix, login, t.name, status, scopes, mp
                    )?;
                }
            }
        }
        TokenCmd::Revoke { id_or_prefix } => {
            let Some(token) = db::find_token_by_id_or_prefix(&db, &id_or_prefix).await? else {
                anyhow::bail!("no API token matching '{id_or_prefix}'");
            };
            let owner = db::get_user(&db, token.user_id).await?;
            let changed = db::revoke_token(&db, token.id).await?;
            if changed {
                db::audit(
                    &db,
                    owner.as_ref(),
                    "token.revoke",
                    "token",
                    Some(token.id.to_string()),
                    serde_json::json!({
                        "auth_method": "host_cli",
                        "name": token.name,
                        "token_prefix": token.token_prefix,
                    }),
                )
                .await?;
                writeln!(
                    out,
                    "Revoked token {} ({}, {}).",
                    token.id, token.token_prefix, token.name
                )?;
            } else {
                writeln!(
                    out,
                    "Token {} ({}) was already revoked.",
                    token.id, token.token_prefix
                )?;
            }
        }
    }

    db.close().await;
    Ok(())
}

/// `labd node token-gen`: generate a 256-bit remote node bearer token and its SHA-256 digest.
fn run_node_cmd(cmd: NodeCmd) -> anyhow::Result<()> {
    let mut out = std::io::stdout();
    match cmd {
        NodeCmd::TokenGen => {
            let (secret, sha256) = labd::api::nodes::generate_node_token();
            writeln!(
                out,
                "Remote node token generated (save the token on your Mac; put token_sha256 in labd.toml):"
            )?;
            writeln!(out, "  token:        {secret}")?;
            writeln!(out, "  token_sha256: {sha256}")?;
        }
    }
    Ok(())
}
