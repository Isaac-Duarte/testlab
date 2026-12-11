//! labd configuration: a TOML file (`--config`, default `/etc/labd/labd.toml`) plus
//! `LABD_*` environment overrides. Every field has a default, so an empty file is valid.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::Deserialize;
use zeroize::Zeroizing;

pub const DEFAULT_CONFIG_PATH: &str = "/etc/labd/labd.toml";
pub const DEFAULT_KEY_FILE: &str = "/etc/labd/key";

/// Remote Apple Silicon Mac Tart node configuration (`[tart]`).
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TartConfig {
    /// Enable the remote Tart Mac node backend and `/api/node/ws` endpoint.
    pub enabled: bool,
    /// Configured node identifier expected in the remote node's `Hello` handshake.
    pub node_id: String,
    /// Human-friendly display name shown before the node connects.
    pub node_name: String,
    /// Lowercase hex SHA-256 digest (64 hex chars) of the remote node's `labnode_...` token.
    pub token_sha256: Option<String>,
    /// Absolute path to a mode `0600` file holding the raw `labnode_...` token (hashed in memory).
    pub token_file: Option<PathBuf>,
    /// Maximum concurrent macOS VMs allowed on this node (`1..=2`, Apple's Virtualization.framework limit).
    pub max_vms: u32,
    /// RAM (MiB) admission control always leaves free for macOS and non-lab apps on the Mac node.
    pub memory_reserve_mib: u64,
}

impl Default for TartConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            node_id: "mac-node".into(),
            node_name: "Mac node".into(),
            token_sha256: None,
            token_file: None,
            max_vms: 1,
            memory_reserve_mib: 16384,
        }
    }
}

impl TartConfig {
    /// Validate `[tart]` settings (called from [`Config::validate`]).
    pub fn validate(&self) -> anyhow::Result<()> {
        let max_allowed = lab_tart::MAX_MACOS_CONCURRENT_VMS;
        if !(1..=max_allowed).contains(&self.max_vms) {
            bail!(
                "tart.max_vms must be between 1 and {max_allowed} (got {})",
                self.max_vms
            );
        }
        let id = self.node_id.trim();
        let id_ok = !id.is_empty()
            && id.len() <= 64
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
        if !id_ok {
            bail!(
                "tart.node_id must be 1..=64 letters, digits, '.', '_' or '-' (got {:?})",
                self.node_id
            );
        }
        if self.node_name.trim().is_empty() {
            bail!("tart.node_name must not be empty");
        }
        if let Some(hex) = &self.token_sha256 {
            let h = hex.trim();
            if h.len() != 64 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
                bail!(
                    "tart.token_sha256 must be a 64-character hex SHA-256 digest (generate one with `labd node token-gen`)"
                );
            }
        }
        if let Some(p) = &self.token_file
            && !p.is_absolute()
        {
            bail!(
                "tart.token_file must be an absolute path (got {})",
                p.display()
            );
        }
        if self.enabled && self.token_sha256.is_none() && self.token_file.is_none() {
            bail!(
                "tart.enabled is true, so set tart.token_sha256 or tart.token_file (run `labd node token-gen`)"
            );
        }
        Ok(())
    }

    /// Apply `LABD_TART_*` environment overrides.
    pub fn apply_env(&mut self, get: &impl Fn(&str) -> Option<String>) -> anyhow::Result<()> {
        fn parse<T: std::str::FromStr>(key: &str, v: &str) -> anyhow::Result<T>
        where
            T::Err: std::fmt::Display,
        {
            v.trim()
                .parse()
                .map_err(|e| anyhow::anyhow!("{key}={v:?} is not valid: {e}"))
        }
        if let Some(v) = get("LABD_TART_ENABLED") {
            self.enabled = parse("LABD_TART_ENABLED", &v)?;
        }
        if let Some(v) = get("LABD_TART_NODE_ID") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                trimmed.clone_into(&mut self.node_id);
            }
        }
        if let Some(v) = get("LABD_TART_NODE_NAME") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                trimmed.clone_into(&mut self.node_name);
            }
        }
        if let Some(v) = get("LABD_TART_TOKEN_SHA256") {
            let trimmed = v.trim();
            self.token_sha256 = (!trimmed.is_empty()).then(|| trimmed.to_ascii_lowercase());
        }
        if let Some(v) = get("LABD_TART_TOKEN_FILE") {
            let trimmed = v.trim();
            self.token_file = (!trimmed.is_empty()).then(|| PathBuf::from(trimmed));
        }
        if let Some(v) = get("LABD_TART_MAX_VMS") {
            self.max_vms = parse("LABD_TART_MAX_VMS", &v)?;
        }
        if let Some(v) = get("LABD_TART_MEMORY_RESERVE_MIB") {
            self.memory_reserve_mib = parse("LABD_TART_MEMORY_RESERVE_MIB", &v)?;
        }
        Ok(())
    }

    /// Resolve the expected lowercase hex SHA-256 digest for `/api/node/ws` authentication.
    ///
    /// Returns `Ok(None)` when `[tart]` is disabled. Prefers `token_sha256` over `token_file`
    /// so `LABD_TART_TOKEN_SHA256` overrides cleanly.
    pub fn resolve_token_sha256(&self) -> anyhow::Result<Option<String>> {
        if !self.enabled {
            return Ok(None);
        }
        if let Some(hex) = &self.token_sha256 {
            return Ok(Some(hex.trim().to_ascii_lowercase()));
        }
        if let Some(path) = &self.token_file {
            let raw = Zeroizing::new(
                std::fs::read_to_string(path)
                    .with_context(|| format!("can't read tart.token_file {}", path.display()))?,
            );
            let secret = raw.trim();
            if !secret.starts_with(crate::api::nodes::NODE_TOKEN_PREFIX) {
                bail!(
                    "tart.token_file {} must contain a node token starting with `{}`",
                    path.display(),
                    crate::api::nodes::NODE_TOKEN_PREFIX
                );
            }
            return Ok(Some(crate::db::hash_token(secret)));
        }
        bail!("tart.enabled is true, so set tart.token_sha256 or tart.token_file");
    }
}

