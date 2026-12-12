//! Host fact-gathering (I/O) layer for `labctl doctor`.
//!
//! Reads `/proc`, `/etc`, and `/sys` files, runs external diagnostic commands with bounded
//! timeouts, and probes `labd`'s health endpoint concurrently to produce a raw [`Facts`] snapshot.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use super::parse::{self, Distro};
use super::{Cmd, DevAccess, DiskFacts, Facts, LabdProbe, StorageFacts};

/// No external command may take longer than this.
pub const CMD_TIMEOUT: Duration = Duration::from_secs(5);
/// labd health probe timeout.
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(3);

pub const DEFAULT_DATA_DIR: &str = "/var/lib/testlab";
pub const LIBVIRT_HOOK: &str = "/etc/libvirt/hooks/network";
pub const LIBVIRT_SAVE_DIR: &str = "/var/lib/libvirt/qemu/save";
/// Libvirt system URI with `no_tty=1` to suppress interactive TTY prompts.
const LIBVIRT_URI: &str = "qemu:///system?no_tty=1";
/// Error returned when non-interactive Polkit authorization fails before spawning `virsh`.
pub(crate) const POLKIT_UNAUTHORIZED_MSG: &str =
    "authentication required: not authorized for qemu:///system (polkit)";

/// Multiply two filesystem counter integers into `u64` portably across Linux (`u64`) and
/// macOS (`u32` `fsblkcnt_t`).
fn mul_u64(a: impl Into<u64>, b: impl Into<u64>) -> u64 {
    a.into().saturating_mul(b.into())
}

/// OVMF code images to look for, Secure Boot builds first (Arch, Debian/Ubuntu, Fedora).
pub const FIRMWARE_CANDIDATES: &[&str] = &[
    "/usr/share/edk2/x64/OVMF_CODE.secboot.4m.fd",
    "/usr/share/OVMF/x64/OVMF_CODE.secboot.4m.fd",
    "/usr/share/OVMF/OVMF_CODE_4M.secboot.fd",
    "/usr/share/OVMF/OVMF_CODE_4M.ms.fd",
    "/usr/share/OVMF/OVMF_CODE.secboot.fd",
    "/usr/share/edk2/ovmf/OVMF_CODE_4M.secboot.qcow2",
    "/usr/share/edk2/ovmf/OVMF_CODE.secboot.fd",
    "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
    "/usr/share/OVMF/OVMF_CODE_4M.fd",
    "/usr/share/OVMF/OVMF_CODE.fd",
    "/usr/share/edk2/ovmf/OVMF_CODE_4M.qcow2",
    "/usr/share/edk2/ovmf/OVMF_CODE.fd",
];

/// QEMU firmware descriptor folders (later ones override files with the same name).
pub const FIRMWARE_DESCRIPTOR_DIRS: &[&str] = &["/usr/share/qemu/firmware", "/etc/qemu/firmware"];

/// Where new Windows machines' Secure Boot keys come from: a descriptor listing an `x86_64`
/// Secure Boot template with keys enrolled, else the empty template labd enrolls itself
/// (and its copy in `<data_dir>/firmware` if made). Same choice as lab-libvirt's.
pub fn secure_boot_vars(data_dir: &Path) -> super::SecureBootVars {
    use std::collections::BTreeMap;
    let mut files: BTreeMap<String, PathBuf> = BTreeMap::new();
    for dir in FIRMWARE_DESCRIPTOR_DIRS {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                if e.path().extension().and_then(|s| s.to_str()) == Some("json") {
                    files.insert(e.file_name().to_string_lossy().into_owned(), e.path());
                }
            }
        }
    }
    let docs: Vec<String> = files
        .values()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect();
    let made = std::fs::read_dir(data_dir.join("firmware"))
        .ok()
        .and_then(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                        n.starts_with("OVMF_VARS.testlab-ms-")
                            && std::path::Path::new(n)
                                .extension()
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("fd"))
                    })
                })
                .max()
        });
    parse::secure_boot_vars(
        docs.iter().map(String::as_str),
        std::path::Path::exists,
        made,
    )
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

/// Whether the outcome of a non-interactive `pkcheck` allows invoking `virsh`.
fn pkcheck_allows_virsh(res: &Cmd) -> bool {
    matches!(res, Cmd::NotFound | Cmd::Exited { code: Some(0), .. })
}

/// Non-interactive Polkit check for `org.libvirt.unix.manage` so probing `qemu:///system`
/// never triggers an interactive desktop password prompt.
async fn libvirt_authorized_without_prompt(pkcheck: Option<&Path>) -> bool {
    if rustix::process::geteuid().is_root() {
        return true;
    }
    let Some(bin) = pkcheck else {
        return true;
    };
    let pid = std::process::id().to_string();
    // Explicitly omit `-u` / `--allow-user-interaction` so Polkit never spawns a prompt.
    let res = run(
        bin,
        &["--action-id", "org.libvirt.unix.manage", "--process", &pid],
    )
    .await;
    pkcheck_allows_virsh(&res)
}

