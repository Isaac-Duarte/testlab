//! Pure parsers for the text that doctor reads from `/proc`, `/etc` and external commands.
//! No IO here: every function takes the raw text and is unit-tested with fixture strings.

use std::path::{Path, PathBuf};

use serde::Deserialize;

// ---------- /proc/cpuinfo ----------

/// Hardware virtualization extension advertised by the CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtFlag {
    /// Intel VT-x.
    Vmx,
    /// AMD-V.
    Svm,
}

impl VirtFlag {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Vmx => "Intel VT-x (vmx)",
            Self::Svm => "AMD-V (svm)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuVendor {
    Intel,
    Amd,
    Other,
}

/// `vmx`/`svm` from the first `flags` line (x86). Matches whole words only.
pub fn cpu_virt_flag(cpuinfo: &str) -> Option<VirtFlag> {
    let flags = cpuinfo
        .lines()
        .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim() == "flags"))?
        .1;
    flags.split_whitespace().find_map(|f| match f {
        "vmx" => Some(VirtFlag::Vmx),
        "svm" => Some(VirtFlag::Svm),
        _ => None,
    })
}

pub fn cpu_vendor(cpuinfo: &str) -> CpuVendor {
    let vendor = cpuinfo
        .lines()
        .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim() == "vendor_id"))
        .map(|(_, v)| v.trim());
    match vendor {
        Some("GenuineIntel") => CpuVendor::Intel,
        Some("AuthenticAMD") => CpuVendor::Amd,
        _ => CpuVendor::Other,
    }
}

// ---------- ldd ----------

/// Libraries `ldd` reports as `=> not found`.
pub fn ldd_missing(output: &str) -> Vec<String> {
    output
        .lines()
        .filter(|l| l.contains("not found"))
        .filter_map(|l| l.split("=>").next())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

// ---------- virsh ----------

/// `virsh net-info <net>` output.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetInfo {
    pub active: bool,
    pub autostart: bool,
    pub bridge: Option<String>,
}

pub fn virsh_net_info(output: &str) -> Option<NetInfo> {
    let mut info = NetInfo::default();
    let mut seen = false;
    for line in output.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "Active" => {
                info.active = v == "yes";
                seen = true;
            }
            "Autostart" => info.autostart = v == "yes",
            "Bridge" if !v.is_empty() => info.bridge = Some(v.to_owned()),
            _ => {}
        }
    }
    seen.then_some(info)
}

/// `virsh version`: (`Using library` version, `Running hypervisor`), e.g. ("12.10.0", "QEMU 11.1.3").
pub fn virsh_version(output: &str) -> (Option<String>, Option<String>) {
    let get = |key: &str| {
        output
            .lines()
            .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim() == key))
            .map(|(_, v)| v.trim().to_owned())
    };
    let lib = get("Using library").map(|v| v.trim_start_matches("libvirt ").to_owned());
    (lib, get("Running hypervisor"))
}