/// Authentication configuration (`[auth]`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuthConfig {
    /// Built-in invite-only local human authentication (`[auth.local]`).
    pub local: LocalAuthConfig,
    /// Cloudflare Access JWT verification settings (`[auth.cloudflare_access]`).
    pub cloudflare_access: Option<CloudflareAccessConfig>,
    /// Generic `OpenID` Connect (OIDC) + PKCE human authentication (`[auth.oidc]`).
    pub oidc: Option<OidcConfig>,
}

/// Built-in invite-only local password + TOTP + session cookie authentication (`[auth.local]`).
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LocalAuthConfig {
    /// Enable built-in invite-only local human auth (primary default: `true`).
    pub enabled: bool,
    /// Session cookie lifetime in hours (default 168 = 7 days, range 1..=8760).
    pub session_ttl_hours: u64,
    /// Explicit opt-in for plain-HTTP LAN deployments (uses `lab_session` without `__Host-` or
    /// `Secure` cookie attributes; loudly warned at startup). Never enable over untrusted networks.
    pub allow_insecure_lan_cookie: bool,
    /// TOTP issuer label embedded in `otpauth://totp/...` URIs.
    pub totp_issuer: String,
}

impl Default for LocalAuthConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            session_ttl_hours: 168,
            allow_insecure_lan_cookie: false,
            totp_issuer: "Testlab".into(),
        }
    }
}

/// Generic `OpenID` Connect (OIDC) + PKCE human authentication (`[auth.oidc]`).
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OidcConfig {
    /// OIDC issuer URL (discovery fetches `<issuer_url>/.well-known/openid-configuration`).
    pub issuer_url: String,
    /// OAuth2/OIDC client identifier.
    pub client_id: String,
    /// Optional OAuth2/OIDC client secret (prefer `client_secret_file` in production).
    pub client_secret: Option<String>,
    /// Optional absolute path to a mode `0600` file holding the OIDC client secret.
    pub client_secret_file: Option<PathBuf>,
    /// Callback URL registered with the `IdP`; defaults to `<public_origin>/api/auth/oidc/callback`.
    pub redirect_url: Option<String>,
    /// Human-friendly display label for the sign-in button (e.g. `"Authentik"`, `"Okta"`).
    pub provider_name: Option<String>,
    /// `OAuth2` scopes requested in addition to `openid` (defaults to `["openid", "email", "profile"]`).
    pub scopes: Vec<String>,
    /// Optional lowercased email allowlist (empty + empty `allowed_domains` = any verified email).
    pub allowed_emails: Vec<String>,
    /// Optional email domain allowlist (e.g. `["example.com"]`).
    pub allowed_domains: Vec<String>,
    /// Auto-provision new accounts on first OIDC login (default `true`). When `false`, only
    /// existing users in `users` may sign in via OIDC.
    pub auto_provision: bool,
    /// Require `email_verified` not to be `false` (default `true`).
    pub require_verified_email: bool,
}

impl Default for OidcConfig {
    fn default() -> Self {
        Self {
            issuer_url: String::new(),
            client_id: String::new(),
            client_secret: None,
            client_secret_file: None,
            redirect_url: None,
            provider_name: None,
            scopes: vec!["openid".into(), "email".into(), "profile".into()],
            allowed_emails: Vec::new(),
            allowed_domains: Vec::new(),
            auto_provision: true,
            require_verified_email: true,
        }
    }
}

impl OidcConfig {
    /// Effective OIDC callback URL (`redirect_url` or `<public_origin>/api/auth/oidc/callback`).
    #[must_use]
    pub fn effective_redirect_url(&self, public_origin: Option<&str>) -> Option<String> {
        if let Some(u) = self
            .redirect_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(u.to_owned());
        }
        public_origin
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|o| format!("{}/api/auth/oidc/callback", o.trim_end_matches('/')))
    }

    /// Resolve optional client secret from inline `client_secret` or `client_secret_file`.
    pub fn resolve_client_secret(&self) -> anyhow::Result<Option<Zeroizing<String>>> {
        if let Some(s) = self
            .client_secret
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(Some(Zeroizing::new(s.to_owned())));
        }
        if let Some(path) = &self.client_secret_file {
            let raw = Zeroizing::new(std::fs::read_to_string(path).with_context(|| {
                format!("can't read auth.oidc.client_secret_file {}", path.display())
            })?);
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                bail!("auth.oidc.client_secret_file {} is empty", path.display());
            }
            return Ok(Some(Zeroizing::new(trimmed.to_owned())));
        }
        Ok(None)
    }
}

