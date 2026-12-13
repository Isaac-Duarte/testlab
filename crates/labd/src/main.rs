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
use labd::auth_local::LocalAuthState;
use labd::capacity::SystemProbe;
use labd::catalog::Catalog;
use labd::config::{Config, DEFAULT_CONFIG_PATH};
use labd::images::{FakeImages, ImageCatalog, ImageLibrary, store as image_store};
use labd::secrets::{self, KeyOrigin, SecretBox};
use labd::{AppState, Deps, StartupBackends, db, providers, reconciler};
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
    /// Interactive/scriptable setup wizard generating `labd.toml` and a `0600` encryption key.
    Init {
        /// Configure a single-host all-in-one install (co-located `labd` + loopback `lab-node`).
        #[arg(long, conflicts_with = "controller")]
        all_in_one: bool,
        /// Configure a pure central controller for remote `lab-node` workers over WSS.
        #[arg(long, conflicts_with = "all_in_one")]
        controller: bool,
        /// PostgreSQL connection URL written to `labd.toml`.
        #[arg(long, default_value = db::DEFAULT_DATABASE_URL)]
        database_url: String,
        /// Controller data directory.
        #[arg(long, default_value = "/var/lib/testlab")]
        data_dir: PathBuf,
        /// Path to the `0600` encryption key file.
        #[arg(long, default_value = labd::config::DEFAULT_KEY_FILE)]
        key_file: PathBuf,
        /// HTTP listen address (default: `127.0.0.1:7610`).
        #[arg(long, default_value = "127.0.0.1:7610")]
        listen: SocketAddr,
        /// Public HTTPS browser origin (e.g. `https://testlab.example.com`).
        #[arg(long)]
        public_origin: Option<String>,
        /// Ingress exposure mode (default: bundled Caddy auto-TLS).
        #[arg(long, value_enum, default_value_t = labd::init::ExposureMode::Caddy)]
        exposure: labd::init::ExposureMode,
        /// Print generated configuration and next steps without writing any files.
        #[arg(long)]
        dry_run: bool,
        /// Overwrite an existing config file.
        #[arg(long)]
        force: bool,
        /// Skip interactive prompts even when stdin is a terminal.
        #[arg(long)]
        non_interactive: bool,
    },
    /// Host CLI user recovery commands (password and TOTP 2FA reset).
    User {
        #[command(subcommand)]
        command: UserCmd,
    },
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
    /// Manage remote compute worker enrollment tokens directly against PostgreSQL.
    Node {
        #[command(subcommand)]
        command: NodeCmd,
    },
}

#[derive(clap::Subcommand)]
enum NodeCmd {
    /// Manage one-time worker enrollment tokens (`labjoin_...`).
    JoinToken {
        #[command(subcommand)]
        command: JoinTokenCmd,
    },
    /// Manage controller-hosted signed `lab-node` release binaries (zero GitHub CI required).
    Release {
        #[command(subcommand)]
        command: NodeReleaseCmd,
    },
}

#[derive(clap::Subcommand)]
enum NodeReleaseCmd {
    /// Import a locally built and Minisign-signed `lab-node` binary and its `.minisig` into the
    /// controller's artifact store and `node_releases` table.
    Import {
        /// Path to the `lab-node-v<version>-<target_triple>` binary.
        binary: PathBuf,
        /// Path to the matching `.minisig` signature file.
        minisig: PathBuf,
    },
}

#[derive(clap::Subcommand)]
enum JoinTokenCmd {
    /// Mint a one-time worker join token (`labjoin_...`) in PostgreSQL for `lab-node join --token-stdin`.
    Create {
        /// Optional suggested display name for the compute node (e.g. `kvm-1`, `mac-mini-1`).
        #[arg(long)]
        name: Option<String>,
        /// Optional admin email recorded as creator (defaults to the earliest admin in the database).
        #[arg(long)]
        user: Option<String>,
        /// Token lifetime in minutes (1..=1440, default 15).
        #[arg(long, default_value_t = 15)]
        ttl_minutes: u32,
    },
}