// ---------- nvidia-smi ----------

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NvidiaInfo {
    pub driver_version: Option<String>,
    pub gpus: Vec<NvidiaGpu>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NvidiaGpu {
    pub name: String,
    /// `Some(true)` when the GPU reports an NVENC encoder, `Some(false)` when it reports the
    /// encoder as N/A / not supported, `None` when the output doesn't say.
    pub nvenc: Option<bool>,
}

fn kv(line: &str) -> Option<(&str, &str)> {
    line.split_once(" : ")
        .or_else(|| line.split_once(':'))
        .map(|(k, v)| (k.trim(), v.trim()))
}

fn na(v: &str) -> bool {
    let v = v
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
    v == "n/a" || v.contains("not supported") || v.contains("unsupported")
}

/// Parse `nvidia-smi -q`. The driver version may carry a trailing note
/// (`620.73.04 [Deprecated; ...]`); we keep only the version.
pub fn nvidia_smi_q(output: &str) -> NvidiaInfo {
    let mut info = NvidiaInfo::default();
    let mut kmd: Option<String> = None;
    // Section we're in, by indentation level: 4 = GPU-level section, 8 = sub-key.
    let mut section = String::new();
    for line in output.lines() {
        let indent = line.len() - line.trim_start().len();
        let Some((k, v)) = kv(line) else {
            // A header line without a colon, e.g. "    Encoder Stats".
            let t = line.trim();
            if indent == 4 && !t.is_empty() {
                section = t.to_owned();
            }
            if indent == 0 && t.starts_with("GPU ") {
                info.gpus.push(NvidiaGpu::default());
                section.clear();
            }
            continue;
        };
        let first_word = |s: &str| s.split_whitespace().next().unwrap_or("").to_owned();
        match (indent, k) {
            (0, "Driver Version") => info.driver_version = Some(first_word(v)),
            (0, "KMD Version") => kmd = Some(first_word(v)),
            (0, _) if k.starts_with("GPU ") => {
                info.gpus.push(NvidiaGpu::default());
                section.clear();
            }
            (4, "Product Name") => {
                if let Some(g) = info.gpus.last_mut() {
                    g.name = v.to_owned();
                }
            }
            (4, _) if v.is_empty() => section = k.to_owned(),
            (8, key) => {
                let Some(g) = info.gpus.last_mut() else {
                    continue;
                };
                let about_encoder = (section == "Encoder Stats" && key == "Active Sessions")
                    || (section == "Utilization" && key == "Encoder");
                if about_encoder {
                    let has = !na(v);
                    // Any "N/A" wins over a numeric value from the other section.
                    g.nvenc = Some(g.nvenc.unwrap_or(true) && has);
                }
            }
            _ => {}
        }
    }
    if info.driver_version.as_deref().is_none_or(str::is_empty) {
        info.driver_version = kmd;
    }
    info
}

// ---------- tailscale ----------

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TailscaleStatus {
    #[serde(rename = "BackendState", default)]
    pub backend_state: String,
    /// `null` when logged out.
    #[serde(rename = "TailscaleIPs", default)]
    pub ips: Option<Vec<String>>,
    #[serde(rename = "Self", default)]
    pub self_node: Option<TailscaleSelf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TailscaleSelf {
    #[serde(rename = "HostName", default)]
    pub host_name: String,
    #[serde(rename = "DNSName", default)]
    pub dns_name: String,
}

pub fn tailscale_status(json: &str) -> Option<TailscaleStatus> {
    serde_json::from_str(json).ok()
}

// ---------- /proc/meminfo ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemInfo {
    pub total_kib: u64,
    pub available_kib: u64,
}

pub fn meminfo(text: &str) -> Option<MemInfo> {
    let get = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))
            .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
    };
    Some(MemInfo {
        total_kib: get("MemTotal")?,
        available_kib: get("MemAvailable")?,
    })
}

// ---------- /proc/mounts ----------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub device: String,
    pub mount_point: PathBuf,
    pub fstype: String,
}

