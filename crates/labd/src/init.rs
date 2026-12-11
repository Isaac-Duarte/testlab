//! Host onboarding & recovery CLI helpers:
//! - `labd init [--all-in-one | --controller]` interactive/non-interactive bootstrap wizard
//!   generating `labd.toml`, a `0600` encryption key file, and optional loopback `lab-node`
//!   enrollment instructions (with `--dry-run` for previews and tests).
//! - `labd user reset-password <email>` and `labd user reset-totp <email>` host recovery tools.

use std::io::{IsTerminal as _, Read as _, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use lab_core::InvitePurpose;
use time::Duration;
use zeroize::Zeroizing;

use crate::auth_local::{hash_password, normalize_email, validate_password};
use crate::config::{Config, DEFAULT_CONFIG_PATH, DEFAULT_KEY_FILE};
use crate::db::{self, Db};
use crate::secrets::{KeyOrigin, SecretBox};

/// Deployment topology selected during `labd init`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitTopology {
    /// Single host running `labd` plus a co-located loopback `lab-node`.
    AllInOne,
    /// Pure central controller `labd` with remote `lab-node` workers joining over WSS.
    Controller,
}

/// Ingress / TLS exposure mode selected during `labd init`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ExposureMode {
    /// Bundled Caddy with automatic Let's Encrypt TLS on ports 80/443 (recommended default).
    Caddy,
    /// Bring-your-own reverse proxy terminating TLS in front of `127.0.0.1:7610`.
    ByoProxy,
    /// Tailscale HTTPS or private Tailnet access.
    Tailscale,
    /// Cloudflare Tunnel (`--profile cloudflared`).
    Cloudflared,
    /// Plain-HTTP LAN only (enables `allow_insecure_lan_cookie = true` with startup warning).
    LanHttp,
}

/// Options for `labd init`.
#[derive(Debug, Clone)]
pub struct InitOptions {
    pub topology: InitTopology,
    pub config_path: PathBuf,
    pub key_file: PathBuf,
    pub data_dir: PathBuf,
    pub database_url: String,
    pub listen: SocketAddr,
    pub public_origin: Option<String>,
    pub exposure: ExposureMode,
    pub dry_run: bool,
    pub force: bool,
    pub non_interactive: bool,
}

impl Default for InitOptions {
    fn default() -> Self {
        Self {
            topology: InitTopology::AllInOne,
            config_path: PathBuf::from(DEFAULT_CONFIG_PATH),
            key_file: PathBuf::from(DEFAULT_KEY_FILE),
            data_dir: PathBuf::from("/var/lib/testlab"),
            database_url: db::DEFAULT_DATABASE_URL.to_owned(),
            listen: SocketAddr::from(([127, 0, 0, 1], 7610)),
            public_origin: None,
            exposure: ExposureMode::Caddy,
            dry_run: false,
            force: false,
            non_interactive: false,
        }
    }
}

/// Outcome returned by [`run_init`] for structured assertions and logging.
#[derive(Debug, Clone)]
pub struct InitResult {
    pub config_toml: String,
    pub wrote_config: bool,
    pub key_origin: Option<KeyOrigin>,
}

fn prompt_line(prompt: &str, default: &str) -> anyhow::Result<String> {
    let mut stderr = std::io::stderr();
    if default.is_empty() {
        write!(stderr, "{prompt}: ")?;
    } else {
        write!(stderr, "{prompt} [{default}]: ")?;
    }
    stderr.flush()?;
    let mut buf = String::new();
    std::io::stdin().read_line(&mut buf)?;
    let trimmed = buf.trim();
    if trimmed.is_empty() {
        Ok(default.to_owned())
    } else {
        Ok(trimmed.to_owned())
    }
}