/// Default trusted reverse proxy CIDRs: loopback (`127.0.0.0/8`, `::1/128`) and Docker bridge (`172.16.0.0/12`).
#[must_use]
pub fn default_trusted_proxies() -> Vec<String> {
    vec![
        "127.0.0.0/8".into(),
        "::1/128".into(),
        "172.16.0.0/12".into(),
    ]
}

/// Cloudflare Access Zero Trust JWT authentication (`[auth.cloudflare_access]`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CloudflareAccessConfig {
    /// Cloudflare Access team domain, e.g. `your-team.cloudflareaccess.com`.
    pub team_domain: String,
    /// Expected JWT audience (`aud`) tags for allowed Access application(s).
    pub aud: Vec<String>,
    /// Mandatory non-empty email allowlist (lowercased). Unlisted emails are rejected with 403.
    pub allowed_emails: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Address the HTTP API listens on. Keep it on loopback behind `cloudflared` or Caddy.
    pub listen: SocketAddr,
    /// Hot data that must sit on fast storage: machine disks, golden images, seed discs,
    /// build scratch and (by default) the database.
    pub data_dir: PathBuf,
    /// ISOs and other downloaded installers. Default: `<data_dir>/images/iso` (where they
    /// always were). Registered host files stay where they are.
    pub library_dir: Option<PathBuf>,
    /// If set, `library_dir` must be on the filesystem mounted here (e.g. a USB drive with
    /// `nofail`). While it isn't mounted the library is "unavailable", and nothing is
    /// written into the empty mount-point folder.
    pub library_mount: Option<PathBuf>,
    /// Machine archives and golden-image backups. Default: `<data_dir>/archive`.
    pub archive_dir: Option<PathBuf>,
    /// Like `library_mount`, for `archive_dir`.
    pub archive_mount: Option<PathBuf>,
    /// PostgreSQL connection URL (e.g. `postgres://testlab:testlab@127.0.0.1:5432/testlab`).
    /// Overridden by `LABD_DATABASE_URL` or `DATABASE_URL`.
    pub database_url: String,
    /// RAM (MiB) that admission control always leaves free for non-lab services.
    pub memory_reserve_mib: u64,
    /// Allowed HTTP `Host` header values (DNS rebinding defense). Empty disables the check
    /// (for local tests); in production include your public hostname (e.g. `testlab.example.com`)
    /// and `127.0.0.1:7610` for local health checks.
    pub allowed_hosts: Vec<String>,
    /// Public browser origin (e.g. `https://testlab.example.com`) used to validate `Origin`
    /// headers on `/api/*`, `/mcp`, and `/api/console/ws`.
    pub public_origin: Option<String>,
    /// Trusted reverse-proxy IP/CIDR list used for rightmost-untrusted `X-Forwarded-For` and
    /// `X-Forwarded-Proto` extraction (defaults to loopback + Docker bridge `172.16.0.0/12`).
    pub trusted_proxies: Vec<String>,
    /// Authentication settings (`[auth.local]`, `[auth.cloudflare_access]`, `[auth.oidc]`).
    pub auth: AuthConfig,
    /// DEV ONLY: treat every request as this email and skip Cloudflare Access / token checks.
    pub dev_user: Option<String>,
    /// DEV ONLY: register an in-memory fake libvirt provider (no real VMs).
    pub dev_fake_provider: bool,
    /// Seconds between background reconcile passes.
    pub reconcile_interval_secs: u64,
    /// Jobs that may run at the same time; the rest wait in `queued`.
    pub job_workers: usize,
    /// Network new machines are attached to (libvirt network / docker network).
    pub network: String,
    /// libvirt connection URI; empty string disables the libvirt backend.
    pub libvirt_uri: String,
    /// Show VMs that already existed on the host (not made by Testlab) in the portal,
    /// read-only, owned by the first admin. Off by default: Testlab leaves them alone.
    pub import_existing_vms: bool,
    /// New Windows machines and base-image builds get Secure Boot with Microsoft's keys
    /// enrolled. If the host's firmware package has no such NVRAM template (Arch), labd
    /// makes one in `<data_dir>/firmware`. Off: Secure Boot in setup mode (no keys).
    /// Existing machines keep their firmware settings either way.
    pub secure_boot_keys: bool,
    /// How long a graceful stop may take before it fails with "Use Force stop".
    pub stop_timeout_secs: u64,
    /// How long a new machine may take to report a network address (its sign of being
    /// ready) before labd takes its "clean" snapshot anyway.
    pub ready_timeout_secs: u64,
    /// guacd (browser consoles), `host:port`. Keep it on loopback: guacd runs with host
    /// networking and has no authentication of its own.
    pub guacd_addr: String,
    /// Seconds without keyboard, mouse, or clipboard input before an open browser console
    /// disconnects (0 disables). Default: 1800 (30 minutes).
    pub console_idle_timeout_secs: u64,
    /// Maximum size in MiB of a single `.guac` console recording file before capture stops
    /// cleanly at an instruction boundary (default 256 MiB, range 1..=16384).
    pub max_recording_mib: u64,
    /// Key that encrypts registration codes and guest passwords in the database. Created
    /// (mode 0600) on first start if missing; back it up with the database.
    pub key_file: PathBuf,
    /// How labd runs `tc` for slow networks: the program, then arguments put before
    /// tc's own. labd needs `CAP_NET_ADMIN` for it (deploy/labd.service grants it).
    pub tc_command: Vec<String>,
    /// Optional directory of `.pack.toml` and `.runbook.toml` manifests synced on startup
    /// and via `POST /api/packs/sync` (`source = 'gitops'`, read-only in the UI).
    pub packs_dir: Option<PathBuf>,
    /// Remote Apple Silicon Mac Tart node configuration (`[tart]`).
    pub tart: TartConfig,
    /// Test-only hook allowing local `http://127.0.0.1` mock servers for download tests.
    /// Compiled out in non-test builds; production always enforces strict HTTPS + public-IP SSRF checks.
    #[cfg(test)]
    #[serde(skip)]
    pub allow_private_downloads: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([127, 0, 0, 1], 7610)),
            data_dir: PathBuf::from("/var/lib/testlab"),
            library_dir: None,
            library_mount: None,
            archive_dir: None,
            archive_mount: None,
            database_url: crate::db::DEFAULT_DATABASE_URL.into(),
            memory_reserve_mib: 16384,
            allowed_hosts: Vec::new(),
            public_origin: None,
            trusted_proxies: default_trusted_proxies(),
            auth: AuthConfig::default(),
            dev_user: None,
            dev_fake_provider: false,
            reconcile_interval_secs: 10,
            job_workers: 4,
            network: "default".into(),
            libvirt_uri: "qemu:///system".into(),
            import_existing_vms: false,
            secure_boot_keys: true,
            stop_timeout_secs: 180,
            ready_timeout_secs: 900,
            guacd_addr: "127.0.0.1:4822".into(),
            console_idle_timeout_secs: 1800,
            max_recording_mib: 256,
            key_file: PathBuf::from(DEFAULT_KEY_FILE),
            tc_command: vec!["tc".into()],
            packs_dir: None,
            tart: TartConfig::default(),
            #[cfg(test)]
            allow_private_downloads: false,
        }
    }
}

