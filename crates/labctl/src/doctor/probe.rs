//! Controller-host fact-gathering (I/O) layer for `labctl doctor`.
//!
//! Reads controller storage and host files, runs bounded-timeout diagnostic commands (`docker`,
//! `systemctl`), and probes `labd`'s health endpoint and Cloudflare Access JWKS concurrently to
//! produce a raw [`Facts`] snapshot.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use super::parse::{self, Distro};
use super::{Cmd, DiskFacts, Facts, LabdProbe, StorageFacts};

/// No external command may take longer than this.
pub const CMD_TIMEOUT: Duration = Duration::from_secs(5);
/// labd health probe timeout.
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(3);
/// Maximum HTTP body bytes read by doctor probes (64 KiB).
const MAX_PROBE_BODY_BYTES: usize = 64 * 1024;

pub const DEFAULT_DATA_DIR: &str = "/var/lib/testlab";

/// Multiply two filesystem counter integers into `u64` portably across Linux (`u64`) and
/// macOS (`u32` `fsblkcnt_t`).
fn mul_u64(a: impl Into<u64>, b: impl Into<u64>) -> u64 {
    a.into().saturating_mul(b.into())
}

#[derive(Debug, Clone)]
pub struct Options {
    pub data_dir: PathBuf,
    /// labd.toml's `library_dir` / `archive_dir` and their drives (None: defaults).
    pub library_dir: Option<PathBuf>,
    pub library_mount: Option<PathBuf>,
    pub archive_dir: Option<PathBuf>,
    pub archive_mount: Option<PathBuf>,
    pub labd_url: String,
    pub cf_team_domain: Option<String>,
    /// Optional extra PEM CA bundle for HTTPS health/JWKS probes.
    pub ca_cert: Option<PathBuf>,
    /// Non-`NotFound` error reading `labd.toml` (e.g. `PermissionDenied` on `0640` config).
    pub config_error: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            data_dir: DEFAULT_DATA_DIR.into(),
            library_dir: None,
            library_mount: None,
            archive_dir: None,
            archive_mount: None,
            labd_url: crate::client::DEFAULT_URL.into(),
            cf_team_domain: None,
            ca_cert: None,
            config_error: None,
        }
    }
}

/// Extract `auth.cloudflare_access.team_domain` from a `labd.toml` document, if configured.
pub fn cf_team_domain_from_toml(text: &str) -> Option<String> {
    let doc: toml::Value = toml::from_str(text).ok()?;
    doc.get("auth")?
        .get("cloudflare_access")?
        .get("team_domain")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn read(path: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// Find `name` on `$PATH`, plus the sbin dirs (non-root PATHs often lack them).
pub fn which(name: &str) -> Option<PathBuf> {
    const EXTRA: &[&str] = &[
        "/usr/local/sbin",
        "/usr/local/bin",
        "/usr/sbin",
        "/usr/bin",
        "/sbin",
        "/bin",
    ];
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::env::split_paths(&path).chain(EXTRA.iter().map(PathBuf::from));
    let search = std::env::join_paths(dirs).ok()?;
    which::which_in(name, Some(search), ".").ok()
}

/// Run a program with no stdin, English output and a hard [`CMD_TIMEOUT`].
pub async fn run(program: &Path, args: &[&str]) -> Cmd {
    run_with_timeout(program, args, CMD_TIMEOUT).await
}

pub async fn run_with_timeout(program: &Path, args: &[&str], timeout: Duration) -> Cmd {
    let child = tokio::process::Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let child = match child {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Cmd::NotFound,
        Err(e) => return Cmd::SpawnError(e.to_string()),
    };
    // On timeout the future (and the child) is dropped, and kill_on_drop kills it.
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Err(_) => Cmd::TimedOut,
        Ok(Err(e)) => Cmd::SpawnError(e.to_string()),
        Ok(Ok(out)) => Cmd::Exited {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        },
    }
}

/// [`run`] a program looked up with [`which()`]; `NotFound` if it isn't installed.
async fn run_tool(bin: Option<&Path>, args: &[&str]) -> Cmd {
    match bin {
        Some(b) => run(b, args).await,
        None => Cmd::NotFound,
    }
}

/// Free space of the data dir, or of its nearest existing parent if it doesn't exist yet.
pub fn disk(data_dir: &Path) -> Result<DiskFacts, String> {
    let exists = data_dir.exists();
    let probed = data_dir
        .ancestors()
        .find(|p| p.exists())
        .unwrap_or(Path::new("/"))
        .to_path_buf();
    let probed = probed.canonicalize().unwrap_or(probed);
    let st =
        rustix::fs::statvfs(&probed).map_err(|e| format!("statvfs {}: {e}", probed.display()))?;
    Ok(DiskFacts {
        data_dir: data_dir.to_owned(),
        exists,
        free_bytes: mul_u64(st.f_bavail, st.f_frsize),
        total_bytes: mul_u64(st.f_blocks, st.f_frsize),
        probed,
    })
}

/// Normalize a Cloudflare Access `team_domain` by stripping any optional `https://` or `http://`
/// scheme prefix and trailing slashes.
pub(crate) fn normalize_cf_team_domain(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_scheme = if trimmed
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        &trimmed[8..]
    } else if trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
    {
        &trimmed[7..]
    } else {
        trimmed
    };
    without_scheme.trim_end_matches('/').to_owned()
}