/// `/proc/mounts` escapes spaces etc. as octal (`\040`).
fn unescape_mount(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let octal = b
            .get(i + 1..i + 4)
            .filter(|d| d.iter().all(u8::is_ascii_digit));
        if b[i] == b'\\'
            && let Some(d) = octal
            && let Ok(n) = u8::from_str_radix(std::str::from_utf8(d).unwrap_or(""), 8)
        {
            out.push(n);
            i += 4;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The mount that contains `path` (longest matching mount point; later mounts win ties).
pub fn mount_for(mounts: &str, path: &Path) -> Option<Mount> {
    let mut best: Option<Mount> = None;
    for line in mounts.lines() {
        let mut f = line.split_whitespace();
        let (Some(dev), Some(mp), Some(fs)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        let mp = PathBuf::from(unescape_mount(mp));
        if !path.starts_with(&mp) {
            continue;
        }
        let longer = best
            .as_ref()
            .is_none_or(|b| mp.as_os_str().len() >= b.mount_point.as_os_str().len());
        if longer {
            best = Some(Mount {
                device: unescape_mount(dev),
                mount_point: mp,
                fstype: fs.to_owned(),
            });
        }
    }
    best
}

// ---------- users and groups ----------

/// `Uid:` (real) and `Groups:` from `/proc/self/status`.
pub fn proc_status_ids(text: &str) -> (Option<u32>, Vec<u32>) {
    let mut uid = None;
    let mut groups = Vec::new();
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("Uid:") {
            uid = v.split_whitespace().next().and_then(|s| s.parse().ok());
        } else if let Some(v) = line.strip_prefix("Groups:") {
            groups = v
                .split_whitespace()
                .filter_map(|s| s.parse().ok())
                .collect();
        }
    }
    (uid, groups)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupEntry {
    pub gid: u32,
    pub members: Vec<String>,
}

/// Look up `name` in `/etc/group` text.
pub fn group_entry(etc_group: &str, name: &str) -> Option<GroupEntry> {
    etc_group.lines().find_map(|l| {
        let mut f = l.split(':');
        if f.next()? != name {
            return None;
        }
        let _pw = f.next();
        let gid = f.next()?.trim().parse().ok()?;
        let members = f
            .next()
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        Some(GroupEntry { gid, members })
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasswdEntry {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
}

fn passwd_entries(etc_passwd: &str) -> impl Iterator<Item = PasswdEntry> + '_ {
    etc_passwd.lines().filter_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        Some(PasswdEntry {
            name: f.first()?.to_string(),
            uid: f.get(2)?.parse().ok()?,
            gid: f.get(3)?.parse().ok()?,
        })
    })
}

pub fn passwd_by_uid(etc_passwd: &str, uid: u32) -> Option<PasswdEntry> {
    passwd_entries(etc_passwd).find(|e| e.uid == uid)
}

pub fn passwd_by_name(etc_passwd: &str, name: &str) -> Option<PasswdEntry> {
    passwd_entries(etc_passwd).find(|e| e.name == name)
}

// ---------- iptables ----------

/// Does `iptables -S DOCKER-USER` output ACCEPT traffic in *and* out of `iface`?
/// Rules may name it exactly (`virbr0`) or with iptables' `+` wildcard (`virbr+`, which
/// deploy/install.sh's testlab-docker-user.service adds).
pub fn iptables_allows_iface(rules: &str, iface: &str) -> bool {
    let matches = |pat: &str| match pat.strip_suffix('+') {
        Some(prefix) => iface.starts_with(prefix),
        None => pat == iface,
    };
    let has = |dir: &str| {
        rules.lines().any(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            w.first() == Some(&"-A")
                && w.windows(2).any(|p| p[0] == dir && matches(p[1]))
                && w.windows(2).any(|p| p[0] == "-j" && p[1] == "ACCEPT")
        })
    };
    has("-i") && has("-o")
}

/// Default policy from `iptables -S FORWARD` (`-P FORWARD DROP` → "DROP").
pub fn iptables_policy(rules: &str, chain: &str) -> Option<String> {
    rules.lines().find_map(|l| {
        let w: Vec<&str> = l.split_whitespace().collect();
        (w.len() >= 3 && w[0] == "-P" && w[1] == chain).then(|| w[2].to_owned())
    })
}

/// iptables output that means "you need to be root to read this".
pub fn needs_root(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    s.contains("permission denied") || s.contains("must be root") || s.contains("not permitted")
}

// ---------- docker ----------

/// Output of `docker info --format '{{.ServerVersion}}|{{range $k, $v := .Runtimes}}{{$k}},{{end}}'`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerInfo {
    pub server_version: String,
    pub runtimes: Vec<String>,
}

pub const DOCKER_INFO_FORMAT: &str =
    "{{.ServerVersion}}|{{range $k, $v := .Runtimes}}{{$k}},{{end}}";

pub fn docker_info(output: &str) -> Option<DockerInfo> {
    let line = output.lines().map(str::trim).find(|l| !l.is_empty())?;
    let (ver, rts) = line.split_once('|')?;
    if ver.is_empty() {
        return None;
    }
    Some(DockerInfo {
        server_version: ver.to_owned(),
        runtimes: rts
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
    })
}

// ---------- /etc/os-release ----------

/// Package-manager family, for "Fix:" commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Distro {
    Arch,
    Debian,
    Fedora,
    Other,
}

pub fn distro(os_release: &str) -> Distro {
    let get = |key: &str| {
        os_release
            .lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .map(|v| v.trim().trim_matches('"').to_ascii_lowercase())
            .unwrap_or_default()
    };
    let ids = format!("{} {}", get("ID"), get("ID_LIKE"));
    let has = |w: &str| ids.split_whitespace().any(|x| x == w);
    if has("arch") {
        Distro::Arch
    } else if has("debian") || has("ubuntu") {
        Distro::Debian
    } else if has("fedora") || has("rhel") || has("centos") {
        Distro::Fedora
    } else {
        Distro::Other
    }
}

// ---------- labd ----------

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Health {
    pub status: String,
    #[serde(default)]
    pub version: String,
}