fn kvm_access() -> DevAccess {
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
    {
        Ok(_) => DevAccess::Ok,
        Err(e) => match e.kind() {
            std::io::ErrorKind::NotFound => DevAccess::Missing,
            std::io::ErrorKind::PermissionDenied => DevAccess::Denied,
            _ => DevAccess::Other(e.to_string()),
        },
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

/// Free space for libvirt's managed-save directory (`/var/lib/libvirt/qemu/save`).
///
/// Walks up ancestors only on `ENOENT`; returns `None` on permission or other errors so
/// doctor never misreports `/` when `save` is restricted or bind-mounted elsewhere.
pub fn hibernate_save_disk(save_dir: &Path) -> Option<DiskFacts> {
    let mut cur = Some(save_dir);
    while let Some(p) = cur {
        match rustix::fs::statvfs(p) {
            Ok(st) => {
                let exists = p == save_dir;
                let probed = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
                return Some(DiskFacts {
                    data_dir: save_dir.to_owned(),
                    exists,
                    free_bytes: mul_u64(st.f_bavail, st.f_frsize),
                    total_bytes: mul_u64(st.f_blocks, st.f_frsize),
                    probed,
                });
            }
            Err(rustix::io::Errno::NOENT) => {
                cur = p.parent();
            }
            Err(_) => return None,
        }
    }
    None
}

/// `GET https://<team_domain>/cdn-cgi/access/certs`.
pub async fn cf_jwks(team_domain: &str) -> LabdProbe {
    let client = match reqwest::Client::builder().timeout(HTTP_TIMEOUT).build() {
        Ok(c) => c,
        Err(e) => return LabdProbe::Unreachable(e.to_string()),
    };
    let url = format!("https://{}/cdn-cgi/access/certs", team_domain.trim());
    match client.get(&url).send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            LabdProbe::Http {
                status,
                body: resp.text().await.unwrap_or_default(),
            }
        }
        Err(e) if e.is_timeout() => LabdProbe::Unreachable("no answer within 3s".into()),
        Err(e) if e.is_connect() => LabdProbe::Unreachable("connection refused".into()),
        Err(e) => LabdProbe::Unreachable(e.to_string()),
    }
}

/// `GET <url>/api/health`.
pub async fn labd_health(url: &str) -> LabdProbe {
    let client = match reqwest::Client::builder().timeout(HTTP_TIMEOUT).build() {
        Ok(c) => c,
        Err(e) => return LabdProbe::Unreachable(e.to_string()),
    };
    let url = format!("{}/api/health", url.trim_end_matches('/'));
    match client.get(&url).send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            LabdProbe::Http {
                status,
                body: resp.text().await.unwrap_or_default(),
            }
        }
        Err(e) if e.is_timeout() => LabdProbe::Unreachable("no answer within 3s".into()),
        Err(e) if e.is_connect() => LabdProbe::Unreachable("connection refused".into()),
        Err(e) => LabdProbe::Unreachable(e.to_string()),
    }
}

struct Who {
    user: String,
    uid: u32,
    via_sudo: bool,
    process_gids: Vec<u32>,
    user_primary_gid: Option<u32>,
}

fn who() -> Who {
    let (uid, process_gids) =
        read("/proc/self/status").map_or((None, Vec::new()), |s| parse::proc_status_ids(&s));
    let uid = uid.unwrap_or(u32::MAX);
    let passwd = read("/etc/passwd").unwrap_or_default();
    let sudo_user = std::env::var("SUDO_USER")
        .ok()
        .filter(|u| !u.is_empty() && u != "root");
    let via_sudo = uid == 0 && sudo_user.is_some();
    let user = match (&sudo_user, via_sudo) {
        (Some(u), true) => u.clone(),
        _ => parse::passwd_by_uid(&passwd, uid)
            .map(|e| e.name)
            .or_else(|| std::env::var("USER").ok())
            .unwrap_or_else(|| "you".into()),
    };
    let user_primary_gid = parse::passwd_by_name(&passwd, &user).map(|e| e.gid);
    Who {
        user,
        uid,
        via_sudo,
        process_gids,
        user_primary_gid,
    }
}