/// Hardened HTTP GET probe: `Policy::none()` (no redirect following), explicit connect + total
/// timeouts, extra CA certificate support, and a strict 64 KiB body cap.
async fn http_get_probe(url: &str, ca_cert: Option<&PathBuf>) -> LabdProbe {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(HTTP_TIMEOUT)
        .timeout(HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none());
    match crate::client::load_extra_ca_certs(ca_cert) {
        Ok(certs) => {
            for cert in certs {
                builder = builder.add_root_certificate(cert);
            }
        }
        Err(e) => return LabdProbe::Unreachable(e.message()),
    }
    let client = match builder.build() {
        Ok(c) => c,
        Err(e) => return LabdProbe::Unreachable(e.to_string()),
    };
    let mut resp = match client.get(url).send().await {
        Ok(r) => r,
        Err(e) if e.is_timeout() => return LabdProbe::Unreachable("no answer within 3s".into()),
        Err(e) if e.is_connect() => return LabdProbe::Unreachable("connection refused".into()),
        Err(e) => return LabdProbe::Unreachable(e.to_string()),
    };
    let status = resp.status().as_u16();
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let remaining = MAX_PROBE_BODY_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= MAX_PROBE_BODY_BYTES {
            break;
        }
    }
    LabdProbe::Http {
        status,
        body: String::from_utf8_lossy(&buf).into_owned(),
    }
}

/// `GET https://<team_domain>/cdn-cgi/access/certs`.
pub async fn cf_jwks(team_domain: &str) -> LabdProbe {
    cf_jwks_with_ca(team_domain, None).await
}

/// `GET https://<team_domain>/cdn-cgi/access/certs` with optional extra CA bundle.
pub async fn cf_jwks_with_ca(team_domain: &str, ca_cert: Option<&PathBuf>) -> LabdProbe {
    let host = normalize_cf_team_domain(team_domain);
    let url = format!("https://{host}/cdn-cgi/access/certs");
    http_get_probe(&url, ca_cert).await
}

/// `GET <url>/api/health`.
pub async fn labd_health(url: &str) -> LabdProbe {
    labd_health_with_ca(url, None).await
}

/// `GET <url>/api/health` with optional extra CA bundle.
pub async fn labd_health_with_ca(url: &str, ca_cert: Option<&PathBuf>) -> LabdProbe {
    let url = format!("{}/api/health", url.trim_end_matches('/'));
    http_get_probe(&url, ca_cert).await
}

fn current_user() -> String {
    let uid = read("/proc/self/status")
        .and_then(|s| parse::proc_status_ids(&s).0)
        .unwrap_or_else(|| rustix::process::getuid().as_raw());
    let passwd = read("/etc/passwd").unwrap_or_default();
    let sudo_user = std::env::var("SUDO_USER")
        .ok()
        .filter(|u| !u.is_empty() && u != "root");
    if uid == 0
        && let Some(u) = sudo_user
    {
        return u;
    }
    parse::passwd_by_uid(&passwd, uid)
        .map(|e| e.name)
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_else(|| "you".into())
}

/// Read a top-level non-empty string key from a `labd.toml` document.
pub fn toml_get(text: &str, key: &str) -> Option<String> {
    let doc: toml::Value = toml::from_str(text).ok()?;
    doc.get(key)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// The user labd runs as: install.sh's drop-in `User=`, else `labd`.
fn labd_user() -> String {
    read("/etc/systemd/system/labd.service.d/10-install.conf")
        .and_then(|t| {
            t.lines()
                .find_map(|l| l.trim().strip_prefix("User=").map(|u| u.trim().to_owned()))
        })
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "labd".into())
}

/// Can `user` (uid/gid/groups) write and enter `dir`, by its mode bits? (Root can.)
fn writable_by(dir: &Path, uid: u32, gids: &[u32]) -> Option<bool> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(dir).ok()?;
    if uid == 0 {
        return Some(true);
    }
    let mode = m.mode();
    let bits = if m.uid() == uid {
        mode >> 6
    } else if gids.contains(&m.gid()) {
        mode >> 3
    } else {
        mode
    };
    Some(bits & 0o3 == 0o3)
}