pub fn labd_health(json: &str) -> Option<Health> {
    serde_json::from_str(json).ok()
}

// ---------- QEMU firmware descriptors (Secure Boot keys, WP-24) ----------

/// Pick the Secure Boot NVRAM template from QEMU firmware descriptors (in priority order):
/// one with Microsoft's keys enrolled if any, else the first empty one (labd enrolls a copy,
/// `made` if it exists). Only x86_64 q35 flash builds with a separate template count.
pub fn secure_boot_vars<'a>(
    docs: impl IntoIterator<Item = &'a str>,
    exists: impl Fn(&Path) -> bool,
    made: Option<PathBuf>,
) -> super::SecureBootVars {
    let mut empty: Option<PathBuf> = None;
    for doc in docs {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(doc) else {
            continue;
        };
        let strs = |key: &str| -> Vec<String> {
            v.get(key)
                .and_then(|a| a.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|s| s.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        let features = strs("features");
        let has = |f: &str| features.iter().any(|x| x == f);
        if !strs("interface-types").iter().any(|s| s == "uefi")
            || !has("secure-boot")
            || has("amd-sev-es")
            || has("amd-sev-snp")
            || has("intel-tdx")
        {
            continue;
        }
        let q35 = v
            .get("targets")
            .and_then(|t| t.as_array())
            .is_some_and(|t| {
                t.iter().any(|t| {
                    t.get("architecture").and_then(|a| a.as_str()) == Some("x86_64")
                        && t.get("machines")
                            .and_then(|m| m.as_array())
                            .is_some_and(|m| {
                                m.iter()
                                    .filter_map(|g| g.as_str())
                                    .any(|g| g.starts_with("pc-q35") || g == "q35")
                            })
                })
            });
        let Some(vars) = v
            .pointer("/mapping/nvram-template/filename")
            .and_then(|f| f.as_str())
            .map(PathBuf::from)
        else {
            continue;
        };
        if !q35 || !exists(&vars) {
            continue;
        }
        if has("enrolled-keys") {
            return super::SecureBootVars::Distro(vars);
        }
        if empty.is_none() {
            empty = Some(vars);
        }
    }
    match empty {
        Some(template) => super::SecureBootVars::Testlab { template, made },
        None => super::SecureBootVars::Missing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::fixtures::{NVIDIA_SMI_Q, TAILSCALE_RUNNING};

    const CPUINFO_INTEL: &str = "processor\t: 0\nvendor_id\t: GenuineIntel\ncpu family\t: 6\nflags\t\t: fpu vme de pse tsc msr pae mce cx8 apic sep mtrr vmx smx est tm2 ssse3\nbugs\t\t: spectre_v1\n\nprocessor\t: 1\nvendor_id\t: GenuineIntel\nflags\t\t: fpu vmx\n";
    const CPUINFO_AMD: &str =
        "processor\t: 0\nvendor_id\t: AuthenticAMD\nflags\t\t: fpu vme svm extapic cr8_legacy\n";
    const CPUINFO_NONE: &str = "processor\t: 0\nvendor_id\t: GenuineIntel\nflags\t\t: fpu vme de pse tsc msr pae vmxx svm_lock\n";

    #[test]
    fn cpuinfo_flags() {
        assert_eq!(cpu_virt_flag(CPUINFO_INTEL), Some(VirtFlag::Vmx));
        assert_eq!(cpu_virt_flag(CPUINFO_AMD), Some(VirtFlag::Svm));
        // Whole words only: "vmxx"/"svm_lock" don't count.
        assert_eq!(cpu_virt_flag(CPUINFO_NONE), None);
        assert_eq!(cpu_virt_flag(""), None);
        assert_eq!(cpu_vendor(CPUINFO_INTEL), CpuVendor::Intel);
        assert_eq!(cpu_vendor(CPUINFO_AMD), CpuVendor::Amd);
        assert_eq!(cpu_vendor("vendor_id : CentaurHauls"), CpuVendor::Other);
    }

    const LDD_OK: &str = "\tlinux-vdso.so.1 (0x00007f1362b49000)\n\tlibswtpm_libtpms.so.0 => /usr/lib/swtpm/libswtpm_libtpms.so.0 (0x00007f1362ac8000)\n\tlibcrypto.so.4 => /usr/lib/libcrypto.so.4 (0x00007f1361e00000)\n\t/lib64/ld-linux-x86-64.so.2 => /usr/lib64/ld-linux-x86-64.so.2 (0x00007f1362b4b000)\n";
    const LDD_BROKEN: &str = "\tlinux-vdso.so.1 (0x00007ffd)\n\tlibcrypto.so.4 => not found\n\tlibtpms.so.0 => /usr/lib/libtpms.so.0 (0x00007f13627e9000)\n\tlibjson-glib-1.0.so.0 => not found\n";

    #[test]
    fn ldd_output() {
        assert!(ldd_missing(LDD_OK).is_empty());
        assert_eq!(
            ldd_missing(LDD_BROKEN),
            vec!["libcrypto.so.4", "libjson-glib-1.0.so.0"]
        );
    }

    const NET_INFO: &str = "Name:           default\nUUID:           c4426a9f-71d5-4128-ad1f-69e73331ef15\nActive:         yes\nPersistent:     yes\nAutostart:      yes\nBridge:         virbr0\n\n";
    const NET_INFO_DOWN: &str = "Name:           default\nUUID:           c4426a9f\nActive:         no\nPersistent:     yes\nAutostart:      no\nBridge:         virbr0\n";

    #[test]
    fn net_info() {
        assert_eq!(
            virsh_net_info(NET_INFO),
            Some(NetInfo {
                active: true,
                autostart: true,
                bridge: Some("virbr0".into())
            })
        );
        let down = virsh_net_info(NET_INFO_DOWN).unwrap();
        assert!(!down.active && !down.autostart);
        assert_eq!(
            virsh_net_info("error: failed to get network 'default'"),
            None
        );
    }

    #[test]
    fn virsh_version_output() {
        let out = "Compiled against library: libvirt 12.10.0\nUsing library: libvirt 12.10.0\nUsing API: QEMU 12.10.0\nRunning hypervisor: QEMU 11.1.3\n\n";
        assert_eq!(
            virsh_version(out),
            (Some("12.10.0".into()), Some("QEMU 11.1.3".into()))
        );
        assert_eq!(virsh_version(""), (None, None));
    }

    const NVIDIA_SMI_Q_NO_NVENC: &str = "
Driver Version                            : 550.54.15
CUDA Version                              : 12.4

Attached GPUs                             : 2
GPU 00000000:3B:00.0
    Product Name                          : NVIDIA A100-PCIE-40GB
    Utilization
        Gpu                               : 0 %
        Encoder                           : N/A
    Encoder Stats
        Active Sessions                   : N/A
        Average FPS                       : N/A
GPU 00000000:5E:00.0
    Product Name                          : NVIDIA GeForce RTX 3090
    Utilization
        Encoder                           : 3 %
    Encoder Stats
        Active Sessions                   : 1
";

    #[test]
    fn nvidia_smi_parsing() {
        let i = nvidia_smi_q(NVIDIA_SMI_Q);
        assert_eq!(i.driver_version.as_deref(), Some("620.73.04"));
        assert_eq!(
            i.gpus,
            vec![NvidiaGpu {
                name: "NVIDIA RTX A6000".into(),
                nvenc: Some(true)
            }]
        );

        let i = nvidia_smi_q(NVIDIA_SMI_Q_NO_NVENC);
        assert_eq!(i.driver_version.as_deref(), Some("550.54.15"));
        assert_eq!(i.gpus.len(), 2);
        assert_eq!(i.gpus[0].name, "NVIDIA A100-PCIE-40GB");
        assert_eq!(i.gpus[0].nvenc, Some(false));
        assert_eq!(i.gpus[1].nvenc, Some(true));

        // Only KMD version given: fall back to it. No encoder info: unknown.
        let i = nvidia_smi_q("KMD Version : 700.1.2\nGPU 00000000:01:00.0\n    Product Name : X\n");
        assert_eq!(i.driver_version.as_deref(), Some("700.1.2"));
        assert_eq!(i.gpus[0].nvenc, None);
    }

    #[test]
    fn tailscale_parsing() {
        let s = tailscale_status(TAILSCALE_RUNNING).unwrap();
        assert_eq!(s.backend_state, "Running");
        assert_eq!(s.ips.unwrap()[0], "100.72.124.41");
        let me = s.self_node.unwrap();
        assert_eq!(me.host_name, "tumbleweed");
        assert_eq!(me.dns_name, "tumbleweed.tail26e6c8.ts.net.");

        let s =
            tailscale_status(r#"{"BackendState":"NeedsLogin","TailscaleIPs":null,"Self":null}"#)
                .unwrap();
        assert_eq!(s.backend_state, "NeedsLogin");
        assert!(s.ips.is_none() && s.self_node.is_none());
        assert!(tailscale_status("failed to connect to local tailscaled").is_none());
    }

    #[test]
    fn meminfo_parsing() {
        let t =
            "MemTotal:       65572060 kB\nMemFree:         1234 kB\nMemAvailable:   45028548 kB\n";
        assert_eq!(
            meminfo(t),
            Some(MemInfo {
                total_kib: 65_572_060,
                available_kib: 45_028_548
            })
        );
        assert_eq!(meminfo("MemTotal: 1 kB\n"), None);
    }

    const MOUNTS: &str = "proc /proc proc rw,nosuid 0 0\n/dev/nvme0n1p2 / ext4 rw,relatime 0 0\n/dev/nvme2n1p1 /srv/controlup ext4 rw,relatime 0 0\n/dev/sdb1 /srv/controlup/my\\040disk xfs rw 0 0\n/dev/sdc1 /srv/controlupx btrfs rw 0 0\n";

    #[test]
    fn mounts_parsing() {
        let m = mount_for(MOUNTS, Path::new("/srv/controlup/testlab-data")).unwrap();
        assert_eq!(m.mount_point, PathBuf::from("/srv/controlup"));
        assert_eq!(m.fstype, "ext4");
        assert_eq!(m.device, "/dev/nvme2n1p1");
        // Component-wise prefix: /srv/controlupx doesn't contain /srv/controlup/...
        let m = mount_for(MOUNTS, Path::new("/srv/controlupx/a")).unwrap();
        assert_eq!(m.fstype, "btrfs");
        let m = mount_for(MOUNTS, Path::new("/srv/controlup/my disk/vm")).unwrap();
        assert_eq!(m.fstype, "xfs");
        assert_eq!(m.mount_point, PathBuf::from("/srv/controlup/my disk"));
        let m = mount_for(MOUNTS, Path::new("/home/x")).unwrap();
        assert_eq!(m.mount_point, PathBuf::from("/"));
    }

    #[test]
    fn users_and_groups() {
        let status = "Name:\tlabctl\nUid:\t1000\t1000\t1000\t1000\nGid:\t1000\t1000\t1000\t1000\nGroups:\t956 963 998 1000 \n";
        assert_eq!(
            proc_status_ids(status),
            (Some(1000), vec![956, 963, 998, 1000])
        );
        let group = "root:x:0:root\nlibvirt:x:956:isaac,bob\nkvm:x:992:\n";
        assert_eq!(
            group_entry(group, "libvirt"),
            Some(GroupEntry {
                gid: 956,
                members: vec!["isaac".into(), "bob".into()]
            })
        );
        assert_eq!(group_entry(group, "kvm").unwrap().members.len(), 0);
        assert_eq!(group_entry(group, "docker"), None);
        let passwd = "root:x:0:0::/root:/bin/bash\nisaac:x:1000:1000:Isaac:/home/isaac:/bin/zsh\n";
        assert_eq!(passwd_by_uid(passwd, 1000).unwrap().name, "isaac");
        assert_eq!(passwd_by_name(passwd, "root").unwrap().uid, 0);
        assert_eq!(passwd_by_uid(passwd, 5), None);
    }

    #[test]
    fn iptables_parsing() {
        let ok = "-N DOCKER-USER\n-A DOCKER-USER -o virbr0 -j ACCEPT\n-A DOCKER-USER -i virbr0 -j ACCEPT\n-A DOCKER-USER -j RETURN\n";
        assert!(iptables_allows_iface(ok, "virbr0"));
        let wildcard = "-A DOCKER-USER -o virbr+ -j ACCEPT\n-A DOCKER-USER -i virbr+ -j ACCEPT\n";
        assert!(iptables_allows_iface(wildcard, "virbr0"));
        assert!(!iptables_allows_iface(wildcard, "docker0"));
        let other = "-A DOCKER-USER -o virbr1 -j ACCEPT\n-A DOCKER-USER -i virbr1 -j ACCEPT\n";
        assert!(!iptables_allows_iface(other, "virbr0"));
        let half = "-N DOCKER-USER\n-A DOCKER-USER -i virbr0 -j ACCEPT\n";
        assert!(!iptables_allows_iface(half, "virbr0"));
        assert!(!iptables_allows_iface(
            "-N DOCKER-USER\n-A DOCKER-USER -j RETURN\n",
            "virbr0"
        ));
        let fwd = "-P FORWARD DROP\n-A FORWARD -j DOCKER-USER\n";
        assert_eq!(iptables_policy(fwd, "FORWARD").as_deref(), Some("DROP"));
        assert_eq!(iptables_policy("", "FORWARD"), None);
        assert!(needs_root(
            "iptables v1.8.13 (nf_tables): Could not fetch rule set generation id: Permission denied (you must be root)"
        ));
        assert!(!needs_root("iptables: No chain/target/match by that name."));
    }

    #[test]
    fn docker_info_parsing() {
        assert_eq!(
            docker_info("29.10.1|io.containerd.runc.v2,nvidia,runc,\n"),
            Some(DockerInfo {
                server_version: "29.10.1".into(),
                runtimes: vec![
                    "io.containerd.runc.v2".into(),
                    "nvidia".into(),
                    "runc".into()
                ]
            })
        );
        assert_eq!(docker_info("|\n"), None);
        assert_eq!(docker_info(""), None);
    }

    #[test]
    fn distro_detection() {
        assert_eq!(distro("NAME=\"Arch Linux\"\nID=arch\n"), Distro::Arch);
        assert_eq!(distro("ID=endeavouros\nID_LIKE=arch\n"), Distro::Arch);
        assert_eq!(distro("ID=ubuntu\nID_LIKE=debian\n"), Distro::Debian);
        assert_eq!(
            distro("ID=\"rocky\"\nID_LIKE=\"rhel centos fedora\"\n"),
            Distro::Fedora
        );
        assert_eq!(distro("ID=nixos\n"), Distro::Other);
    }

    #[test]
    fn secure_boot_templates() {
        use crate::doctor::SecureBootVars;
        // Arch's edk2-ovmf: a Secure Boot build with an empty template only.
        let arch = r#"{"interface-types": ["uefi"],
            "mapping": {"device": "flash",
                "executable": {"filename": "/usr/share/edk2/x64/OVMF_CODE.secboot.4m.fd"},
                "nvram-template": {"filename": "/usr/share/edk2/x64/OVMF_VARS.4m.fd"}},
            "targets": [{"architecture": "x86_64", "machines": ["pc-q35-*"]}],
            "features": ["requires-smm", "secure-boot"]}"#;
        let plain = r#"{"interface-types": ["uefi"],
            "mapping": {"device": "flash",
                "executable": {"filename": "/fw/OVMF_CODE.4m.fd"},
                "nvram-template": {"filename": "/fw/OVMF_VARS.4m.fd"}},
            "targets": [{"architecture": "x86_64", "machines": ["pc-q35-*"]}],
            "features": []}"#;
        let ms = r#"{"interface-types": ["uefi"],
            "mapping": {"device": "flash",
                "executable": {"filename": "/usr/share/OVMF/OVMF_CODE_4M.ms.fd"},
                "nvram-template": {"filename": "/usr/share/OVMF/OVMF_VARS_4M.ms.fd"}},
            "targets": [{"architecture": "x86_64", "machines": ["pc-q35-*"]}],
            "features": ["enrolled-keys", "requires-smm", "secure-boot"]}"#;
        assert_eq!(
            secure_boot_vars([plain, arch], |_| true, None),
            SecureBootVars::Testlab {
                template: "/usr/share/edk2/x64/OVMF_VARS.4m.fd".into(),
                made: None
            }
        );
        assert_eq!(
            secure_boot_vars([arch, "junk", ms], |_| true, None),
            SecureBootVars::Distro("/usr/share/OVMF/OVMF_VARS_4M.ms.fd".into())
        );
        // Files that don't exist don't count.
        assert_eq!(
            secure_boot_vars([ms, plain], |_| false, None),
            SecureBootVars::Missing
        );
    }

    #[test]
    fn health_parsing() {
        let h = labd_health(r#"{"status":"ok","version":"0.1.0"}"#).unwrap();
        assert_eq!(h.status, "ok");
        assert_eq!(h.version, "0.1.0");
        assert!(labd_health("<html>").is_none());
    }
}
