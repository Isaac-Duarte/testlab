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
use std::path::{Path, PathBuf};

pub use args::{
    Cli, Command, MediaCommand, NodeCommand, PackCommand, PackProfileCommand, RunbookCommand,
    SoftwareCommand,
};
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
pub use commands::packs::{parse_kv, resolve_pack, resolve_pack_profile, resolve_runbook};
pub use commands::{BUILD_WAIT_TIMEOUT, WAIT_TIMEOUT};

use crate::client::{Client, ClientAuth, DEFAULT_URL};
use crate::doctor::probe;
use commands::Context;

/// Optional user config file at `~/.config/labctl/config.toml` (mode 0600).
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
struct UserConfig {
    url: Option<String>,
    token: Option<String>,
    cf_access_client_id: Option<String>,
    cf_access_client_secret: Option<String>,
    ca_cert: Option<PathBuf>,
}

fn load_user_config_from(path: &Path) -> Result<UserConfig, crate::client::ClientError> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).map_err(|e| {
            crate::client::ClientError::local(
                format!("Invalid TOML in {}: {e}", path.display()),
                Some("Fix or remove the file, or re-run `labctl login <url>`."),
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(UserConfig::default()),
        Err(e) => Err(crate::client::ClientError::local(
            format!("Couldn't read {}: {e}", path.display()),
            Some("Check file permissions on your labctl config file."),
        )),
    }
}

fn load_user_config() -> Result<UserConfig, crate::client::ClientError> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    let Some(path) = base.map(|d| d.join("labctl").join("config.toml")) else {
        return Ok(UserConfig::default());
    };
    load_user_config_from(&path)
}

/// Read `labd.toml` for `labctl doctor`, distinguishing missing files (`NotFound`) from
/// permission/read failures (`EACCES`, etc.) so unreadable configs never produce false warnings.
fn read_labd_config(path: &Path) -> (String, Option<String>) {
    match std::fs::read_to_string(path) {
        Ok(text) => (text, None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (String::new(), None),
        Err(e) => (String::new(), Some(format!("{}: {e}", path.display()))),
    }
}

/// Normalized `(scheme, host, port)` origin tuple for comparing two HTTP(S) URLs.
fn normalized_origin(raw: &str) -> Option<(String, String, u16)> {
    let parsed = reqwest::Url::parse(raw.trim()).ok()?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    let host = parsed.host_str()?.to_ascii_lowercase();
    let port = parsed.port_or_known_default()?;
    Some((scheme, host, port))
}

pub(crate) fn origins_match(a: &str, b: &str) -> bool {
    match (normalized_origin(a), normalized_origin(b)) {
        (Some(oa), Some(ob)) => oa == ob,
        _ => false,
    }
}

fn resolve_connection(cli: &Cli, file_cfg: UserConfig) -> (String, ClientAuth) {
    let cli_url = cli
        .url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let cfg_url = file_cfg
        .url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let url = cli_url
        .or_else(|| cfg_url.clone())
        .unwrap_or_else(|| DEFAULT_URL.to_owned());

    // Only attach saved credentials from `config.toml` when the target URL's normalized origin
    // matches `file_cfg.url`, preventing credential leakage to unrelated `--url` hosts.
    let use_saved_creds = cfg_url
        .as_deref()
        .is_some_and(|saved| origins_match(&url, saved));
    let auth = ClientAuth {
        token: cli
            .token
            .clone()
            .or_else(|| use_saved_creds.then_some(file_cfg.token).flatten()),
        cf_client_id: cli.cf_client_id.clone().or_else(|| {
            use_saved_creds
                .then_some(file_cfg.cf_access_client_id)
                .flatten()
        }),
        cf_client_secret: cli.cf_client_secret.clone().or_else(|| {
            use_saved_creds
                .then_some(file_cfg.cf_access_client_secret)
                .flatten()
        }),
        ca_cert: file_cfg.ca_cert,
    };
    (url, auth)
}

fn build_client(cli: &Cli) -> Result<Client, crate::client::ClientError> {
    let (url, auth) = resolve_connection(cli, load_user_config()?);
    Client::with_auth(&url, auth)
}

fn render_cli_error(e: &crate::client::ClientError) -> String {
    let mut out = format!("error: {}\n", e.message());
    if let Some(hint) = e.hint() {
        let cli_hint = match hint.as_str() {
            lab_mcp::helpers::LIST_MACHINES_HINT => "Run `labctl machines` to list names and ids.",
            lab_mcp::helpers::LIST_IMAGES_HINT => "Run `labctl images` to list names and ids.",
            other => other,
        };
        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("  hint: {cli_hint}\n"));
    }
    if matches!(e, crate::client::ClientError::Api { status: 401, .. }) {
        out.push_str(
            "  note: pass an API token with --token / LABCTL_TOKEN (plus CF_ACCESS_CLIENT_ID and CF_ACCESS_CLIENT_SECRET when behind Cloudflare Access), or run labd in dev mode. See `labctl --help`.\n",
        );
    }
    out
}