fn extract_host_from_origin(origin: &str) -> Option<String> {
    let rest = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))?;
    let host = rest.split('/').next()?.trim();
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// Render a validated `labd.toml` document from [`InitOptions`].
pub fn render_init_toml(opts: &InitOptions) -> anyhow::Result<String> {
    let listen_str = opts.listen.to_string();
    let mut allowed_hosts = vec![listen_str.clone()];
    if let Some(origin) = opts
        .public_origin
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && let Some(host) = extract_host_from_origin(origin)
        && !allowed_hosts.iter().any(|h| h.eq_ignore_ascii_case(&host))
    {
        allowed_hosts.insert(0, host);
    }

    let allow_insecure_lan = opts.exposure == ExposureMode::LanHttp;
    let hosts_toml = allowed_hosts
        .iter()
        .map(|h| format!("{h:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    let origin_line = match opts
        .public_origin
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(o) => format!("public_origin = {:?}\n", o.trim_end_matches('/')),
        None => "# public_origin = \"https://testlab.example.com\"\n".to_owned(),
    };
    let mode_comment = match opts.topology {
        InitTopology::AllInOne => "all-in-one (co-located labd + loopback lab-node)",
        InitTopology::Controller => "controller (remote lab-node workers over WSS)",
    };

    let toml_text = format!(
        "# Generated by `labd init` ({mode_comment})\n\
         listen = {listen:?}\n\
         database_url = {db_url:?}\n\
         data_dir = {data_dir:?}\n\
         key_file = {key_file:?}\n\
         allowed_hosts = [{hosts_toml}]\n\
         {origin_line}\
         trusted_proxies = [\"127.0.0.0/8\", \"::1/128\", \"172.16.0.0/12\"]\n\
         guacd_addr = \"127.0.0.1:4822\"\n\
         \n\
         [auth.local]\n\
         enabled = true\n\
         session_ttl_hours = 168\n\
         allow_insecure_lan_cookie = {allow_insecure_lan}\n\
         totp_issuer = \"Testlab\"\n",
        listen = listen_str,
        db_url = opts.database_url,
        data_dir = opts.data_dir.to_string_lossy(),
        key_file = opts.key_file.to_string_lossy(),
    );

    // Self-check: generated TOML must always parse and validate cleanly.
    let parsed = Config::from_toml(&toml_text).context("generated labd.toml failed to parse")?;
    parsed
        .validate()
        .context("generated labd.toml failed validation")?;
    Ok(toml_text)
}

/// Execute the `labd init` wizard (interactive when attached to a terminal unless
/// `opts.non_interactive` or `opts.dry_run` is set).
pub fn run_init(mut opts: InitOptions, out: &mut dyn Write) -> anyhow::Result<InitResult> {
    if !opts.non_interactive && !opts.dry_run && std::io::stdin().is_terminal() {
        opts.database_url = prompt_line("PostgreSQL database_url", &opts.database_url)?;
        let data_s = prompt_line("Data directory", &opts.data_dir.to_string_lossy())?;
        opts.data_dir = PathBuf::from(data_s);
        let default_origin = opts.public_origin.clone().unwrap_or_default();
        let entered_origin = prompt_line(
            "Public origin (e.g. https://testlab.example.com, leave empty for local)",
            &default_origin,
        )?;
        opts.public_origin = (!entered_origin.trim().is_empty()).then_some(entered_origin);
    }

    let config_toml = render_init_toml(&opts)?;

    if opts.dry_run {
        writeln!(out, "# Dry run — no files were written.")?;
        writeln!(out, "# Target config: {}", opts.config_path.display())?;
        writeln!(out, "# Target key file (0600): {}", opts.key_file.display())?;
        writeln!(out)?;
        writeln!(out, "{config_toml}")?;
        print_next_steps(&opts, out)?;
        return Ok(InitResult {
            config_toml,
            wrote_config: false,
            key_origin: None,
        });
    }

    if opts.config_path.exists() && !opts.force {
        bail!(
            "{} already exists (pass --force to overwrite or --dry-run to preview)",
            opts.config_path.display()
        );
    }

    if let Some(parent) = opts.config_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("can't create config directory {}", parent.display()))?;
    }
    write_config_file(&opts.config_path, &config_toml)?;
    let (_, key_origin) = SecretBox::load_or_create(&opts.key_file)?;

    writeln!(out, "Wrote configuration: {}", opts.config_path.display())?;
    match key_origin {
        KeyOrigin::Created => writeln!(
            out,
            "Generated 0600 encryption key: {} (back this up with PostgreSQL!)",
            opts.key_file.display()
        )?,
        KeyOrigin::Loaded => writeln!(
            out,
            "Verified existing encryption key: {}",
            opts.key_file.display()
        )?,
    }
    writeln!(out)?;
    print_next_steps(&opts, out)?;

    Ok(InitResult {
        config_toml,
        wrote_config: true,
        key_origin: Some(key_origin),
    })
}