/// The whole-disk sysfs folder for a block device name (a partition's parent; a
/// device-mapper device's first underlying disk).
fn disk_sysfs(name: &str, depth: u8) -> Option<PathBuf> {
    let p = Path::new("/sys/class/block")
        .join(name)
        .canonicalize()
        .ok()?;
    if depth < 4
        && let Some(slave) = std::fs::read_dir(p.join("slaves"))
            .ok()
            .and_then(|mut d| d.next())
            .and_then(std::result::Result::ok)
    {
        return disk_sysfs(&slave.file_name().to_string_lossy(), depth + 1);
    }
    if p.join("queue").is_dir() {
        Some(p)
    } else {
        p.parent()
            .filter(|q| q.join("queue").is_dir())
            .map(Path::to_path_buf)
    }
}

/// `(device name, spinning, USB)` of the disk a mount's source is on.
fn device_facts(source: &str) -> (Option<String>, Option<bool>, Option<bool>) {
    let Some(dev) = source.strip_prefix("/dev/") else {
        return (None, None, None);
    };
    let name = Path::new("/dev")
        .join(dev)
        .canonicalize()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| dev.to_owned());
    let Some(sys) = disk_sysfs(&name, 0) else {
        return (Some(name), None, None);
    };
    let rot = read(sys.join("queue/rotational")).map(|r| r.trim() == "1");
    let usb = Some(sys.to_string_lossy().contains("/usb"));
    let disk = sys.file_name().map(|n| n.to_string_lossy().into_owned());
    (disk.or(Some(name)), rot, usb)
}

/// Facts about `data_dir`, `library_dir` and `archive_dir`.
pub fn storage(opts: &Options, mounts: Option<&str>) -> Vec<StorageFacts> {
    let passwd = read("/etc/passwd").unwrap_or_default();
    let groups = read("/etc/group").unwrap_or_default();
    let user = labd_user();
    let ids = parse::passwd_by_name(&passwd, &user).map(|e| {
        let mut gids = vec![e.gid];
        for l in groups.lines() {
            let f: Vec<&str> = l.split(':').collect();
            if f.len() >= 4
                && f[3].split(',').any(|m| m == user)
                && let Ok(g) = f[2].parse()
            {
                gids.push(g);
            }
        }
        (e.uid, gids)
    });
    let parsed_mounts = mounts.map(lab_core::procfs::parse_mounts);
    let locs = [
        ("data", opts.data_dir.clone(), false, None::<PathBuf>),
        (
            "library",
            opts.library_dir
                .clone()
                .unwrap_or_else(|| opts.data_dir.join("images").join("iso")),
            opts.library_dir.is_none(),
            opts.library_mount.clone(),
        ),
        (
            "archive",
            opts.archive_dir
                .clone()
                .unwrap_or_else(|| opts.data_dir.join("archive")),
            opts.archive_dir.is_none(),
            opts.archive_mount.clone(),
        ),
    ];
    locs.into_iter()
        .map(|(kind, path, default_location, mount)| {
            let mounted = mount.as_ref().map(|m| {
                let c = m.canonicalize().unwrap_or(m.clone());
                parsed_mounts.as_deref().is_some_and(|entries| {
                    lab_core::procfs::mount_for(entries, &c).is_some_and(|x| x.mount_point == c)
                })
            });
            let exists = path.is_dir();
            let mut f = StorageFacts {
                kind,
                path: path.clone(),
                default_location,
                mount,
                mounted,
                exists,
                labd_user: ids.as_ref().map(|_| user.clone()),
                writable: None,
                free_bytes: None,
                total_bytes: None,
                device: None,
                rotational: None,
                usb: None,
            };
            if mounted == Some(false) {
                return f; // never look inside an empty mountpoint
            }
            let probe = path
                .ancestors()
                .find(|p| p.exists())
                .unwrap_or(Path::new("/"))
                .to_path_buf();
            f.writable = match &ids {
                Some((uid, gids)) => writable_by(&probe, *uid, gids),
                None => Some(
                    rustix::fs::access(
                        &probe,
                        rustix::fs::Access::WRITE_OK | rustix::fs::Access::EXEC_OK,
                    )
                    .is_ok(),
                ),
            };
            if let Ok(st) = rustix::fs::statvfs(&probe) {
                f.free_bytes = Some(mul_u64(st.f_bavail, st.f_frsize));
                f.total_bytes = Some(mul_u64(st.f_blocks, st.f_frsize));
            }
            let canon = probe.canonicalize().unwrap_or(probe);
            if let Some(m) = parsed_mounts
                .as_deref()
                .and_then(|entries| lab_core::procfs::mount_for(entries, &canon))
            {
                (f.device, f.rotational, f.usb) = device_facts(&m.source);
            }
            f
        })
        .collect()
}

