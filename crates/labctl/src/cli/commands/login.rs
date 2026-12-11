//! `labctl login <url>`: configure `~/.config/labctl/config.toml` (`0600`) and verify `/api/me`.
//!
//! Supports `--token`, `--token-stdin`, and interactive non-echoing `rpassword` prompting (gated
//! strictly on `IsTerminal`).

use std::io::{IsTerminal as _, Read as _, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::client::{Client, ClientAuth, ClientError, ClientResult};

/// Parameters for `labctl login <url>`.
#[derive(Debug, Clone)]
pub struct LoginArgs {
    pub url: String,
    pub token: Option<String>,
    pub token_stdin: bool,
    pub cf_client_id: Option<String>,
    pub cf_client_secret: Option<String>,
    pub ca_cert: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub json: bool,
}

/// TOML payload persisted to `~/.config/labctl/config.toml` (mode `0600`).
#[derive(Debug, Serialize)]
pub struct SavedConfig {
    url: String,
    token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cf_access_client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cf_access_client_secret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ca_cert: Option<PathBuf>,
}

/// Default config path (`$XDG_CONFIG_HOME/labctl/config.toml` or `~/.config/labctl/config.toml`).
pub fn default_config_path() -> ClientResult<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .ok_or_else(|| {
            ClientError::local(
                "Could not determine home directory for labctl config",
                Some("Set HOME or XDG_CONFIG_HOME, or pass --config <path>."),
            )
        })?;
    Ok(base.join("labctl").join("config.toml"))
}

/// Validate a target server URL (`http://` or `https://`).
pub fn normalize_server_url(raw: &str) -> ClientResult<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return Err(ClientError::local(
            format!("Invalid Testlab URL {raw:?}"),
            Some(
                "Pass a full http:// or https:// URL, e.g. `labctl login https://testlab.example.com`.",
            ),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Read the API token from `--token`, `--token-stdin`, or an interactive `rpassword` prompt.
fn resolve_token(explicit: Option<String>, token_stdin: bool) -> ClientResult<String> {
    if let Some(t) = explicit
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        return Ok(t);
    }
    if token_stdin {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf).map_err(|e| {
            ClientError::local(format!("Failed reading token from stdin: {e}"), None)
        })?;
        let tok = buf.trim().to_owned();
        if tok.is_empty() {
            return Err(ClientError::local(
                "No API token received on stdin",
                Some("Pipe a `lab_...` API token to stdin, or pass `--token`."),
            ));
        }
        return Ok(tok);
    }
    if std::io::stdin().is_terminal() {
        let tok = rpassword::prompt_password("API token (lab_...): ")
            .map_err(|e| ClientError::local(format!("Failed reading API token: {e}"), None))?
            .trim()
            .to_owned();
        if tok.is_empty() {
            return Err(ClientError::local(
                "API token must not be empty",
                Some(
                    "Mint a scoped Bearer token in the Testlab web portal (Account -> API tokens).",
                ),
            ));
        }
        return Ok(tok);
    }
    Err(ClientError::local(
        "API token is required in non-interactive mode",
        Some("Pass `--token <secret>`, `--token-stdin`, or set `LABCTL_TOKEN`."),
    ))
}

/// Write `config_path` with mode `0600` (and parent dir `0700` on Unix).
pub fn write_config_0600(path: &Path, cfg: &SavedConfig) -> ClientResult<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| {
            ClientError::local(
                format!("Failed creating config directory {}: {e}", parent.display()),
                None,
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let body = toml::to_string_pretty(cfg)
        .map_err(|e| ClientError::local(format!("Failed serializing labctl config: {e}"), None))?;

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut f = opts.open(path).map_err(|e| {
        ClientError::local(
            format!("Failed writing config file {}: {e}", path.display()),
            None,
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        // Enforce 0600 even when overwriting a pre-existing file with looser permissions.
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    f.write_all(body.as_bytes()).map_err(|e| {
        ClientError::local(
            format!("Failed writing config file {}: {e}", path.display()),
            None,
        )
    })?;
    f.sync_all().map_err(|e| {
        ClientError::local(
            format!("Failed syncing config file {}: {e}", path.display()),
            None,
        )
    })?;
    Ok(())
}

/// Execute `labctl login <url>`: verify `/api/me` and persist `0600` config.
pub async fn run_login(args: LoginArgs, out: &mut dyn Write) -> ClientResult<i32> {
    let url = normalize_server_url(&args.url)?;
    let token = resolve_token(args.token, args.token_stdin)?;
    let config_path = match args.config_path {
        Some(p) => p,
        None => default_config_path()?,
    };

    let client = Client::with_auth(
        &url,
        ClientAuth {
            token: Some(token.clone()),
            cf_client_id: args.cf_client_id.clone(),
            cf_client_secret: args.cf_client_secret.clone(),
            ca_cert: args.ca_cert.clone(),
        },
    )?;

    // Verify credentials against `/api/me` before saving anything to disk.
    let (user, _raw) = client.me().await?;

    let saved = SavedConfig {
        url: url.clone(),
        token,
        cf_access_client_id: args.cf_client_id,
        cf_access_client_secret: args.cf_client_secret,
        ca_cert: args.ca_cert,
    };
    write_config_0600(&config_path, &saved)?;

    if args.json {
        let payload = serde_json::json!({
            "url": url,
            "config_path": config_path.display().to_string(),
            "user": user,
        });
        let s = serde_json::to_string_pretty(&payload).unwrap_or_default() + "\n";
        let _ = out.write_all(s.as_bytes());
    } else {
        let _ = writeln!(
            out,
            "Logged in as {} ({:?}) on {url}.",
            user.login, user.role
        );
        let _ = writeln!(
            out,
            "Saved credentials (mode 0600) to {}.",
            config_path.display()
        );
    }
    Ok(0)
}
