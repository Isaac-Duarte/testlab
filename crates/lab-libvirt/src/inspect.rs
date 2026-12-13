//! Read-only parsing of libvirt domain / snapshot XML (roxmltree).

use std::path::PathBuf;

use lab_core::{
    CdromSlot, ConsoleEndpoint, ConsoleProtocol, ConsoleScope, LabError, LabResult, OsFamily,
};
use roxmltree::{Document, Node};

use crate::xml::{TESTLAB_NS, os_from_slug};

pub const LIBOSINFO_NS: &str = "http://libosinfo.org/xmlns/libvirt/domain/1.0";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TestlabFacts {
    pub os: Option<OsFamily>,
    pub variant: Option<String>,
    pub base: Option<String>,
    /// The `labd` instance that defined the domain; `None` for legacy domains lacking an
    /// `instance` attribute.
    pub instance: Option<String>,
    /// Every attribute of the element (kept when a legacy domain is claimed).
    pub attributes: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphicsFacts {
    pub kind: String,
    pub port: Option<u16>,
    pub listen: Option<String>,
    pub password: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskFacts {
    /// "disk", "cdrom", "floppy", "lun"
    pub device: String,
    pub target: String,
    pub source: Option<PathBuf>,
    pub format: Option<String>,
    pub readonly: bool,
    /// Firmware boot order (`<boot order='...'/>`) if configured on this disk.
    pub boot_order: Option<u32>,
    /// Backing chain below `source` (only present in live XML), nearest first.
    pub backing: Vec<PathBuf>,
}

/// One virtual optical drive (`<disk device='cdrom'>`) parsed from domain XML, including its
/// verbatim `<disk>` XML snippet for `virDomainUpdateDeviceFlags`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdromFacts {
    pub target_dev: String,
    pub source: Option<PathBuf>,
    pub boot_order: Option<u32>,
    pub xml: String,
}

impl CdromFacts {
    /// Convert into the public [`CdromSlot`] transfer record.
    pub fn into_slot(self) -> CdromSlot {
        CdromSlot {
            target_dev: self.target_dev,
            source_path: self.source.map(|p| p.to_string_lossy().into_owned()),
            boot_order: self.boot_order,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DomainFacts {
    pub name: String,
    pub vcpus: u32,
    pub memory_mib: u64,
    pub libosinfo_id: Option<String>,
    pub testlab: Option<TestlabFacts>,
    pub hyperv: bool,
    pub uefi: bool,
    pub nvram: Option<PathBuf>,
    pub nvram_format: Option<String>,
    pub graphics: Vec<GraphicsFacts>,
    pub disks: Vec<DiskFacts>,
}

impl DomainFacts {
    pub fn os_hint(&self) -> OsFamily {
        infer_os(
            &self.name,
            self.libosinfo_id.as_deref(),
            self.testlab.as_ref().and_then(|t| t.os),
            self.hyperv,
        )
    }

    /// Internal snapshots need every writable disk in qcow2 and, for UEFI guests,
    /// the NVRAM in qcow2 too (libvirt 12: "internal snapshots of a VM with pflash
    /// based firmware require QCOW2 nvram format").
    pub fn supports_internal_snapshots(&self) -> bool {
        let disks_ok = self
            .disks
            .iter()
            .filter(|d| d.device == "disk" && !d.readonly)
            .all(|d| d.format.as_deref() == Some("qcow2"));
        let nvram_ok = !self.uefi || self.nvram_format.as_deref() == Some("qcow2");
        disks_ok && nvram_ok
    }

    /// Return all virtual optical drive (`device="cdrom"`) slots parsed from this domain.
    pub fn cdrom_slots(&self) -> Vec<CdromSlot> {
        self.disks
            .iter()
            .filter(|d| d.device == "cdrom")
            .map(|d| CdromSlot {
                target_dev: d.target.clone(),
                source_path: d.source.as_ref().map(|p| p.to_string_lossy().into_owned()),
                boot_order: d.boot_order,
            })
            .collect()
    }
}

fn xml_err(e: &roxmltree::Error) -> LabError {
    LabError::backend(
        format!("could not parse libvirt XML: {e}"),
        Some("This is a bug in Testlab or an unusual domain definition; check `virsh dumpxml`."),
    )
}

fn child<'a, 'i>(n: Node<'a, 'i>, tag: &str) -> Option<Node<'a, 'i>> {
    n.children()
        .find(|c| c.is_element() && c.tag_name().name() == tag)
}

fn unit_to_mib(value: u64, unit: &str) -> u64 {
    let bytes: u128 = match unit {
        "b" | "bytes" => u128::from(value),
        "KB" => u128::from(value) * 1000,
        "MB" => u128::from(value) * 1_000_000,
        "M" | "MiB" => u128::from(value) * 1024 * 1024,
        "GB" => u128::from(value) * 1_000_000_000,
        "G" | "GiB" => u128::from(value) * 1024 * 1024 * 1024,
        "TB" => u128::from(value) * 1_000_000_000_000,
        "T" | "TiB" => u128::from(value) * 1024 * 1024 * 1024 * 1024,
        // "k", "KiB", and libvirt's default unit are all KiB.
        _ => u128::from(value) * 1024,
    };
    u64::try_from(bytes / (1024 * 1024)).unwrap_or(u64::MAX)
}

pub fn parse_domain(xml: &str) -> LabResult<DomainFacts> {
    let doc = Document::parse(xml).map_err(|e| xml_err(&e))?;
    let root = doc.root_element();
    let mut f = DomainFacts {
        name: child(root, "name")
            .and_then(|n| n.text())
            .unwrap_or_default()
            .to_owned(),
        ..Default::default()
    };

    if let Some(v) = child(root, "vcpu") {
        let total = v.text().and_then(|t| t.trim().parse().ok()).unwrap_or(0);
        f.vcpus = v
            .attribute("current")
            .and_then(|c| c.parse().ok())
            .unwrap_or(total);
    }
    let mem = child(root, "currentMemory").or_else(|| child(root, "memory"));
    if let Some(m) = mem {
        let v = m.text().and_then(|t| t.trim().parse().ok()).unwrap_or(0);
        f.memory_mib = unit_to_mib(v, m.attribute("unit").unwrap_or("KiB"));
    }

    if let Some(meta) = child(root, "metadata") {
        for n in meta.descendants().filter(roxmltree::Node::is_element) {
            let tag = n.tag_name();
            if tag.namespace() == Some(LIBOSINFO_NS) && tag.name() == "os" {
                f.libosinfo_id = n.attribute("id").map(str::to_owned);
            }
            if tag.namespace() == Some(TESTLAB_NS) && tag.name() == "machine" {
                f.testlab = Some(TestlabFacts {
                    os: n.attribute("os").and_then(os_from_slug),
                    variant: n.attribute("variant").map(str::to_owned),
                    base: n.attribute("base").map(str::to_owned),
                    instance: n
                        .attribute("instance")
                        .map(str::trim)
                        .filter(|i| !i.is_empty())
                        .map(str::to_owned),
                    attributes: n
                        .attributes()
                        .filter(|a| a.namespace().is_none())
                        .map(|a| (a.name().to_owned(), a.value().to_owned()))
                        .collect(),
                });
            }
        }
    }

    if let Some(feat) = child(root, "features") {
        f.hyperv = child(feat, "hyperv").is_some();
    }
    if let Some(os) = child(root, "os") {
        let loader_pflash =
            child(os, "loader").is_some_and(|l| l.attribute("type") == Some("pflash"));
        f.uefi = os.attribute("firmware") == Some("efi") || loader_pflash;
        if let Some(nv) = child(os, "nvram") {
            f.nvram = nv
                .text()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(PathBuf::from);
            f.nvram_format = Some(nv.attribute("format").unwrap_or("raw").to_owned());
        }
    }

    if let Some(devs) = child(root, "devices") {
        for g in devs.children().filter(|n| n.has_tag_name("graphics")) {
            let listen_child = g
                .children()
                .find(|c| c.has_tag_name("listen"))
                .filter(|l| l.attribute("type").unwrap_or("address") == "address")
                .and_then(|l| l.attribute("address"));
            let is_socket = g
                .children()
                .any(|c| c.has_tag_name("listen") && c.attribute("type") == Some("socket"));
            if is_socket {
                continue;
            }
            f.graphics.push(GraphicsFacts {
                kind: g.attribute("type").unwrap_or_default().to_owned(),
                port: g
                    .attribute("port")
                    .and_then(|p| p.parse::<i32>().ok())
                    .filter(|p| *p > 0 && *p <= i32::from(u16::MAX))
                    .map(|p| p as u16),
                listen: g.attribute("listen").or(listen_child).map(str::to_owned),
                password: g.attribute("passwd").map(str::to_owned),
            });
        }
        for d in devs.children().filter(|n| n.has_tag_name("disk")) {
            let src = child(d, "source").and_then(|s| {
                s.attribute("file")
                    .or_else(|| s.attribute("dev"))
                    .map(PathBuf::from)
            });
            let mut backing = Vec::new();
            let mut cur = child(d, "backingStore");
            while let Some(b) = cur {
                if let Some(file) = child(b, "source").and_then(|s| s.attribute("file")) {
                    backing.push(PathBuf::from(file));
                }
                cur = child(b, "backingStore");
            }
            f.disks.push(DiskFacts {
                device: d.attribute("device").unwrap_or("disk").to_owned(),
                target: child(d, "target")
                    .and_then(|t| t.attribute("dev"))
                    .unwrap_or_default()
                    .to_owned(),
                source: src,
                format: child(d, "driver")
                    .and_then(|t| t.attribute("type"))
                    .map(str::to_owned),
                readonly: child(d, "readonly").is_some() || d.attribute("device") == Some("cdrom"),
                boot_order: child(d, "boot")
                    .and_then(|b| b.attribute("order"))
                    .and_then(|o| o.parse().ok()),
                backing,
            });
        }
    }
    Ok(f)
}

/// Extract all `<disk device='cdrom'>` elements from `domain_xml`, preserving each element's
/// verbatim XML slice for `virDomainUpdateDeviceFlags`.
pub fn parse_cdroms(domain_xml: &str) -> LabResult<Vec<CdromFacts>> {
    let doc = Document::parse(domain_xml).map_err(|e| xml_err(&e))?;
    let Some(devs) = child(doc.root_element(), "devices") else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for d in devs.children().filter(|n| {
        n.is_element() && n.has_tag_name("disk") && n.attribute("device") == Some("cdrom")
    }) {
        let target_dev = child(d, "target")
            .and_then(|t| t.attribute("dev"))
            .unwrap_or_default()
            .to_owned();
        let source = child(d, "source").and_then(|s| {
            s.attribute("file")
                .or_else(|| s.attribute("dev"))
                .map(PathBuf::from)
        });
        let boot_order = child(d, "boot")
            .and_then(|b| b.attribute("order"))
            .and_then(|o| o.parse().ok());
        out.push(CdromFacts {
            target_dev,
            source,
            boot_order,
            xml: domain_xml[d.range()].to_owned(),
        });
    }
    Ok(out)
}

/// Infer the OS family of a domain. Order: Testlab metadata, libosinfo id, then name/feature
/// heuristics for hand-made domains.
pub fn infer_os(
    name: &str,
    libosinfo_id: Option<&str>,
    testlab: Option<OsFamily>,
    hyperv: bool,
) -> OsFamily {
    if let Some(os) = testlab {
        return os;
    }
    let id = libosinfo_id.unwrap_or("").to_ascii_lowercase();
    let lname = name.to_ascii_lowercase();
    if id.contains("microsoft.com/win") {
        return OsFamily::Windows;
    }
    if id.contains("apple.com") {
        return OsFamily::MacOs;
    }
    if id.is_empty() && (hyperv || lname.contains("win")) {
        return OsFamily::Windows;
    }
    OsFamily::Linux
}

/// Graphics consoles of a running domain. Wildcard listens are reported as loopback
/// because guacd connects from the host.
pub fn graphics_endpoints(f: &DomainFacts) -> Vec<ConsoleEndpoint> {
    f.graphics
        .iter()
        .filter_map(|g| {
            let protocol = match g.kind.as_str() {
                "vnc" => ConsoleProtocol::Vnc,
                "spice" => ConsoleProtocol::Spice,
                _ => return None,
            };
            let port = g.port?;
            let host = match g.listen.as_deref() {
                None | Some("" | "0.0.0.0" | "::") => "127.0.0.1".to_owned(),
                Some(h) => h.to_owned(),
            };
            Some(ConsoleEndpoint {
                protocol,
                scope: ConsoleScope::HostLoopback,
                host,
                port,
                password: g.password.clone().filter(|p| !p.is_empty()),
                username: None,
            })
        })
        .collect()
}

/// Remote-protocol consoles that need a guest IP.
pub fn network_endpoints(os: &OsFamily, ip: Option<&str>) -> Vec<ConsoleEndpoint> {
    let Some(ip) = ip else { return vec![] };
    let (protocol, port) = match os {
        OsFamily::Windows => (ConsoleProtocol::Rdp, 3389),
        OsFamily::Linux => (ConsoleProtocol::Ssh, 22),
        OsFamily::MacOs => return vec![],
    };
    vec![ConsoleEndpoint {
        protocol,
        scope: ConsoleScope::GuestNetwork,
        host: ip.to_owned(),
        port,
        password: None,
        username: None,
    }]
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotFacts {
    pub name: String,
    pub description: String,
    pub creation_time: i64,
    pub state: String,
    /// Files created for an external snapshot (overlays + memory image).
    pub files: Vec<PathBuf>,
}

pub fn parse_snapshot(xml: &str) -> LabResult<SnapshotFacts> {
    let doc = Document::parse(xml).map_err(|e| xml_err(&e))?;
    let root = doc.root_element();
    let text = |tag: &str| {
        child(root, tag)
            .and_then(|n| n.text())
            .unwrap_or_default()
            .to_owned()
    };
    let mut files = Vec::new();
    if let Some(m) = child(root, "memory")
        && m.attribute("snapshot") == Some("external")
        && let Some(file) = m.attribute("file")
    {
        files.push(PathBuf::from(file));
    }
    if let Some(disks) = child(root, "disks") {
        for d in disks.children().filter(|n| n.has_tag_name("disk")) {
            if d.attribute("snapshot") == Some("external")
                && let Some(file) = child(d, "source").and_then(|s| s.attribute("file"))
            {
                files.push(PathBuf::from(file));
            }
        }
    }
    Ok(SnapshotFacts {
        name: text("name"),
        description: text("description"),
        creation_time: text("creationTime").trim().parse().unwrap_or(0),
        state: text("state"),
        files,
    })
}

/// Pick the best guest address: IPv4 before IPv6, skipping disallowed addresses
/// (loopback, link-local, metadata, unspecified, multicast, and IPv4-mapped IPv6 equivalents).
pub fn pick_ip<'a>(addrs: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut v6 = None;
    for a in addrs {
        let a = a.split('/').next().unwrap_or(a);
        let Ok(ip) = a.parse::<std::net::IpAddr>() else {
            continue;
        };
        if lab_node_proto::is_disallowed_guest_ip(ip) {
            continue;
        }
        match ip {
            std::net::IpAddr::V4(v4) => return Some(v4.to_string()),
            std::net::IpAddr::V6(v6_addr) => {
                if v6.is_none() {
                    v6 = Some(v6_addr.to_string());
                }
            }
        }
    }
    v6
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIN11: &str = r#"<domain type='kvm' id='2'>
  <name>win11-legacy</name>
  <metadata>
    <libosinfo:libosinfo xmlns:libosinfo="http://libosinfo.org/xmlns/libvirt/domain/1.0">
      <libosinfo:os id="http://microsoft.com/win/11"/>
    </libosinfo:libosinfo>
  </metadata>
  <memory unit='KiB'>8388608</memory>
  <currentMemory unit='KiB'>8388608</currentMemory>
  <vcpu placement='static'>4</vcpu>
  <os firmware='efi'>
    <type arch='x86_64' machine='pc-q35-11.1'>hvm</type>
    <loader readonly='yes' secure='yes' type='pflash' format='raw'>/usr/share/edk2/x64/OVMF_CODE.secboot.4m.fd</loader>
    <nvram template='/usr/share/edk2/x64/OVMF_VARS.4m.fd' templateFormat='raw' format='raw'>/var/lib/libvirt/qemu/nvram/win11-legacy_VARS.fd</nvram>
  </os>
  <features><acpi/><hyperv mode='custom'><relaxed state='on'/></hyperv></features>
  <devices>
    <disk type='file' device='disk'>
      <driver name='qemu' type='qcow2' cache='none' discard='unmap'/>
      <source file='/srv/testlab/images/win11-legacy.qcow2' index='3'/>
      <backingStore/>
      <target dev='vda' bus='virtio'/>
    </disk>
    <disk type='file' device='cdrom'>
      <driver name='qemu' type='raw'/>
      <source file='/srv/testlab/iso/virtio-win.iso' index='1'/>
      <target dev='sdb' bus='sata'/>
      <readonly/>
    </disk>
    <graphics type='vnc' port='5900' autoport='no' listen='127.0.0.1' passwd='s3cret'>
      <listen type='address' address='127.0.0.1'/>
    </graphics>
  </devices>
</domain>"#;

    const LINUX_LINKED: &str = r#"<domain type='kvm' id='6'>
  <name>linux-box</name>
  <metadata xmlns:ns0="http://libosinfo.org/xmlns/libvirt/domain/1.0">
    <ns0:libosinfo><ns0:os id="http://libosinfo.org/linux/2022"/></ns0:libosinfo>
  </metadata>
  <memory unit='KiB'>8388608</memory>
  <vcpu placement='static'>8</vcpu>
  <devices>
    <disk type='file' device='disk'>
      <driver name='qemu' type='qcow2'/>
      <source file='/m/tl-x/disk0.qcow2' index='2'/>
      <backingStore type='file' index='1'>
        <format type='qcow2'/>
        <source file='/golden/base.qcow2'/>
        <backingStore/>
      </backingStore>
      <target dev='sda' bus='sata'/>
    </disk>
    <graphics type='spice' port='5901' autoport='yes' listen='127.0.0.1'>
      <listen type='address' address='127.0.0.1'/>
    </graphics>
  </devices>
</domain>"#;

    #[test]
    fn parses_existing_windows_domain() {
        let f = parse_domain(WIN11).unwrap();
        assert_eq!(f.name, "win11-legacy");
        assert_eq!(f.vcpus, 4);
        assert_eq!(f.memory_mib, 8192);
        assert_eq!(f.os_hint(), OsFamily::Windows);
        assert!(f.uefi);
        assert_eq!(f.nvram_format.as_deref(), Some("raw"));
        assert!(!f.supports_internal_snapshots());
        assert_eq!(f.disks.len(), 2);
        assert!(f.disks[1].readonly);
        let c = graphics_endpoints(&f);
        assert_eq!(
            c,
            vec![ConsoleEndpoint {
                protocol: ConsoleProtocol::Vnc,
                scope: ConsoleScope::HostLoopback,
                host: "127.0.0.1".into(),
                port: 5900,
                password: Some("s3cret".into()),
                username: None
            }]
        );
    }

    #[test]
    fn parses_linux_and_backing_chain() {
        let f = parse_domain(LINUX_LINKED).unwrap();
        assert_eq!(f.os_hint(), OsFamily::Linux);
        assert_eq!(f.memory_mib, 8192);
        assert_eq!(
            f.disks[0].backing,
            vec![PathBuf::from("/golden/base.qcow2")]
        );
        let c = graphics_endpoints(&f);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].protocol, ConsoleProtocol::Spice);
        assert_eq!(c[0].port, 5901);
        assert_eq!(c[0].password, None);
        // BIOS guest with qcow2 disks supports internal snapshots
        assert!(f.supports_internal_snapshots());
    }

    #[test]
    fn os_inference_rules() {
        use OsFamily::*;
        let w = Some("http://microsoft.com/win/11");
        assert_eq!(infer_os("anything", w, None, false), Windows);
        assert_eq!(
            infer_os("x", Some("http://libosinfo.org/unknown"), None, false),
            Linux
        );
        assert_eq!(
            infer_os("x", Some("http://ubuntu.com/ubuntu/24.04"), None, false),
            Linux
        );
        assert_eq!(
            infer_os("x", Some("http://apple.com/macos/14"), None, false),
            MacOs
        );
        assert_eq!(infer_os("ubuntu", None, None, false), Linux);
        assert_eq!(infer_os("legacy", None, None, true), Windows);
        assert_eq!(infer_os("win10-old", None, None, false), Windows);
        // Testlab's own metadata always wins
        assert_eq!(infer_os("win11", w, Some(Linux), false), Linux);
    }

    #[test]
    fn wildcard_listen_is_loopback_and_unassigned_port_skipped() {
        let xml = "<domain><name>a</name><devices>
            <graphics type='vnc' port='-1' autoport='yes' listen='0.0.0.0'/>
            <graphics type='spice' port='5930' listen='0.0.0.0' passwd=''/>
            <graphics type='vnc' port='5999'><listen type='socket' socket='/x'/></graphics>
        </devices></domain>";
        let f = parse_domain(xml).unwrap();
        let c = graphics_endpoints(&f);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].host, "127.0.0.1");
        assert_eq!(c[0].password, None);
    }

    #[test]
    fn network_consoles() {
        let rdp = network_endpoints(&OsFamily::Windows, Some("192.168.122.5"));
        assert_eq!(rdp[0].protocol, ConsoleProtocol::Rdp);
        assert_eq!(rdp[0].port, 3389);
        let ssh = network_endpoints(&OsFamily::Linux, Some("192.168.122.6"));
        assert_eq!(ssh[0].protocol, ConsoleProtocol::Ssh);
        assert_eq!(ssh[0].port, 22);
        assert!(network_endpoints(&OsFamily::MacOs, Some("1.2.3.4")).is_empty());
        assert!(network_endpoints(&OsFamily::Windows, None).is_empty());
    }

    #[test]
    fn ip_selection() {
        assert_eq!(
            pick_ip(["127.0.0.1", "fe80::1", "169.254.3.3", "192.168.122.10"]),
            Some("192.168.122.10".into())
        );
        assert_eq!(
            pick_ip(["::1", "fe80::5054:ff:fe00:1", "2001:db8::5"]),
            Some("2001:db8::5".into())
        );
        assert_eq!(
            pick_ip(["2001:db8::5", "10.0.0.2"]),
            Some("10.0.0.2".into())
        );
        assert_eq!(pick_ip(["127.0.0.1", "garbage"]), None);
        assert_eq!(
            pick_ip([
                "::ffff:127.0.0.1",
                "::ffff:169.254.169.254",
                "::ffff:0.0.0.0",
                "fe80::1",
                "192.168.122.44",
            ]),
            Some("192.168.122.44".into())
        );
        assert_eq!(
            pick_ip([
                "::ffff:127.0.0.1",
                "::ffff:169.254.169.254",
                "::ffff:0.0.0.0",
                "fe80::1",
            ]),
            None
        );
    }

    #[test]
    fn snapshot_parsing() {
        let xml = "<domainsnapshot><name>clean</name><description>fresh</description>
            <state>running</state><creationTime>1796753876</creationTime>
            <memory snapshot='external' file='/m/tl-a/snapshots/clean.mem'/>
            <disks><disk name='vda' snapshot='external'><source file='/m/tl-a/snapshots/clean-vda.qcow2'/></disk>
            <disk name='sda' snapshot='no'/></disks></domainsnapshot>";
        let s = parse_snapshot(xml).unwrap();
        assert_eq!(s.name, "clean");
        assert_eq!(s.creation_time, 1_796_753_876);
        assert_eq!(s.files.len(), 2);
    }

    #[test]
    fn memory_units() {
        assert_eq!(unit_to_mib(8_388_608, "KiB"), 8192);
        assert_eq!(unit_to_mib(4, "GiB"), 4096);
        assert_eq!(unit_to_mib(512, "MiB"), 512);
    }

    #[test]
    fn testlab_instance_is_parsed() {
        let with = format!(
            "<domain><name>tl-a</name><metadata><testlab:machine xmlns:testlab='{TESTLAB_NS}' \
             os='linux' variant='ubuntu' instance=' 3f2a-inst '/></metadata></domain>"
        );
        let t = parse_domain(&with).unwrap().testlab.unwrap();
        assert_eq!(t.instance.as_deref(), Some("3f2a-inst"));
        assert!(t.attributes.contains(&("variant".into(), "ubuntu".into())));
        // No attribute, or an empty one: no instance (a legacy domain).
        for attr in ["", " instance=''"] {
            let xml = format!(
                "<domain><name>tl-a</name><metadata><testlab:machine \
                 xmlns:testlab='{TESTLAB_NS}' os='linux'{attr}/></metadata></domain>"
            );
            let t = parse_domain(&xml).unwrap().testlab.unwrap();
            assert_eq!(t.instance, None, "{xml}");
        }
        // Another namespace's `machine` element is not Testlab's.
        let other = "<domain><name>x</name><metadata><o:machine xmlns:o='urn:other' \
                     instance='zzz'/></metadata></domain>";
        assert!(parse_domain(other).unwrap().testlab.is_none());
    }

    #[test]
    fn parses_cdrom_slots_mounted_and_empty_with_boot_order() {
        let xml = "<domain type='kvm'><name>tl-iso</name><devices>
    <disk type='file' device='disk'>
      <driver name='qemu' type='qcow2'/>
      <source file='/m/tl-iso/disk0.qcow2'/>
      <target dev='vda' bus='virtio'/>
      <boot order='2'/>
    </disk>
    <disk type='file' device='cdrom'>
      <driver name='qemu' type='raw'/>
      <source file='/srv/cache/sha256/debian.iso'/>
      <target dev='sda' bus='sata'/>
      <readonly/>
      <boot order='1'/>
      <address type='drive' controller='0' bus='0' target='0' unit='0'/>
    </disk>
    <disk type='file' device='cdrom'>
      <driver name='qemu' type='raw'/>
      <target dev='sdb' bus='sata'/>
      <readonly/>
    </disk>
  </devices></domain>";

        let facts = parse_domain(xml).unwrap();
        assert_eq!(facts.disks[0].boot_order, Some(2));
        let slots = facts.cdrom_slots();
        assert_eq!(
            slots,
            vec![
                CdromSlot {
                    target_dev: "sda".into(),
                    source_path: Some("/srv/cache/sha256/debian.iso".into()),
                    boot_order: Some(1),
                },
                CdromSlot {
                    target_dev: "sdb".into(),
                    source_path: None,
                    boot_order: None,
                },
            ]
        );

        let cdroms = parse_cdroms(xml).unwrap();
        assert_eq!(cdroms.len(), 2);
        assert!(cdroms[0].xml.contains("<address type='drive'"));
        assert_eq!(cdroms[0].clone().into_slot(), slots[0]);
        assert_eq!(cdroms[1].clone().into_slot(), slots[1]);
    }
}