impl Config {
    /// Whether outbound downloads may contact private/HTTP test servers (always `false` outside tests).
    #[must_use]
    pub const fn allow_private_downloads_enabled(&self) -> bool {
        #[cfg(test)]
        {
            self.allow_private_downloads
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    /// Load `path` (if `explicit`, it must exist; the default path may be absent) and then
    /// apply `LABD_*` environment overrides.
    pub fn load(path: &Path, explicit: bool) -> anyhow::Result<Self> {
        let mut cfg = match std::fs::read_to_string(path) {
            Ok(text) => Self::from_toml(&text)
                .with_context(|| format!("invalid config file {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !explicit => {
                tracing::info!("no config at {}, using defaults", path.display());
                Self::default()
            }
            Err(e) => {
                return Err(e).with_context(|| format!("can't read config {}", path.display()));
            }
        };
        cfg.apply_env(|k| std::env::var(k).ok())?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn from_toml(text: &str) -> anyhow::Result<Self> {
        Ok(toml::from_str(text)?)
    }

    /// Apply `LABD_*` overrides. `get` is injectable for tests.
    pub fn apply_env(&mut self, get: impl Fn(&str) -> Option<String>) -> anyhow::Result<()> {
        fn parse<T: std::str::FromStr>(key: &str, v: &str) -> anyhow::Result<T>
        where
            T::Err: std::fmt::Display,
        {
            v.trim()
                .parse()
                .map_err(|e| anyhow::anyhow!("{key}={v:?} is not valid: {e}"))
        }
        if let Some(v) = get("LABD_LISTEN") {
            self.listen = parse("LABD_LISTEN", &v)?;
        }
        if let Some(v) = get("LABD_DATA_DIR") {
            self.data_dir = v.into();
        }
        let opt_path = |v: String| {
            let v = v.trim();
            (!v.is_empty()).then(|| PathBuf::from(v))
        };
        if let Some(v) = get("LABD_LIBRARY_DIR") {
            self.library_dir = opt_path(v);
        }
        if let Some(v) = get("LABD_LIBRARY_MOUNT") {
            self.library_mount = opt_path(v);
        }
        if let Some(v) = get("LABD_ARCHIVE_DIR") {
            self.archive_dir = opt_path(v);
        }
        if let Some(v) = get("LABD_ARCHIVE_MOUNT") {
            self.archive_mount = opt_path(v);
        }
        if let Some(v) = get("LABD_DATABASE_URL").or_else(|| get("DATABASE_URL")) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                trimmed.clone_into(&mut self.database_url);
            }
        }
        if let Some(v) = get("LABD_MEMORY_RESERVE_MIB") {
            self.memory_reserve_mib = parse("LABD_MEMORY_RESERVE_MIB", &v)?;
        }
        if let Some(v) = get("LABD_ALLOWED_HOSTS") {
            self.allowed_hosts = v
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
        }
        if let Some(v) = get("LABD_PUBLIC_ORIGIN") {
            let v = v.trim();
            self.public_origin = (!v.is_empty()).then(|| v.trim_end_matches('/').to_owned());
        }
        if let Some(v) = get("LABD_TRUSTED_PROXIES") {
            self.trusted_proxies = v
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
        }
        if let Some(v) = get("LABD_LOCAL_AUTH_ENABLED") {
            self.auth.local.enabled = parse("LABD_LOCAL_AUTH_ENABLED", &v)?;
        }
        if let Some(v) = get("LABD_ALLOW_INSECURE_LAN_COOKIE") {
            self.auth.local.allow_insecure_lan_cookie =
                parse("LABD_ALLOW_INSECURE_LAN_COOKIE", &v)?;
        }
        if let Some(v) = get("LABD_SESSION_TTL_HOURS") {
            self.auth.local.session_ttl_hours = parse("LABD_SESSION_TTL_HOURS", &v)?;
        }
        if let Some(v) = get("LABD_OIDC_ISSUER_URL") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                trimmed.clone_into(
                    &mut self
                        .auth
                        .oidc
                        .get_or_insert_with(OidcConfig::default)
                        .issuer_url,
                );
            }
        }
        if let Some(v) = get("LABD_OIDC_CLIENT_ID") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                trimmed.clone_into(
                    &mut self
                        .auth
                        .oidc
                        .get_or_insert_with(OidcConfig::default)
                        .client_id,
                );
            }
        }
        if let Some(v) = get("LABD_OIDC_CLIENT_SECRET") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                self.auth
                    .oidc
                    .get_or_insert_with(OidcConfig::default)
                    .client_secret = Some(trimmed.to_owned());
            }
        }
        if let Some(v) = get("LABD_OIDC_CLIENT_SECRET_FILE") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                self.auth
                    .oidc
                    .get_or_insert_with(OidcConfig::default)
                    .client_secret_file = Some(PathBuf::from(trimmed));
            }
        }
        if let Some(v) = get("LABD_OIDC_REDIRECT_URL") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                self.auth
                    .oidc
                    .get_or_insert_with(OidcConfig::default)
                    .redirect_url = Some(trimmed.to_owned());
            }
        }
        if let Some(v) = get("LABD_OIDC_PROVIDER_NAME") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                self.auth
                    .oidc
                    .get_or_insert_with(OidcConfig::default)
                    .provider_name = Some(trimmed.to_owned());
            }
        }
        if let Some(v) = get("LABD_CF_TEAM_DOMAIN") {
            let domain = v.trim().to_owned();
            if !domain.is_empty() {
                self.auth
                    .cloudflare_access
                    .get_or_insert_with(CloudflareAccessConfig::default)
                    .team_domain = domain;
            }
        }
        if let Some(v) = get("LABD_CF_AUD") {
            let aud: Vec<String> = v
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            if !aud.is_empty() {
                self.auth
                    .cloudflare_access
                    .get_or_insert_with(CloudflareAccessConfig::default)
                    .aud = aud;
            }
        }
        if let Some(v) = get("LABD_ALLOWED_EMAILS") {
            let emails: Vec<String> = v
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_lowercase)
                .collect();
            if !emails.is_empty() {
                self.auth
                    .cloudflare_access
                    .get_or_insert_with(CloudflareAccessConfig::default)
                    .allowed_emails = emails;
            }
        }
        if let Some(v) = get("LABD_DEV_USER") {
            self.dev_user = if v.trim().is_empty() {
                None
            } else {
                Some(v.trim().to_owned())
            };
        }
        if let Some(v) = get("LABD_DEV_FAKE_PROVIDER") {
            self.dev_fake_provider = parse("LABD_DEV_FAKE_PROVIDER", &v)?;
        }
        if let Some(v) = get("LABD_RECONCILE_INTERVAL_SECS") {
            self.reconcile_interval_secs = parse("LABD_RECONCILE_INTERVAL_SECS", &v)?;
        }
        if let Some(v) = get("LABD_JOB_WORKERS") {
            self.job_workers = parse("LABD_JOB_WORKERS", &v)?;
        }
        if let Some(v) = get("LABD_NETWORK") {
            self.network = v;
        }
        if let Some(v) = get("LABD_STOP_TIMEOUT_SECS") {
            self.stop_timeout_secs = parse("LABD_STOP_TIMEOUT_SECS", &v)?;
        }
        if let Some(v) = get("LABD_READY_TIMEOUT_SECS") {
            self.ready_timeout_secs = parse("LABD_READY_TIMEOUT_SECS", &v)?;
        }
        if let Some(v) = get("LABD_GUACD_ADDR") {
            v.trim().clone_into(&mut self.guacd_addr);
        }
        if let Some(v) = get("LABD_CONSOLE_IDLE_TIMEOUT_SECS") {
            self.console_idle_timeout_secs = parse("LABD_CONSOLE_IDLE_TIMEOUT_SECS", &v)?;
        }
        if let Some(v) = get("LABD_MAX_RECORDING_MIB") {
            self.max_recording_mib = parse("LABD_MAX_RECORDING_MIB", &v)?;
        }
        if let Some(v) = get("LABD_IMPORT_EXISTING_VMS") {
            self.import_existing_vms = parse("LABD_IMPORT_EXISTING_VMS", &v)?;
        }
        if let Some(v) = get("LABD_SECURE_BOOT_KEYS") {
            self.secure_boot_keys = parse("LABD_SECURE_BOOT_KEYS", &v)?;
        }
        if let Some(v) = get("LABD_KEY_FILE") {
            self.key_file = v.trim().into();
        }
        if let Some(v) = get("LABD_LIBVIRT_URI") {
            v.trim().clone_into(&mut self.libvirt_uri);
        }
        if let Some(v) = get("LABD_PACKS_DIR") {
            self.packs_dir = opt_path(v);
        }
        if let Some(v) = get("LABD_TC_COMMAND") {
            self.tc_command = v.split_whitespace().map(str::to_owned).collect();
        }
        self.tart.apply_env(&get)?;
        Ok(())
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if self.tc_command.first().is_none_or(|p| p.trim().is_empty()) {
            bail!("tc_command must name a program, e.g. [\"tc\"]");
        }
        if self.job_workers == 0 {
            bail!("job_workers must be at least 1");
        }
        if self.stop_timeout_secs == 0 {
            bail!("stop_timeout_secs must be at least 1");
        }
        if self.reconcile_interval_secs == 0 {
            bail!("reconcile_interval_secs must be at least 1");
        }
        if !(1..=16384).contains(&self.max_recording_mib) {
            bail!(
                "max_recording_mib must be between 1 and 16384 (got {})",
                self.max_recording_mib
            );
        }
        match self.guacd_addr.rsplit_once(':') {
            Some((host, port)) if !host.is_empty() && port.parse::<u16>().is_ok() => {}
            _ => bail!(
                "guacd_addr must be host:port, e.g. 127.0.0.1:4822 (got {:?})",
                self.guacd_addr
            ),
        }
        if !(self.database_url.starts_with("postgres://")
            || self.database_url.starts_with("postgresql://"))
        {
            bail!(
                "database_url must be a PostgreSQL URL starting with postgres:// or postgresql:// (got {:?})",
                self.database_url
            );
        }
        if !self.data_dir.is_absolute() {
            bail!(
                "data_dir must be an absolute path (got {})",
                self.data_dir.display()
            );
        }
        for (key, dir, mount) in [
            ("library_dir", &self.library_dir, &self.library_mount),
            ("archive_dir", &self.archive_dir, &self.archive_mount),
        ] {
            if let Some(d) = dir
                && !d.is_absolute()
            {
                bail!("{key} must be an absolute path (got {})", d.display());
            }
            if let Some(m) = mount {
                let Some(loc) = dir else {
                    bail!(
                        "{key} isn't set, so its mount point ({}) can't apply: set {key} to a folder on that drive",
                        m.display()
                    );
                };
                if !m.is_absolute() || m.parent().is_none() {
                    bail!(
                        "the mount point for {key} must be an absolute path other than / (got {})",
                        m.display()
                    );
                }
                if !loc.starts_with(m) {
                    bail!(
                        "{key} ({}) must be inside its mount point ({})",
                        loc.display(),
                        m.display()
                    );
                }
            }
        }
        if let Some(origin) = &self.public_origin {
            let trimmed = origin.trim();
            if !(trimmed.starts_with("https://") || trimmed.starts_with("http://"))
                || trimmed.ends_with('/')
            {
                bail!(
                    "public_origin must be an http(s) origin without trailing slash (got {origin:?})"
                );
            }
        }
        crate::ratelimit::parse_trusted_proxies(&self.trusted_proxies)
            .map_err(|e| anyhow::anyhow!("trusted_proxies is invalid: {e}"))?;
        if !(1..=8760).contains(&self.auth.local.session_ttl_hours) {
            bail!(
                "auth.local.session_ttl_hours must be between 1 and 8760 (got {})",
                self.auth.local.session_ttl_hours
            );
        }
        if let Some(oidc) = &self.auth.oidc {
            let iss = oidc.issuer_url.trim();
            if !(iss.starts_with("https://") || iss.starts_with("http://")) {
                bail!(
                    "auth.oidc.issuer_url must be an http(s) URL (got {:?})",
                    oidc.issuer_url
                );
            }
            if oidc.client_id.trim().is_empty() {
                bail!("auth.oidc.client_id must not be empty");
            }
            if let Some(p) = &oidc.client_secret_file
                && !p.is_absolute()
            {
                bail!(
                    "auth.oidc.client_secret_file must be an absolute path (got {})",
                    p.display()
                );
            }
            let Some(redir) = oidc.effective_redirect_url(self.public_origin.as_deref()) else {
                bail!(
                    "auth.oidc requires either auth.oidc.redirect_url or top-level public_origin"
                );
            };
            if !(redir.starts_with("https://") || redir.starts_with("http://")) {
                bail!("auth.oidc.redirect_url must be an http(s) URL (got {redir:?})");
            }
        }
        if let Some(cf) = &self.auth.cloudflare_access {
            let domain = cf.team_domain.trim();
            if domain.is_empty() || domain.contains('/') || domain.contains("://") {
                bail!(
                    "auth.cloudflare_access.team_domain must be a bare hostname like <team>.cloudflareaccess.com (got {:?})",
                    cf.team_domain
                );
            }
            if cf.aud.is_empty() || cf.aud.iter().any(|a| a.trim().is_empty()) {
                bail!("auth.cloudflare_access.aud must list at least one non-empty AUD tag");
            }
            if cf.allowed_emails.is_empty()
                || cf
                    .allowed_emails
                    .iter()
                    .any(|e| e.trim().is_empty() || !e.contains('@'))
            {
                bail!("auth.cloudflare_access.allowed_emails must list at least one email address");
            }
        }
        if let Some(u) = &self.dev_user
            && !u.contains('@')
        {
            bail!("dev_user must look like an email address, e.g. alice@example.com");
        }
        self.tart.validate()?;
        Ok(())
    }

    /// Where ISOs and downloaded installers go (see `library_dir`).
    pub fn library_dir(&self) -> PathBuf {
        self.library_dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join("images").join("iso"))
    }

    /// Where machine archives and golden-image backups go (see `archive_dir`).
    pub fn archive_dir(&self) -> PathBuf {
        self.archive_dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join("archive"))
    }

    /// Directory where `.guac` console session recordings are stored.
    pub fn recordings_dir(&self) -> PathBuf {
        self.data_dir.join("recordings")
    }

    /// Maximum size of a single `.guac` recording in bytes.
    pub fn max_recording_bytes(&self) -> u64 {
        self.max_recording_mib.saturating_mul(1024 * 1024)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_gives_defaults() {
        let c = Config::from_toml("").unwrap();
        assert_eq!(c.listen.to_string(), "127.0.0.1:7610");
        assert_eq!(c.memory_reserve_mib, 16384);
        assert_eq!(c.console_idle_timeout_secs, 1800);
        assert_eq!(c.database_url, crate::db::DEFAULT_DATABASE_URL);
    }

    #[test]
    fn env_overrides_file() {
        let mut c = Config::from_toml("listen = \"0.0.0.0:1\"\nmemory_reserve_mib = 1\n").unwrap();
        c.apply_env(|k| match k {
            "LABD_LISTEN" => Some("127.0.0.1:9999".into()),
            "LABD_ALLOWED_HOSTS" => Some("testlab.example.com, 127.0.0.1:9999".into()),
            "LABD_PUBLIC_ORIGIN" => Some("https://testlab.example.com/".into()),
            "LABD_CF_TEAM_DOMAIN" => Some("team.cloudflareaccess.com".into()),
            "LABD_CF_AUD" => Some("aud1, aud2".into()),
            "LABD_ALLOWED_EMAILS" => Some("Bob@Example.com".into()),
            "LABD_DEV_USER" => Some("bob@example.com".into()),
            "LABD_GUACD_ADDR" => Some(" 127.0.0.1:14822 ".into()),
            "LABD_CONSOLE_IDLE_TIMEOUT_SECS" => Some("600".into()),
            "LABD_DATABASE_URL" => Some("postgres://u:p@127.0.0.1:5432/custom".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(c.database_url, "postgres://u:p@127.0.0.1:5432/custom");
        assert_eq!(c.guacd_addr, "127.0.0.1:14822");
        assert_eq!(c.console_idle_timeout_secs, 600);
        c.apply_env(|k| match k {
            "LABD_CONSOLE_IDLE_TIMEOUT_SECS" => Some("0".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(c.console_idle_timeout_secs, 0);
        c.validate().unwrap();
        assert_eq!(c.listen.port(), 9999);
        assert_eq!(c.memory_reserve_mib, 1);
        assert_eq!(c.allowed_hosts.len(), 2);
        assert_eq!(
            c.public_origin.as_deref(),
            Some("https://testlab.example.com")
        );
        let cf = c.auth.cloudflare_access.as_ref().unwrap();
        assert_eq!(cf.team_domain, "team.cloudflareaccess.com");
        assert_eq!(cf.aud, vec!["aud1", "aud2"]);
        assert_eq!(cf.allowed_emails, vec!["bob@example.com"]);
        assert_eq!(c.dev_user.as_deref(), Some("bob@example.com"));
    }

    #[test]
    fn guacd_addr_default_and_validation() {
        let c = Config::from_toml("").unwrap();
        assert_eq!(c.guacd_addr, "127.0.0.1:4822");
        c.validate().unwrap();
        for bad in ["127.0.0.1", ":4822", "localhost:http"] {
            let c = Config::from_toml(&format!("guacd_addr = {bad:?}")).unwrap();
            assert!(c.validate().is_err(), "{bad}");
        }
        let c = Config::from_toml("guacd_addr = \"localhost:4822\"").unwrap();
        c.validate().unwrap();
    }

    #[test]
    fn storage_locations_default_under_data_dir() {
        let c = Config::from_toml("data_dir = \"/d\"").unwrap();
        assert_eq!(c.library_dir(), PathBuf::from("/d/images/iso"));
        assert_eq!(c.archive_dir(), PathBuf::from("/d/archive"));
        c.validate().unwrap();
        let mut c = Config::from_toml(
            "library_dir = \"/srv/labstore/library\"\nlibrary_mount = \"/srv/labstore\"",
        )
        .unwrap();
        c.validate().unwrap();
        assert_eq!(c.library_dir(), PathBuf::from("/srv/labstore/library"));
        c.apply_env(|k| match k {
            "LABD_ARCHIVE_DIR" => Some("/srv/labstore/archive".into()),
            "LABD_ARCHIVE_MOUNT" => Some("/srv/labstore".into()),
            "LABD_LIBRARY_MOUNT" => Some(String::new()),
            _ => None,
        })
        .unwrap();
        assert_eq!(c.archive_dir(), PathBuf::from("/srv/labstore/archive"));
        assert_eq!(c.library_mount, None);
        c.validate().unwrap();
    }

    #[test]
    fn storage_mount_must_contain_location() {
        for bad in [
            "library_dir = \"/a/lib\"\nlibrary_mount = \"/b\"",
            "archive_mount = \"/b\"",
            "library_dir = \"lib\"",
            "archive_dir = \"/x\"\narchive_mount = \"/\"",
        ] {
            let c = Config::from_toml(bad).unwrap();
            assert!(c.validate().is_err(), "{bad}");
        }
    }

    #[test]
    fn unknown_keys_rejected() {
        assert!(Config::from_toml("lisen = \"x\"").is_err());
    }

    #[test]
    fn example_config_parses() {
        let text = include_str!("../labd.example.toml");
        let c = Config::from_toml(text).unwrap();
        c.validate().unwrap();
    }

    #[test]
    fn tart_config_defaults_env_and_validation() {
        let c = Config::from_toml("").unwrap();
        assert!(!c.tart.enabled);
        assert_eq!(c.tart.node_id, "mac-node");
        assert_eq!(c.tart.node_name, "Mac node");
        assert_eq!(c.tart.max_vms, 1);
        assert_eq!(c.tart.memory_reserve_mib, 16384);
        assert!(c.tart.resolve_token_sha256().unwrap().is_none());

        // Enabled without token fails validation.
        let bad_no_tok = Config::from_toml("[tart]\nenabled = true\n").unwrap();
        assert!(bad_no_tok.validate().is_err());

        // Out-of-range max_vms rejected (Apple Silicon allows at most 2 macOS VMs).
        for max in [0, 3] {
            let bad = Config::from_toml(&format!("[tart]\nmax_vms = {max}\n")).unwrap();
            assert!(bad.validate().is_err(), "max_vms={max}");
        }

        // Invalid SHA-256 hex rejected.
        let bad_hex =
            Config::from_toml("[tart]\nenabled = true\ntoken_sha256 = \"not-hex\"\n").unwrap();
        assert!(bad_hex.validate().is_err());

        // Env overrides work and validate cleanly.
        let digest = "a".repeat(64);
        let mut env_cfg = Config::default();
        env_cfg
            .apply_env(|k| match k {
                "LABD_TART_ENABLED" => Some("true".into()),
                "LABD_TART_NODE_ID" => Some("macbook-pro".into()),
                "LABD_TART_NODE_NAME" => Some("MacBook Pro M4".into()),
                "LABD_TART_TOKEN_SHA256" => Some(digest.to_uppercase()),
                "LABD_TART_MAX_VMS" => Some("2".into()),
                "LABD_TART_MEMORY_RESERVE_MIB" => Some("12288".into()),
                _ => None,
            })
            .unwrap();
        env_cfg.validate().unwrap();
        assert!(env_cfg.tart.enabled);
        assert_eq!(env_cfg.tart.node_id, "macbook-pro");
        assert_eq!(env_cfg.tart.node_name, "MacBook Pro M4");
        assert_eq!(env_cfg.tart.max_vms, 2);
        assert_eq!(env_cfg.tart.memory_reserve_mib, 12288);
        assert_eq!(
            env_cfg.tart.resolve_token_sha256().unwrap().as_deref(),
            Some(digest.as_str())
        );

        // token_file reads and hashes raw labnode_ secret.
        let dir = tempfile::tempdir().unwrap();
        let tok_path = dir.path().join("node.token");
        let (secret, expected_hash) = crate::api::nodes::generate_node_token();
        std::fs::write(&tok_path, format!("{secret}\n")).unwrap();
        let file_cfg = Config::from_toml(&format!(
            "[tart]\nenabled = true\ntoken_file = {:?}\n",
            tok_path.display().to_string()
        ))
        .unwrap();
        file_cfg.validate().unwrap();
        assert_eq!(
            file_cfg.tart.resolve_token_sha256().unwrap().as_deref(),
            Some(expected_hash.as_str())
        );
    }
}