#[derive(clap::Subcommand)]
enum UserCmd {
    /// Reset a local user's password (or issue a single-use `#token=...` reset link) and revoke all sessions.
    ResetPassword {
        /// User email address.
        email: String,
        /// Set password directly from stdin (one line, min 12 chars).
        #[arg(long)]
        password_stdin: bool,
        /// Issue a 24h single-use `#token=...` reset link instead of setting a password directly.
        #[arg(long)]
        link: bool,
    },
    /// Clear a user's TOTP 2FA secret and recovery codes and revoke all active sessions.
    ResetTotp {
        /// User email address.
        email: String,
    },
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
    if let Some(Cmd::Init {
        all_in_one: _,
        controller,
        database_url,
        data_dir,
        key_file,
        listen,
        public_origin,
        exposure,
        dry_run,
        force,
        non_interactive,
    }) = args.command
    {
        let opts = labd::init::InitOptions {
            topology: if controller {
                labd::init::InitTopology::Controller
            } else {
                labd::init::InitTopology::AllInOne
            },
            config_path: args
                .config
                .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_PATH)),
            key_file,
            data_dir,
            database_url,
            listen,
            public_origin,
            exposure,
            dry_run,
            force,
            non_interactive,
        };
        let mut out = std::io::stdout();
        labd::init::run_init(opts, &mut out)?;
        return Ok(());
    }
    let (path, explicit) = match args.config {
        Some(p) => (p, true),
        None => (PathBuf::from(DEFAULT_CONFIG_PATH), false),
    };
    let config = Config::load(&path, explicit)?;
    if let Some(Cmd::Node { command }) = args.command {
        return run_node_cmd(command, config).await;
    }
    if let Some(Cmd::User { command }) = args.command {
        return run_user_cmd(command, config).await;
    }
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

    // Fail fast before acquiring the leader lock or opening the database if configured artifact
    // storage (e.g. R2), `trusted_proxies`, or `[auth.oidc]` cannot be initialized. The built
    // backends are passed straight into `AppState::from_parts` so nothing is initialized twice.
    let backends = StartupBackends::from_config(&config)?;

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

    if config.auth.local.allow_insecure_lan_cookie {
        tracing::warn!(
            "auth.local.allow_insecure_lan_cookie = true: session cookies omit __Host- and Secure flags (plain-HTTP LAN ONLY; never expose over untrusted networks)"
        );
    }

    let auth: Arc<dyn IdentityResolver> = if let Some(login) = &config.dev_user {
        for _ in 0..3 {
            tracing::warn!(
                "!!! DEV MODE: dev_user = {login:?}: EVERY request is treated as this user, with no local/OIDC/Cloudflare Access or API token check. Never use this in production. !!!"
            );
        }
        Arc::new(DevIdentity::new(login))
    } else {
        let cf = if let Some(cf_cfg) = &config.auth.cloudflare_access {
            Some(CloudflareAccessAuth::new(cf_cfg.clone())?)
        } else {
            None
        };
        let session_cookies_enabled = config.auth.local.enabled || config.auth.oidc.is_some();
        if cf.is_none() && !session_cookies_enabled {
            tracing::warn!(
                "neither local/OIDC auth nor auth.cloudflare_access is enabled: browser sessions will be rejected (only Bearer API tokens will authenticate)"
            );
        }
        Arc::new(CompositeAuth::with_options(
            db.clone(),
            cf,
            session_cookies_enabled,
            config.auth.local.allow_insecure_lan_cookie,
        ))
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

    let state = AppState::from_parts(
        Deps {
            config,
            db,
            nodes,
            auth,
            probe,
            images,
            secrets: Arc::new(secret_box),
        },
        backends,
    );
    state
        .jobs
        .attach_lifecycle(&state.shutdown, state.tracker.clone());

    if state.config.auth.local.enabled
        && state.config.dev_user.is_none()
        && db::count_users(&state.db).await? == 0
    {
        let raw_bootstrap = state.local_auth.issue_bootstrap_token();
        let url = LocalAuthState::format_bootstrap_url(
            state.config.public_origin.as_deref(),
            &listen.to_string(),
            &raw_bootstrap,
        );
        tracing::warn!(
            bootstrap_url = %url,
            "No users exist yet. Open this one-time admin bootstrap URL (valid 1 hour; token is in the URL fragment and never logged by HTTP access logs):"
        );
    }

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
    if let Err(e) = state.hitl.ensure_warmed(&state.db).await {
        tracing::warn!(error = %e, "initial HITL pause cache warm-up failed; will retry on first check");
    }
    match labd::artifacts::startup_sweep_and_restore_reservations(&state).await {
        Ok(report) => {
            if report.expired_sessions > 0
                || report.unlinked_staging_files > 0
                || report.restored_reservations > 0
            {
                tracing::info!(
                    expired = report.expired_sessions,
                    aborted_r2 = report.aborted_r2_uploads,
                    unlinked_part = report.unlinked_staging_files,
                    restored_reservations = report.restored_reservations,
                    "completed artifact upload staging startup sweep"
                );
            }
        }
        Err(e) => tracing::warn!(error = %e, "artifact upload startup sweep failed"),
    }
    labd::artifacts::spawn_upload_reaper(state.clone());
    labd::lifecycle::init(&state).await?;
    let lifecycle_handle = labd::lifecycle::spawn(state.clone());
    state.tracker.spawn(async move {
        let _ = lifecycle_handle.await;
    });
    let netcond_handle = labd::netcond::spawn(state.clone());
    state.tracker.spawn(async move {
        let _ = netcond_handle.await;
    });
    if let Err(e) = labd::services::node_updates::recover_on_startup(&state).await {
        tracing::warn!(error = %e, "node update startup recovery failed");
    }
    labd::services::node_updates::spawn(&state);

    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("can't listen on {listen}"))?;
    tracing::info!("listening on http://{listen}");

    let shutdown = state.shutdown.clone();
    let shutdown_jobs = state.jobs.clone();
    axum::serve(
        listener,
        labd::app(state.clone()).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        tokio::select! {
            () = wait_for_signal() => {
                tracing::info!("shutting down");
                shutdown.cancel();
                shutdown_jobs.cancel_all();
            }
            () = shutdown.cancelled() => {
                tracing::warn!("shutdown triggered internally (e.g. leader lock lost)");
                shutdown_jobs.cancel_all();
            }
        }
    })
    .await?;

    // Cancel all active jobs and drain every tracked background task before closing the DB pool.
    state.jobs.cancel_all();
    state.tracker.close();
    let drain_timeout = if fenced.load(Ordering::SeqCst) {
        std::time::Duration::from_secs(10)
    } else {
        std::time::Duration::from_secs(30)
    };
    if tokio::time::timeout(drain_timeout, state.tracker.wait())
        .await
        .is_err()
    {
        tracing::warn!(
            timeout_secs = drain_timeout.as_secs(),
            remaining = state.tracker.len(),
            "timed out waiting for background tasks to drain on shutdown"
        );
    }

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
    use labd::storage::migrate::NoDomains;
    if !rustix::process::geteuid().is_root() {
        anyhow::bail!(
            "migrate-storage must run as root (it copies files owned by labd, and changes labd.toml); stop labd, then run `sudo labd migrate-storage ...` (add --dry-run to see the plan first)"
        );
    }
    if !req.config_path.is_file() {
        anyhow::bail!(
            "{} doesn't exist; migrate-storage changes the config file, so pass the one labd uses with --config",
            req.config_path.display()
        );
    }
    let mut out = std::io::stdout();
    labd::storage::migrate::run(
        &req,
        &config,
        &labd::storage::fs::RealFs,
        &NoDomains,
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

/// `labd node join-token create`: mint a one-time worker join token directly in PostgreSQL.
async fn run_node_cmd(cmd: NodeCmd, config: Config) -> anyhow::Result<()> {
    let db = db::open(&config.database_url)
        .await
        .context("can't open PostgreSQL database")?;
    let mut out = std::io::stdout();
    let res = match cmd {
        NodeCmd::JoinToken {
            command:
                JoinTokenCmd::Create {
                    name,
                    user,
                    ttl_minutes,
                },
        } => {
            if !(1..=1440).contains(&ttl_minutes) {
                anyhow::bail!("--ttl-minutes must be between 1 and 1440 (default 15)");
            }
            let suggested = name.as_deref().map(str::trim).filter(|s| !s.is_empty());
            if let Some(n) = suggested
                && n.len() > 64
            {
                anyhow::bail!("--name must be at most 64 characters");
            }
            let creator = if let Some(raw_email) = user {
                let email = raw_email.trim().to_lowercase();
                if email.is_empty() || !email.contains('@') {
                    anyhow::bail!("--user must be an email address, e.g. admin@example.com");
                }
                let display = email.split('@').next().unwrap_or(&email).to_owned();
                let (u, _) = db::upsert_user(&db, &email, &display).await?;
                u
            } else {
                db::first_admin(&db).await?.ok_or_else(|| {
                    anyhow::anyhow!(
                        "no admin user exists yet; pass --user <admin@example.com> or complete initial setup first"
                    )
                })?
            };
            let (rec, secret) = db::create_join_token(
                &db,
                creator.id,
                suggested,
                None,
                i64::from(ttl_minutes) * 60,
            )
            .await?;
            db::audit(
                &db,
                Some(&creator),
                "node.join_token.create",
                "node_join_token",
                Some(rec.id.to_string()),
                serde_json::json!({
                    "auth_method": "host_cli",
                    "token_prefix": rec.token_prefix,
                    "suggested_name": rec.suggested_name,
                    "ttl_minutes": ttl_minutes,
                }),
            )
            .await?;
            writeln!(
                out,
                "One-time worker join token created (save this secret — it will not be shown again):"
            )?;
            writeln!(out, "  id:          {}", rec.id)?;
            writeln!(out, "  prefix:      {}", rec.token_prefix)?;
            if let Some(sn) = &rec.suggested_name {
                writeln!(out, "  name:        {sn}")?;
            }
            writeln!(out, "  ttl_minutes: {ttl_minutes}")?;
            writeln!(out, "  token:       {secret}")?;
            writeln!(
                out,
                "\nEnroll on the worker host:\n  printf '%s\\n' '<token>' | lab-node join <controller-url> --token-stdin"
            )?;
            Ok(())
        }
        NodeCmd::Release {
            command: NodeReleaseCmd::Import { binary, minisig },
        } => {
            let filename = binary
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| anyhow::anyhow!("binary path must end with a valid UTF-8 filename"))?
                .to_owned();
            let minisig_bytes = tokio::fs::read(&minisig)
                .await
                .with_context(|| format!("failed to read minisig file {}", minisig.display()))?;
            let storage = Arc::new(labd::storage::Storage::new(
                &config,
                Arc::new(labd::storage::RealFs),
            ));
            let artifacts = labd::artifacts::build_artifact_store(&config, storage)
                .context("failed to initialize configured artifact store")?;
            let asset = labd::services::node_updates::store_node_release_from_paths(
                &db,
                &artifacts,
                &filename,
                &binary,
                &minisig_bytes,
                None,
            )
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            db::audit_system(
                &db,
                "node.release.upload",
                "node_release",
                Some(format!("v{}/{}", asset.version, asset.target_triple)),
                serde_json::json!({
                    "auth_method": "host_cli",
                    "version": asset.version,
                    "target_triple": asset.target_triple,
                    "filename": asset.filename,
                    "sha256": asset.sha256,
                    "size_bytes": asset.size_bytes,
                }),
            )
            .await?;
            writeln!(
                out,
                "Imported controller-hosted release {} (v{}, {}, {} bytes, sha256={}).",
                asset.filename, asset.version, asset.target_triple, asset.size_bytes, asset.sha256
            )?;
            Ok(())
        }
    };
    db.close().await;
    res
}

/// `labd user reset-password|reset-totp`: local host CLI account recovery.
async fn run_user_cmd(cmd: UserCmd, config: Config) -> anyhow::Result<()> {
    let db = db::open(&config.database_url)
        .await
        .context("can't open PostgreSQL database")?;
    let mut out = std::io::stdout();
    let res = match cmd {
        UserCmd::ResetPassword {
            email,
            password_stdin,
            link,
        } => {
            let pw = if link {
                None
            } else {
                labd::init::resolve_password_input(None, password_stdin)?
            };
            labd::init::reset_user_password(
                &db,
                &email,
                pw,
                link,
                config.public_origin.as_deref(),
                &mut out,
            )
            .await
            .map(|_| ())
        }
        UserCmd::ResetTotp { email } => labd::init::reset_user_totp(&db, &email, &mut out).await,
    };
    db.close().await;
    res
}
