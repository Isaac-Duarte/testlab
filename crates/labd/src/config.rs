//! labd configuration: a TOML file (`--config`, default `/etc/labd/labd.toml`) plus
//! `LABD_*` environment overrides. Every field has a default, so an empty file is valid.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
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
    /// Key that encrypts registration codes and guest passwords in the database. Created
    /// (mode 0600) on first start if missing; back it up with the database.
    pub key_file: PathBuf,
    /// How labd runs `tc` for slow networks: the program, then arguments put before
    /// tc's own. labd needs `CAP_NET_ADMIN` for it (deploy/labd.service grants it).
    pub tc_command: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([127, 0, 0, 1], 7610)),
            data_dir: PathBuf::from("/srv/controlup/testlab-data"),
            library_dir: None,
            library_mount: None,
            archive_dir: None,
            archive_mount: None,
            db_path: None,
            memory_reserve_mib: 16384,
            trusted_proxies: vec![
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(Ipv6Addr::LOCALHOST),
            ],
            dev_user: None,
            dev_fake_provider: false,
            tailscale_socket: PathBuf::from("/var/run/tailscale/tailscaled.sock"),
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
            key_file: PathBuf::from(DEFAULT_KEY_FILE),
            tc_command: vec!["tc".into()],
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
            v.trim().clone_into(&mut self.guacd_addr);
        }
        if let Some(v) = get("LABD_CONSOLE_IDLE_TIMEOUT_SECS") {
            self.console_idle_timeout_secs = parse("LABD_CONSOLE_IDLE_TIMEOUT_SECS", &v)?;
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
        if let Some(v) = get("LABD_TC_COMMAND") {
            self.tc_command = v.split_whitespace().map(str::to_owned).collect();
        }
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
        match self.guacd_addr.rsplit_once(':') {
            Some((host, port)) if !host.is_empty() && port.parse::<u16>().is_ok() => {}
            _ => bail!(
                "guacd_addr must be host:port, e.g. 127.0.0.1:4822 (got {:?})",
                self.guacd_addr
            ),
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
        if let Some(u) = &self.dev_user
            && !u.contains('@')
        {
            bail!("dev_user must look like a Tailscale login, e.g. alice@example.com");
        }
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
        assert_eq!(c.console_idle_timeout_secs, 1800);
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
            "LABD_CONSOLE_IDLE_TIMEOUT_SECS" => Some("600".into()),
            _ => None,
        })
        .unwrap();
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
}