fn write_config_file(path: &Path, contents: &str) -> anyhow::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o640);
    }
    let mut f = opts
        .open(path)
        .with_context(|| format!("can't write config file {}", path.display()))?;
    f.write_all(contents.as_bytes())?;
    f.sync_all()?;
    Ok(())
}

fn print_next_steps(opts: &InitOptions, out: &mut dyn Write) -> anyhow::Result<()> {
    writeln!(out, "Next steps:")?;
    writeln!(
        out,
        "  1. Start labd: `labd --config {}` (first boot prints a one-time `#token=...` admin bootstrap link).",
        opts.config_path.display()
    )?;
    match opts.exposure {
        ExposureMode::Caddy => writeln!(
            out,
            "  2. Front {} with bundled Caddy (`deploy/labd.Caddyfile`) for automatic HTTPS.",
            opts.listen
        )?,
        ExposureMode::ByoProxy => writeln!(
            out,
            "  2. Point your TLS reverse proxy at http://{} and preserve Host + X-Forwarded-For/Proto.",
            opts.listen
        )?,
        ExposureMode::Tailscale => writeln!(
            out,
            "  2. Run `tailscale serve --bg http://{}` to expose Testlab over Tailscale HTTPS.",
            opts.listen
        )?,
        ExposureMode::Cloudflared => writeln!(
            out,
            "  2. Point `cloudflared` at http://{} (and optionally configure `[auth.cloudflare_access]`).",
            opts.listen
        )?,
        ExposureMode::LanHttp => writeln!(
            out,
            "  2. WARNING: `allow_insecure_lan_cookie = true` is enabled for plain-HTTP LAN only. Switch to HTTPS before exposing outside your LAN."
        )?,
    }
    if opts.topology == InitTopology::AllInOne {
        writeln!(
            out,
            "  3. Enroll the co-located worker node over loopback:\n     \
             a) Mint a join token in the Web UI (Nodes -> Add Node) or CLI.\n     \
             b) Run: `lab-node join http://{} --token labjoin_...`",
            opts.listen
        )?;
    } else {
        let target = opts
            .public_origin
            .as_deref()
            .unwrap_or("https://<your-testlab-host>");
        writeln!(
            out,
            "  3. Enroll remote worker nodes with: `lab-node join {target} --token labjoin_...`"
        )?;
    }
    Ok(())
}

// ===========================================================================
// Host CLI recovery commands (`labd user reset-password` / `reset-totp`)
// ===========================================================================

/// Read a new password either from an explicit value, `--password-stdin`, or an interactive
/// non-echoing `rpassword` prompt (strictly gated on `IsTerminal`).
pub fn resolve_password_input(
    explicit: Option<String>,
    from_stdin: bool,
) -> anyhow::Result<Option<Zeroizing<String>>> {
    if let Some(p) = explicit {
        return Ok(Some(Zeroizing::new(p)));
    }
    if from_stdin {
        let mut buf = Zeroizing::new(String::new());
        std::io::stdin().read_to_string(&mut buf)?;
        let trimmed = buf.trim_end_matches(&['\r', '\n'][..]).to_owned();
        if trimmed.is_empty() {
            bail!("--password-stdin received an empty password");
        }
        return Ok(Some(Zeroizing::new(trimmed)));
    }
    if std::io::stdin().is_terminal() {
        let p1 = Zeroizing::new(rpassword::prompt_password("New password (min 12 chars): ")?);
        let p2 = Zeroizing::new(rpassword::prompt_password("Confirm new password: ")?);
        if *p1 != *p2 {
            bail!("passwords did not match");
        }
        return Ok(Some(p1));
    }
    Ok(None)
}

