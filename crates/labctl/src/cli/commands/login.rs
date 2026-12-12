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

/// Drop guard that removes a temporary file unless disarmed after a successful atomic rename.
struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Write `config_path` atomically with mode `0600` (temp file + rename), refusing symlinks and
/// never chmodding pre-existing parent directories.
pub fn write_config_0600(path: &Path, cfg: &SavedConfig) -> ClientResult<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(ClientError::local(
                format!(
                    "Refusing to write credentials through symlink {}",
                    path.display()
                ),
                Some("Remove the symlink or pass a regular file path with --config."),
            ));
        }
        Ok(meta) if meta.is_dir() => {
            return Err(ClientError::local(
                format!("Config path {} is a directory", path.display()),
                Some("Pass a file path with --config."),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(ClientError::local(
                format!("Failed inspecting config path {}: {e}", path.display()),
                None,
            ));
        }
    }

    let parent_dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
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
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).map_err(
                |e| {
                    ClientError::local(
                        format!(
                            "Failed setting 0700 permissions on config directory {}: {e}",
                            parent.display()
                        ),
                        None,
                    )
                },
            )?;
        }
    }

    let body = toml::to_string_pretty(cfg)
        .map_err(|e| ClientError::local(format!("Failed serializing labctl config: {e}"), None))?;

    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.toml");
    let tmp_path = parent_dir.join(format!(
        ".{base_name}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let mut guard = TempFileGuard::new(tmp_path.clone());

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp_path).map_err(|e| {
        ClientError::local(
            format!(
                "Failed creating temp config file {}: {e}",
                tmp_path.display()
            ),
            None,
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        // Enforce 0600 explicitly regardless of process umask, and propagate any error.
        f.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| {
                ClientError::local(
                    format!(
                        "Failed setting 0600 permissions on temp config file {}: {e}",
                        tmp_path.display()
                    ),
                    None,
                )
            })?;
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
    drop(f);

    std::fs::rename(&tmp_path, path).map_err(|e| {
        ClientError::local(
            format!("Failed replacing config file {}: {e}", path.display()),
            None,
        )
    })?;
    guard.disarm();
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_saved() -> SavedConfig {
        SavedConfig {
            url: "https://testlab.example.com".into(),
            token: "lab_unit_secret".into(),
            cf_access_client_id: None,
            cf_access_client_secret: None,
            ca_cert: None,
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_config_0600_preserves_existing_parent_refuses_symlinks_and_replaces_atomically() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let dir = tempfile::tempdir().unwrap();
        let existing_parent = dir.path().join("shared-dir");
        std::fs::create_dir(&existing_parent).unwrap();
        std::fs::set_permissions(&existing_parent, std::fs::Permissions::from_mode(0o755)).unwrap();

        // 1. Pre-existing parent directory keeps its 0755 permissions; file is 0600.
        let cfg_in_existing = existing_parent.join("config.toml");
        write_config_0600(&cfg_in_existing, &sample_saved()).unwrap();
        let parent_mode = std::fs::metadata(&existing_parent)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            parent_mode, 0o755,
            "must not chmod pre-existing parent directory"
        );
        let file_mode = std::fs::metadata(&cfg_in_existing)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);

        // 2. Newly created parent directory gets 0700 and file gets 0600.
        let new_parent = dir.path().join("fresh-dir");
        let cfg_in_new = new_parent.join("config.toml");
        write_config_0600(&cfg_in_new, &sample_saved()).unwrap();
        let new_parent_mode = std::fs::metadata(&new_parent).unwrap().permissions().mode() & 0o777;
        assert_eq!(new_parent_mode, 0o700);
        let new_file_mode = std::fs::metadata(&cfg_in_new).unwrap().permissions().mode() & 0o777;
        assert_eq!(new_file_mode, 0o600);

        // 3. Overwriting an existing 0644 file atomically restores 0600.
        std::fs::set_permissions(&cfg_in_new, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_config_0600(&cfg_in_new, &sample_saved()).unwrap();
        let replaced_mode = std::fs::metadata(&cfg_in_new).unwrap().permissions().mode() & 0o777;
        assert_eq!(replaced_mode, 0o600);

        // 4. Symlink target is refused and the underlying file is never touched.
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, "original-content").unwrap();
        let link = existing_parent.join("symlink.toml");
        symlink(&victim, &link).unwrap();
        let err = write_config_0600(&link, &sample_saved()).unwrap_err();
        assert!(
            err.message().contains("symlink"),
            "expected symlink refusal, got: {}",
            err.message()
        );
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "original-content"
        );
    }
}
