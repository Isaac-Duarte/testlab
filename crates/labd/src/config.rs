//! labd configuration: a TOML file (`--config`, default `/etc/labd/labd.toml`) plus
//! `LABD_*` environment overrides. Every field has a default, so an empty file is valid.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::Deserialize;

pub const DEFAULT_CONFIG_PATH: &str = "/etc/labd/labd.toml";
pub const DEFAULT_KEY_FILE: &str = "/etc/labd/key";

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Address the HTTP API listens on. Keep it on loopback behind Caddy.
    pub listen: SocketAddr,
    /// Where disks, images, ISOs and the database live.
    pub data_dir: PathBuf,
    /// SQLite file. Defaults to `<data_dir>/labd.sqlite`.
    pub db_path: Option<PathBuf>,
    /// RAM (MiB) that admission control always leaves free for non-lab services.
    pub memory_reserve_mib: u64,
    /// TCP peers whose `X-Forwarded-For` header is believed (e.g. Caddy on loopback).
    pub trusted_proxies: Vec<IpAddr>,
    /// DEV ONLY: treat every request as this Tailscale login and skip whois.
    pub dev_user: Option<String>,
    /// DEV ONLY: register an in-memory fake libvirt provider (no real VMs).
    pub dev_fake_provider: bool,
    /// tailscaled LocalAPI socket.
    pub tailscale_socket: PathBuf,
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
    /// How long a graceful stop may take before it fails with "Use Force stop".
    pub stop_timeout_secs: u64,
    /// How long a new machine may take to report a network address (its sign of being
    /// ready) before labd takes its "clean" snapshot anyway.
    pub ready_timeout_secs: u64,
    /// guacd (browser consoles), `host:port`. Keep it on loopback: guacd runs with host
    /// networking and has no authentication of its own.
    pub guacd_addr: String,
    /// Key that encrypts registration codes and guest passwords in the database. Created
    /// (mode 0600) on first start if missing; back it up with the database.
    pub key_file: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([127, 0, 0, 1], 7610)),
            data_dir: PathBuf::from("/srv/controlup/testlab-data"),
            db_path: None,
            memory_reserve_mib: 16384,
            trusted_proxies: vec![IpAddr::from([127, 0, 0, 1]), "::1".parse().unwrap()],
            dev_user: None,
            dev_fake_provider: false,
            tailscale_socket: PathBuf::from("/var/run/tailscale/tailscaled.sock"),
            reconcile_interval_secs: 10,
            job_workers: 4,
            network: "default".into(),
            libvirt_uri: "qemu:///system".into(),
            import_existing_vms: false,
            stop_timeout_secs: 180,
            ready_timeout_secs: 900,
            guacd_addr: "127.0.0.1:4822".into(),
            key_file: PathBuf::from(DEFAULT_KEY_FILE),
        }
    }
}

impl Config {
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
        if let Some(v) = get("LABD_DB_PATH") {
            self.db_path = Some(v.into());
        }
        if let Some(v) = get("LABD_MEMORY_RESERVE_MIB") {
            self.memory_reserve_mib = parse("LABD_MEMORY_RESERVE_MIB", &v)?;
        }
        if let Some(v) = get("LABD_TRUSTED_PROXIES") {
            self.trusted_proxies = v
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| parse("LABD_TRUSTED_PROXIES", s))
                .collect::<anyhow::Result<_>>()?;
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
        if let Some(v) = get("LABD_TAILSCALE_SOCKET") {
            self.tailscale_socket = v.into();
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
            self.guacd_addr = v.trim().to_owned();
        }
        if let Some(v) = get("LABD_IMPORT_EXISTING_VMS") {
            self.import_existing_vms = parse("LABD_IMPORT_EXISTING_VMS", &v)?;
        }
        if let Some(v) = get("LABD_KEY_FILE") {
            self.key_file = v.trim().into();
        }
        if let Some(v) = get("LABD_LIBVIRT_URI") {
            self.libvirt_uri = v.trim().to_owned();
        }
        Ok(())
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if self.job_workers == 0 {
            bail!("job_workers must be at least 1");
        }
        if self.stop_timeout_secs == 0 {
            bail!("stop_timeout_secs must be at least 1");
        }
        if self.reconcile_interval_secs == 0 {
            bail!("reconcile_interval_secs must be at least 1");
        }
        match self.guacd_addr.rsplit_once(':') {
            Some((host, port)) if !host.is_empty() && port.parse::<u16>().is_ok() => {}
            _ => bail!(
                "guacd_addr must be host:port, e.g. 127.0.0.1:4822 (got {:?})",
                self.guacd_addr
            ),
        }
        if let Some(u) = &self.dev_user
            && !u.contains('@')
        {
            bail!("dev_user must look like a Tailscale login, e.g. alice@example.com");
        }
        Ok(())
    }

    pub fn db_path(&self) -> PathBuf {
        self.db_path
            .clone()
            .unwrap_or_else(|| self.data_dir.join("labd.sqlite"))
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
        assert_eq!(
            c.db_path(),
            PathBuf::from("/srv/controlup/testlab-data/labd.sqlite")
        );
    }

    #[test]
    fn env_overrides_file() {
        let mut c = Config::from_toml("listen = \"0.0.0.0:1\"\nmemory_reserve_mib = 1\n").unwrap();
        c.apply_env(|k| match k {
            "LABD_LISTEN" => Some("127.0.0.1:9999".into()),
            "LABD_TRUSTED_PROXIES" => Some("10.0.0.1, ::1".into()),
            "LABD_DEV_USER" => Some("bob@example.com".into()),
            "LABD_GUACD_ADDR" => Some(" 127.0.0.1:14822 ".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(c.guacd_addr, "127.0.0.1:14822");
        assert_eq!(c.listen.port(), 9999);
        assert_eq!(c.memory_reserve_mib, 1);
        assert_eq!(c.trusted_proxies.len(), 2);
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
    fn unknown_keys_rejected() {
        assert!(Config::from_toml("lisen = \"x\"").is_err());
    }

    #[test]
    fn example_config_parses() {
        let text = include_str!("../labd.example.toml");
        let c = Config::from_toml(text).unwrap();
        c.validate().unwrap();
    }
}