/// A top-level `key = "value"` of a TOML file (like deploy/install.sh's `toml_get`: the last
/// one before the first `[table]`).
pub fn toml_get(text: &str, key: &str) -> Option<String> {
    let mut found = None;
    for line in text.lines() {
        let t = line.trim_start();
        if t.starts_with('[') {
            break;
        }
        if let Some(rest) = t.strip_prefix(key)
            && let Some(v) = rest.trim_start().strip_prefix('=')
        {
            let v = v.trim();
            if let Some(inner) = v.strip_prefix('"')
                && let Some(end) = inner.find('"')
            {
                found = Some(inner[..end].to_owned());
            }
        }
    }
    found.filter(|v| !v.is_empty())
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

/// Collect every fact doctor needs. Commands run concurrently, each bounded by [`CMD_TIMEOUT`].
pub async fn gather(opts: &Options) -> Facts {
    let virsh = which("virsh");
    let pkcheck = which("pkcheck");
    let swtpm = which("swtpm");
    let docker_bin = which("docker");
    let iptables = which("iptables");
    let cloudflared_bin = which("cloudflared");
    let systemctl = which("systemctl");
    let ldd = which("ldd");

    let virsh_args = |extra: &'static [&'static str]| {
        let mut a = vec!["-c", LIBVIRT_URI];
        a.extend_from_slice(extra);
        a
    };
    let ver_args = virsh_args(&["version"]);
    let net_args = virsh_args(&["net-info", "default"]);
    let swtpm_str = swtpm.as_ref().map(|p| p.to_string_lossy().into_owned());
    let ldd_args: Vec<&str> = swtpm_str.as_deref().into_iter().collect();
    let docker_fmt = ["info", "--format", parse::DOCKER_INFO_FORMAT];

    let (
        (virsh_version, virsh_net_info),
        swtpm_ldd,
        docker_info,
        iptables_docker_user,
        iptables_forward,
        cf_jwks_res,
        cloudflared_service,
        labd,
    ) = tokio::join!(
        async {
            let Some(virsh_bin) = virsh.as_deref() else {
                return (Cmd::NotFound, Cmd::NotFound);
            };
            if !libvirt_authorized_without_prompt(pkcheck.as_deref()).await {
                return (
                    Cmd::err(1, POLKIT_UNAUTHORIZED_MSG),
                    Cmd::err(1, POLKIT_UNAUTHORIZED_MSG),
                );
            }
            tokio::join!(run(virsh_bin, &ver_args), run(virsh_bin, &net_args))
        },
        async {
            if swtpm.is_some() {
                run_tool(ldd.as_deref(), &ldd_args).await
            } else {
                Cmd::NotFound
            }
        },
        run_tool(docker_bin.as_deref(), &docker_fmt),
        run_tool(iptables.as_deref(), &["-S", "DOCKER-USER"]),
        run_tool(iptables.as_deref(), &["-S", "FORWARD"]),
        async {
            match opts.cf_team_domain.as_deref() {
                Some(domain) => Some(cf_jwks(domain).await),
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
        labd_health(&opts.labd_url),
    );

    let who = who();
    let mounts = read("/proc/mounts");
    let storage = storage(opts, mounts.as_deref());
    Facts {
        distro: read("/etc/os-release").map_or(Distro::Other, |s| parse::distro(&s)),
        user: who.user,
        uid: who.uid,
        via_sudo: who.via_sudo,
        process_gids: who.process_gids,
        user_primary_gid: who.user_primary_gid,
        etc_group: read("/etc/group"),
        cpuinfo: read("/proc/cpuinfo"),
        kvm: kvm_access(),
        virsh_version,
        virsh_net_info,
        swtpm,
        swtpm_setup: which("swtpm_setup"),
        swtpm_ldd,
        firmware: FIRMWARE_CANDIDATES
            .iter()
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .collect(),
        secure_boot_vars: secure_boot_vars(&opts.data_dir),
        qemu_img: which("qemu-img"),
        xorriso: which("xorriso"),
        docker_bin,
        docker_info,
        iptables_docker_user,
        iptables_forward,
        libvirt_hook: read(LIBVIRT_HOOK),
        cf_team_domain: opts.cf_team_domain.clone(),
        cf_jwks: cf_jwks_res,
        cloudflared_bin,
        cloudflared_service,
        disk: disk(&opts.data_dir),
        hibernate_save: hibernate_save_disk(Path::new(LIBVIRT_SAVE_DIR)),
        storage,
        mounts,
        meminfo: read("/proc/meminfo"),
        ksm_run: read("/sys/kernel/mm/ksm/run"),
        labd_url: opts.labd_url.clone(),
        labd,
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
    fn pkcheck_decision_allows_only_authorized_or_missing_binary() {
        assert!(pkcheck_allows_virsh(&Cmd::ok("")));
        assert!(pkcheck_allows_virsh(&Cmd::NotFound));
        assert!(!pkcheck_allows_virsh(&Cmd::err(
            2,
            "Authorization requires authentication and -u wasn't passed."
        )));
        assert!(!pkcheck_allows_virsh(&Cmd::err(1, "Not authorized.")));
        assert!(!pkcheck_allows_virsh(&Cmd::TimedOut));
    }
}
