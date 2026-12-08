//! The IO half of doctor: read files, run commands (each with a timeout), probe labd.
//! Everything runs concurrently, so a full run takes about as long as the slowest probe.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use super::parse::{self, Distro};
use super::{Bootloader, Cmd, DevAccess, DiskFacts, Facts, LabdProbe};

/// No external command may take longer than this.
pub const CMD_TIMEOUT: Duration = Duration::from_secs(5);
/// labd health probe timeout.
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(3);

pub const DEFAULT_DATA_DIR: &str = "/srv/controlup/testlab-data";
pub const DEFAULT_TAILSCALE_SOCKET: &str = "/var/run/tailscale/tailscaled.sock";
pub const LIBVIRT_HOOK: &str = "/etc/libvirt/hooks/network";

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

pub const CDI_CANDIDATES: &[&str] = &["/etc/cdi/nvidia.yaml", "/var/run/cdi/nvidia.yaml"];

#[derive(Debug, Clone)]
pub struct Options {
    pub data_dir: PathBuf,
    pub labd_url: String,
    pub tailscale_socket: PathBuf,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            data_dir: DEFAULT_DATA_DIR.into(),
            labd_url: crate::client::DEFAULT_URL.into(),
            tailscale_socket: DEFAULT_TAILSCALE_SOCKET.into(),
        }
    }
}

fn read(path: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Find `name` on `$PATH`, plus the sbin dirs (non-root PATHs often lack them).
pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(
            [
                "/usr/local/sbin",
                "/usr/local/bin",
                "/usr/sbin",
                "/usr/bin",
                "/sbin",
                "/bin",
            ]
            .into_iter()
            .map(PathBuf::from),
        )
        .map(|d| d.join(name))
        .find(|p| is_executable(p))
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

/// [`run`] a program looked up with [`which`]; `NotFound` if it isn't installed.
async fn run_tool(bin: Option<&Path>, args: &[&str]) -> Cmd {
    match bin {
        Some(b) => run(b, args).await,
        None => Cmd::NotFound,
    }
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

fn dir_has_entries(p: &str) -> bool {
    std::fs::read_dir(p).is_ok_and(|mut d| d.next().is_some())
}

fn bootloader() -> Bootloader {
    if Path::new("/etc/default/grub").exists() {
        Bootloader::Grub
    } else if Path::new("/boot/loader/entries").is_dir()
        || Path::new("/efi/loader/entries").is_dir()
    {
        Bootloader::SystemdBoot
    } else {
        Bootloader::Unknown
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
    let st = nix::sys::statvfs::statvfs(&probed)
        .map_err(|e| format!("statvfs {}: {e}", probed.display()))?;
    let frag = st.fragment_size() as u64;
    Ok(DiskFacts {
        data_dir: data_dir.to_owned(),
        exists,
        free_bytes: st.blocks_available() as u64 * frag,
        total_bytes: st.blocks() as u64 * frag,
        probed,
    })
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
    let (uid, process_gids) = read("/proc/self/status")
        .map(|s| parse::proc_status_ids(&s))
        .unwrap_or((None, Vec::new()));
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

/// Collect every fact doctor needs. Commands run concurrently, each bounded by [`CMD_TIMEOUT`].
pub async fn gather(opts: &Options) -> Facts {
    let virsh = which("virsh");
    let swtpm = which("swtpm");
    let docker_bin = which("docker");
    let iptables = which("iptables");
    let nvidia_smi = which("nvidia-smi");
    let tailscale = which("tailscale");
    let ldd = which("ldd");

    let virsh_args = |extra: &'static [&'static str]| {
        let mut a = vec!["-c", "qemu:///system"];
        a.extend_from_slice(extra);
        a
    };
    let ver_args = virsh_args(&["version"]);
    let net_args = virsh_args(&["net-info", "default"]);
    let swtpm_str = swtpm.as_ref().map(|p| p.to_string_lossy().into_owned());
    let ldd_args: Vec<&str> = swtpm_str.as_deref().into_iter().collect();
    let docker_fmt = ["info", "--format", parse::DOCKER_INFO_FORMAT];

    let (
        virsh_version,
        virsh_net_info,
        swtpm_ldd,
        docker_info,
        iptables_docker_user,
        iptables_forward,
        nvidia_smi_out,
        tailscale_status,
        labd,
    ) = tokio::join!(
        run_tool(virsh.as_deref(), &ver_args),
        run_tool(virsh.as_deref(), &net_args),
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
        run_tool(nvidia_smi.as_deref(), &["-q"]),
        run_tool(tailscale.as_deref(), &["status", "--json"]),
        labd_health(&opts.labd_url),
    );

    let who = who();
    Facts {
        distro: read("/etc/os-release")
            .map(|s| parse::distro(&s))
            .unwrap_or(Distro::Other),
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
        qemu_img: which("qemu-img"),
        xorriso: which("xorriso"),
        docker_bin,
        docker_info,
        iptables_docker_user,
        iptables_forward,
        libvirt_hook: read(LIBVIRT_HOOK),
        iommu_active: dir_has_entries("/sys/kernel/iommu_groups")
            || dir_has_entries("/sys/class/iommu"),
        bootloader: bootloader(),
        nvidia_smi: nvidia_smi_out,
        nvidia_ctk: which("nvidia-ctk"),
        cdi_specs: CDI_CANDIDATES
            .iter()
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .collect(),
        tailscale_status,
        tailscale_socket: opts.tailscale_socket.clone(),
        tailscale_socket_present: opts.tailscale_socket.exists(),
        disk: disk(&opts.data_dir),
        mounts: read("/proc/mounts"),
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
}