/// Run a parsed [`Cli`] command and return the process exit code.
pub async fn run(cli: Cli, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    run_inner(cli, false, out, err).await
}

/// Run a parsed [`Cli`] command treating stdin as non-interactive (even under a TTY) and return
/// the process exit code.
pub async fn run_non_interactive(cli: Cli, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    run_inner(cli, true, out, err).await
}

async fn run_inner(
    cli: Cli,
    non_interactive: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    if let Command::Doctor { data_dir, config } = &cli.command {
        let user_cfg = match load_user_config() {
            Ok(cfg) => cfg,
            Err(e) => {
                let _ = err.write_all(render_cli_error(&e).as_bytes());
                UserConfig::default()
            }
        };
        let (labd_url, auth) = resolve_connection(&cli, user_cfg);
        let (text, config_error) = read_labd_config(config);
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
            labd_url,
            cf_team_domain: probe::cf_team_domain_from_toml(&text),
            ca_cert: auth.ca_cert,
            config_error,
        };
        return Box::pin(commands::host::run_doctor(&opts, cli.json, out)).await;
    }
    if let Command::MigrateStorage { args } = &cli.command {
        return commands::host::exec_migrate(args, err);
    }
    if let Command::Login {
        url,
        token_stdin,
        ca_cert,
        config,
    } = &cli.command
    {
        let args = commands::login::LoginArgs {
            url: url.clone(),
            token: cli.token.clone(),
            token_stdin: *token_stdin,
            cf_client_id: cli.cf_client_id.clone(),
            cf_client_secret: cli.cf_client_secret.clone(),
            ca_cert: ca_cert.clone(),
            config_path: config.clone(),
            json: cli.json,
        };
        return match Box::pin(commands::login::run_login(args, out)).await {
            Ok(code) => code,
            Err(e) => {
                let _ = err.write_all(render_cli_error(&e).as_bytes());
                1
            }
        };
    }
    if let Command::Mcp { prefix, profile } = &cli.command {
        let parsed_profile = match profile.parse::<lab_core::McpProfile>() {
            Ok(p) => p,
            Err(msg) => {
                let _ = writeln!(err, "error: {msg}");
                return 1;
            }
        };
        let config = match crate::mcp::McpConfig::new(prefix.clone()) {
            Ok(c) => c.with_profile(parsed_profile),
            Err(e) => {
                let _ = err.write_all(render_cli_error(&e).as_bytes());
                return 1;
            }
        };
        let client = match build_client(&cli) {
            Ok(c) => c,
            Err(e) => {
                let _ = err.write_all(render_cli_error(&e).as_bytes());
                return 1;
            }
        };
        return match Box::pin(crate::mcp::serve_stdio(client, config)).await {
            Ok(()) => 0,
            Err(e) => {
                let _ = writeln!(err, "error: MCP server I/O error: {e}");
                1
            }
        };
    }
    let client = match build_client(&cli) {
        Ok(c) => c,
        Err(e) => {
            let _ = err.write_all(render_cli_error(&e).as_bytes());
            return 1;
        }
    };
    let mut ctx = Context {
        client: &client,
        json: cli.json,
        non_interactive,
        out,
        err,
    };
    match Box::pin(commands::dispatch_api(&mut ctx, cli.command)).await {
        Ok(code) => code,
        Err(e) => {
            let _ = ctx.err.write_all(render_cli_error(&e).as_bytes());
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::*;

    fn prod_config() -> UserConfig {
        UserConfig {
            url: Some("https://testlab.example.com".into()),
            token: Some("lab_prod_secret".into()),
            cf_access_client_id: Some("cf-id-prod".into()),
            cf_access_client_secret: Some("cf-secret-prod".into()),
            ca_cert: None,
        }
    }

    #[test]
    fn explicit_default_url_overrides_config_toml_and_isolates_creds() {
        let cli = Cli::try_parse_from(["labctl", "--url", DEFAULT_URL, "me"]).unwrap();
        let (url, auth) = resolve_connection(&cli, prod_config());
        assert_eq!(url, DEFAULT_URL);
        assert!(
            auth.token.is_none(),
            "saved prod token must not attach to --url {DEFAULT_URL}"
        );
        assert!(auth.cf_client_id.is_none());
        assert!(auth.cf_client_secret.is_none());
    }

    #[test]
    fn omitted_url_uses_config_toml_and_attaches_saved_creds() {
        let cli = Cli::try_parse_from(["labctl", "me"]).unwrap();
        let (url, auth) = resolve_connection(&cli, prod_config());
        assert_eq!(url, "https://testlab.example.com");
        assert_eq!(auth.token.as_deref(), Some("lab_prod_secret"));
        assert_eq!(auth.cf_client_id.as_deref(), Some("cf-id-prod"));
        assert_eq!(auth.cf_client_secret.as_deref(), Some("cf-secret-prod"));
    }

    #[test]
    fn omitted_url_and_empty_config_falls_back_to_default_url() {
        let cli = Cli::try_parse_from(["labctl", "me"]).unwrap();
        let (url, auth) = resolve_connection(&cli, UserConfig::default());
        assert_eq!(url, DEFAULT_URL);
        assert!(auth.token.is_none());
    }

    #[test]
    fn normalized_origin_match_loads_saved_creds_and_rejects_mismatched_origin() {
        // Same origin (uppercase host, explicit default port 443, trailing slash) -> loads saved creds.
        let same =
            Cli::try_parse_from(["labctl", "--url", "https://TESTLAB.EXAMPLE.COM:443/", "me"])
                .unwrap();
        let (_, auth) = resolve_connection(&same, prod_config());
        assert_eq!(auth.token.as_deref(), Some("lab_prod_secret"));
        assert_eq!(auth.cf_client_id.as_deref(), Some("cf-id-prod"));
        assert_eq!(auth.cf_client_secret.as_deref(), Some("cf-secret-prod"));

        // Different scheme (http vs https) -> must NOT attach saved creds.
        let diff_scheme =
            Cli::try_parse_from(["labctl", "--url", "http://testlab.example.com", "me"]).unwrap();
        let (_, auth) = resolve_connection(&diff_scheme, prod_config());
        assert!(auth.token.is_none());
        assert!(auth.cf_client_id.is_none());
        assert!(auth.cf_client_secret.is_none());

        // Different host -> must NOT attach saved creds, but explicit CLI flags still apply.
        let diff_host = Cli::try_parse_from([
            "labctl",
            "--url",
            "https://staging.example.com",
            "--token",
            "lab_staging",
            "me",
        ])
        .unwrap();
        let (url, auth) = resolve_connection(&diff_host, prod_config());
        assert_eq!(url, "https://staging.example.com");
        assert_eq!(auth.token.as_deref(), Some("lab_staging"));
        assert!(auth.cf_client_id.is_none());
        assert!(auth.cf_client_secret.is_none());
    }

    #[tokio::test]
    async fn cross_origin_cli_url_never_sends_saved_credentials_over_http() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::http::{HeaderMap, StatusCode};
        use axum::{Router, routing::get};

        let leaked = Arc::new(AtomicUsize::new(0));
        let leaked_srv = Arc::clone(&leaked);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/api/catalog",
            get(move |headers: HeaderMap| {
                let leaked = Arc::clone(&leaked_srv);
                async move {
                    if headers.contains_key("authorization")
                        || headers.contains_key("cf-access-client-id")
                        || headers.contains_key("cf-access-client-secret")
                    {
                        leaked.fetch_add(1, Ordering::SeqCst);
                    }
                    (StatusCode::OK, r#"{"os":[],"presets":[],"media":[]}"#)
                }
            }),
        );
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let target_url = format!("http://{addr}");
        let cli = Cli::try_parse_from(["labctl", "--url", &target_url, "catalog"]).unwrap();
        let (url, auth) = resolve_connection(&cli, prod_config());
        assert_eq!(url, target_url);
        let client = Client::with_auth(&url, auth).unwrap();
        client.api().catalog().await.unwrap();
        assert_eq!(
            leaked.load(Ordering::SeqCst),
            0,
            "saved credentials from another origin must never be sent over HTTP"
        );
        srv.abort();
    }

    #[test]
    fn load_user_config_from_surfaces_parse_errors_and_handles_missing() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.toml");
        let cfg = load_user_config_from(&missing).unwrap();
        assert!(cfg.url.is_none());

        let broken = dir.path().join("broken.toml");
        std::fs::write(&broken, "url = [unclosed").unwrap();
        let err = load_user_config_from(&broken).unwrap_err();
        assert!(err.message().contains("Invalid TOML"), "{err:?}");
    }

    #[test]
    fn read_labd_config_distinguishes_missing_from_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("labd.toml");
        let (text, err) = read_labd_config(&missing);
        assert!(text.is_empty());
        assert!(err.is_none());

        // Reading a directory path fails with non-NotFound error (works even as root).
        let (text, err) = read_labd_config(dir.path());
        assert!(text.is_empty());
        assert!(err.is_some(), "expected non-NotFound read error");
    }
}