/// Host CLI recovery: reset a user's password directly (or emit a single-use `#token=...`
/// password-reset link when `password` is `None` or `issue_link` is `true`), revoking all
/// active sessions in PostgreSQL.
pub async fn reset_user_password(
    db: &Db,
    email: &str,
    password: Option<Zeroizing<String>>,
    issue_link: bool,
    public_origin: Option<&str>,
    out: &mut dyn Write,
) -> anyhow::Result<Option<String>> {
    let email = normalize_email(email).map_err(|e| anyhow::anyhow!("{e}"))?;
    let Some(record) = db::get_user_auth_record_by_login(db, &email).await? else {
        bail!("no user found with email {email:?}");
    };

    if issue_link || password.is_none() {
        let expires_at = db::now() + Duration::hours(24);
        let (invite, raw_token) = db::create_invite(
            db,
            &record.user.login,
            record.user.role,
            InvitePurpose::PasswordReset,
            record.user.id,
            expires_at,
        )
        .await?;
        let sessions_revoked = db::revoke_sessions_for_user(db, record.user.id).await?;
        db::audit(
            db,
            Some(&record.user),
            "user.reset_password",
            "user",
            Some(record.user.id.to_string()),
            serde_json::json!({
                "auth_method": "host_cli",
                "mode": "link",
                "login": record.user.login,
                "invite_id": invite.id,
                "sessions_revoked": sessions_revoked,
            }),
        )
        .await?;
        let url = match public_origin {
            Some(origin) => format!(
                "{}/reset-password#token={raw_token}",
                origin.trim_end_matches('/')
            ),
            None => format!("/reset-password#token={raw_token}"),
        };
        writeln!(
            out,
            "Issued 24h single-use password reset link for {} (revoked {sessions_revoked} session(s)):",
            record.user.login
        )?;
        writeln!(out, "  url:   {url}")?;
        writeln!(out, "  token: {raw_token}")?;
        return Ok(Some(raw_token));
    }

    let raw_pw = password.expect("checked above");
    validate_password(&raw_pw).map_err(|e| anyhow::anyhow!("{e}"))?;
    let hash = hash_password((*raw_pw).clone())
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    db::set_user_password_hash(db, record.user.id, &hash).await?;
    let sessions_revoked = db::revoke_sessions_for_user(db, record.user.id).await?;
    db::audit(
        db,
        Some(&record.user),
        "user.reset_password",
        "user",
        Some(record.user.id.to_string()),
        serde_json::json!({
            "auth_method": "host_cli",
            "mode": "direct",
            "login": record.user.login,
            "sessions_revoked": sessions_revoked,
        }),
    )
    .await?;
    writeln!(
        out,
        "Password updated for {} (revoked {sessions_revoked} active session(s)).",
        record.user.login
    )?;
    Ok(None)
}

/// Host CLI recovery: clear a user's TOTP 2FA secret and recovery codes and revoke all active sessions.
pub async fn reset_user_totp(db: &Db, email: &str, out: &mut dyn Write) -> anyhow::Result<()> {
    let email = normalize_email(email).map_err(|e| anyhow::anyhow!("{e}"))?;
    let Some(record) = db::get_user_auth_record_by_login(db, &email).await? else {
        bail!("no user found with email {email:?}");
    };
    db::clear_user_totp(db, record.user.id).await?;
    let sessions_revoked = db::revoke_sessions_for_user(db, record.user.id).await?;
    db::audit(
        db,
        Some(&record.user),
        "user.reset_totp",
        "user",
        Some(record.user.id.to_string()),
        serde_json::json!({
            "auth_method": "host_cli",
            "login": record.user.login,
            "sessions_revoked": sessions_revoked,
        }),
    )
    .await?;
    writeln!(
        out,
        "Cleared TOTP 2FA and recovery codes for {} (revoked {sessions_revoked} active session(s)).",
        record.user.login
    )?;
    Ok(())
}