/// Collect every controller fact doctor needs. Commands run concurrently, each bounded by [`CMD_TIMEOUT`].
pub async fn gather(opts: &Options) -> Facts {
    let docker_bin = which("docker");
    let cloudflared_bin = which("cloudflared");
    let systemctl = which("systemctl");
    let docker_fmt = ["info", "--format", parse::DOCKER_INFO_FORMAT];

    let (docker_info, cf_jwks_res, cloudflared_service, labd) = tokio::join!(
        run_tool(docker_bin.as_deref(), &docker_fmt),
        async {
            match opts.cf_team_domain.as_deref() {
                Some(domain) => Some(cf_jwks_with_ca(domain, opts.ca_cert.as_ref()).await),
                None => None,
            }
        },
        async {
            let res = run_tool(systemctl.as_deref(), &["is-active", "cloudflared-testlab"]).await;
            if matches!(&res, Cmd::Exited { code: Some(0), .. }) {
                res
            } else {
                let fallback = run_tool(systemctl.as_deref(), &["is-active", "cloudflared"]).await;
                if matches!(&fallback, Cmd::Exited { code: Some(0), .. }) {
                    fallback
                } else {
                    res
                }
            }
        },
        labd_health_with_ca(&opts.labd_url, opts.ca_cert.as_ref()),
    );

    let mounts = read("/proc/mounts");
    let storage = storage(opts, mounts.as_deref());
    Facts {
        distro: read("/etc/os-release").map_or(Distro::Other, |s| parse::distro(&s)),
        user: current_user(),
        docker_bin,
        docker_info,
        cf_team_domain: opts.cf_team_domain.clone(),
        cf_jwks: cf_jwks_res,
        cloudflared_bin,
        cloudflared_service,
        disk: disk(&opts.data_dir),
        storage,
        mounts,
        meminfo: read("/proc/meminfo"),
        labd_url: opts.labd_url.clone(),
        labd,
        config_error: opts.config_error.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn run_reports_not_found_and_timeouts() {
        assert_eq!(
            run(Path::new("/nonexistent/labctl-nope"), &[]).await,
            Cmd::NotFound
        );
        let sh = which("sh").expect("sh");
        let out = run(&sh, &["-c", "echo hi; echo oops >&2; exit 3"]).await;
        assert_eq!(
            out,
            Cmd::Exited {
                code: Some(3),
                stdout: "hi\n".into(),
                stderr: "oops\n".into()
            }
        );
        let start = std::time::Instant::now();
        let out = run_with_timeout(&sh, &["-c", "sleep 30"], Duration::from_millis(200)).await;
        assert_eq!(out, Cmd::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn disk_of_missing_dir_uses_parent() {
        let d = disk(Path::new("/definitely/not/here/labctl")).unwrap();
        assert!(!d.exists);
        assert_eq!(d.probed, PathBuf::from("/"));
        assert!(d.total_bytes >= d.free_bytes && d.total_bytes > 0);
    }

    #[test]
    fn normalize_cf_team_domain_strips_scheme_and_trailing_slash() {
        assert_eq!(
            normalize_cf_team_domain("https://myteam.cloudflareaccess.com/"),
            "myteam.cloudflareaccess.com"
        );
        assert_eq!(
            normalize_cf_team_domain("HTTPS://myteam.cloudflareaccess.com///"),
            "myteam.cloudflareaccess.com"
        );
        assert_eq!(
            normalize_cf_team_domain("  myteam.cloudflareaccess.com  "),
            "myteam.cloudflareaccess.com"
        );
    }

    #[tokio::test]
    async fn labd_health_refuses_redirects_and_caps_response_body() {
        use axum::http::StatusCode;
        use axum::response::IntoResponse as _;
        use axum::{Router, routing::get};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route(
                "/redirect/api/health",
                get(|| async {
                    (
                        StatusCode::FOUND,
                        [("location", "/target")],
                        "redirecting to login",
                    )
                        .into_response()
                }),
            )
            .route(
                "/huge/api/health",
                get(|| async { (StatusCode::OK, "x".repeat(MAX_PROBE_BODY_BYTES * 3)) }),
            );
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let redir = labd_health(&format!("http://{addr}/redirect")).await;
        assert_eq!(
            redir,
            LabdProbe::Http {
                status: 302,
                body: "redirecting to login".into(),
            },
            "probe must not follow redirects"
        );

        let huge = labd_health(&format!("http://{addr}/huge")).await;
        match huge {
            LabdProbe::Http { status, body } => {
                assert_eq!(status, 200);
                assert_eq!(body.len(), MAX_PROBE_BODY_BYTES);
            }
            other @ LabdProbe::Unreachable(_) => {
                panic!("expected capped Http response, got {other:?}")
            }
        }

        srv.abort();
    }
}
