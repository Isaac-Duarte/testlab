//! Domain XML generation. Plain string templates; every interpolated value goes
//! through [`esc`] so names, paths and descriptions can never break the document.

use std::fmt::Write as _;
use std::path::PathBuf;

use lab_core::OsFamily;

use crate::firmware::Firmware;

/// XML namespace of the `<testlab:machine>` metadata element.
pub const TESTLAB_NS: &str = "https://testlab.local/schema/1";

/// Escape a value for use in XML text *or* a quoted attribute (single or double quotes).
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // XML 1.0 forbids most control characters even when escaped; drop them.
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') => {}
            c => out.push(c),
        }
    }
    out
}

fn p(path: &std::path::Path) -> String {
    esc(&path.to_string_lossy())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskBus {
    Virtio,
    Sata,
}

/// Testlab-owned facts stored in `<metadata>` so a domain can be recognised later.
#[derive(Debug, Clone, PartialEq)]
pub struct TestlabMeta {
    pub os: OsFamily,
    pub variant: String,
    pub base: Option<String>,
    pub created: String,
    /// The `labd` instance that defined the domain; only that instance adopts or acts on it.
    pub instance: String,
}

/// Everything needed to render one domain. Built by [`crate::plan`]; rendering is pure.
#[derive(Debug, Clone)]
pub struct DomainPlan {
    pub name: String,
    pub uuid: uuid::Uuid,
    pub title: String,
    pub description: String,
    pub vcpus: u32,
    pub memory_mib: u64,
    pub disk_path: PathBuf,
    pub disk_bus: DiskBus,
    pub cdroms: Vec<PathBuf>,
    /// Boot the first cdrom before the disk (fresh installs).
    pub boot_from_cdrom: bool,
    pub network: String,
    pub firmware: Firmware,
    pub nvram_path: PathBuf,
    pub tpm: bool,
    pub hyperv: bool,
    pub console_password: String,
    pub meta: TestlabMeta,
}

pub fn os_slug(os: &OsFamily) -> &'static str {
    match os {
        OsFamily::Windows => "windows",
        OsFamily::Linux => "linux",
        OsFamily::MacOs => "mac_os",
    }
}

pub fn os_from_slug(s: &str) -> Option<OsFamily> {
    Some(match s {
        "windows" => OsFamily::Windows,
        "linux" => OsFamily::Linux,
        "mac_os" => OsFamily::MacOs,
        _ => return None,
    })
}

/// Namespace prefix of the Testlab metadata element (`virDomainSetMetadata` key).
pub const TESTLAB_KEY: &str = "testlab";

/// The `<machine .../>` element (no namespace: `virDomainSetMetadata` adds it) that claims a
/// legacy domain for `instance`: its existing Testlab attributes are kept, `instance` is
/// added or replaced, and a domain without Testlab metadata gets `os` from `os_hint`.
pub fn render_claim_element(
    existing: &[(String, String)],
    os_hint: &OsFamily,
    instance: &str,
) -> String {
    let mut attrs: Vec<(String, String)> = existing
        .iter()
        .filter(|(k, _)| k != "instance")
        .cloned()
        .collect();
    if !attrs.iter().any(|(k, _)| k == "os") {
        attrs.insert(0, ("os".into(), os_slug(os_hint).into()));
    }
    attrs.push(("instance".into(), instance.to_owned()));
    let mut out = String::from("<machine");
    for (k, v) in &attrs {
        // Attribute names come from libvirt's own parse of our element; keep only sane ones.
        if !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            let _ = write!(out, " {k}='{}'", esc(v));
        }
    }
    out.push_str("/>");
    out
}

/// Render the full `<domain>` document.
pub fn render_domain(d: &DomainPlan) -> String {
    let win = d.hyperv;
    let mut x = String::with_capacity(8 * 1024);
    let w = &mut x;

    let _ = writeln!(w, "<domain type='kvm'>");
    let _ = writeln!(w, "  <name>{}</name>", esc(&d.name));
    let _ = writeln!(w, "  <uuid>{}</uuid>", d.uuid);
    let _ = writeln!(w, "  <title>{}</title>", esc(&d.title));
    let _ = writeln!(w, "  <description>{}</description>", esc(&d.description));

    // --- metadata ---------------------------------------------------------------
    let m = &d.meta;
    let _ = writeln!(w, "  <metadata>");
    let _ = write!(
        w,
        "    <testlab:machine xmlns:testlab='{}' os='{}' variant='{}' created='{}' instance='{}'",
        TESTLAB_NS,
        os_slug(&m.os),
        esc(&m.variant),
        esc(&m.created),
        esc(&m.instance),
    );
    if let Some(base) = &m.base {
        let _ = write!(w, " base='{}'", esc(base));
    }
    let _ = writeln!(w, "/>");
    if let Some(id) = libosinfo_id(m.os, &m.variant) {
        let _ = writeln!(
            w,
            "    <libosinfo:libosinfo xmlns:libosinfo='http://libosinfo.org/xmlns/libvirt/domain/1.0'>\n      <libosinfo:os id='{}'/>\n    </libosinfo:libosinfo>",
            esc(id)
        );
    }
    let _ = writeln!(w, "  </metadata>");

    let _ = writeln!(w, "  <memory unit='MiB'>{}</memory>", d.memory_mib);
    let _ = writeln!(
        w,
        "  <currentMemory unit='MiB'>{}</currentMemory>",
        d.memory_mib
    );
    let _ = writeln!(w, "  <vcpu placement='static'>{}</vcpu>", d.vcpus);

    // --- firmware: UEFI, NVRAM as qcow2 so internal snapshots work -----------------
    let fw = &d.firmware;
    let _ = writeln!(w, "  <os firmware='efi'>");
    let _ = writeln!(w, "    <type arch='x86_64' machine='q35'>hvm</type>");
    let _ = writeln!(w, "    <firmware>");
    let _ = writeln!(
        w,
        "      <feature enabled='{}' name='enrolled-keys'/>",
        // A template Testlab enrolled itself isn't in any firmware descriptor: libvirt would
        // find no firmware "with enrolled keys" and refuse the domain. The NVRAM is named
        // explicitly anyway, so its keys are what the machine gets.
        yn(fw.secure_boot && fw.enrolled_keys && !fw.generated_keys)
    );
    let _ = writeln!(
        w,
        "      <feature enabled='{}' name='secure-boot'/>",
        yn(fw.secure_boot)
    );
    let _ = writeln!(w, "    </firmware>");
    let _ = writeln!(
        w,
        "    <loader readonly='yes'{} type='pflash' format='{}'>{}</loader>",
        if fw.secure_boot { " secure='yes'" } else { "" },
        esc(&fw.code_format),
        p(&fw.code)
    );
    let _ = writeln!(w, "    <nvram format='qcow2'>{}</nvram>", p(&d.nvram_path));
    let _ = writeln!(w, "  </os>");

    // --- features ---------------------------------------------------------------
    let _ = writeln!(w, "  <features>");
    let _ = writeln!(w, "    <acpi/>");
    let _ = writeln!(w, "    <apic/>");
    if win {
        // Same enlightenment set virt-install picks for --osinfo win11 (see 02-create-vm.sh).
        let _ = writeln!(
            w,
            "    <hyperv mode='custom'>
      <relaxed state='on'/>
      <vapic state='on'/>
      <spinlocks state='on' retries='8191'/>
      <vpindex state='on'/>
      <runtime state='on'/>
      <synic state='on'/>
      <stimer state='on'/>
      <frequencies state='on'/>
      <tlbflush state='on'/>
      <ipi state='on'/>
      <evmcs state='on'/>
      <avic state='on'/>
    </hyperv>"
        );
    }
    let _ = writeln!(w, "    <vmport state='off'/>");
    if fw.secure_boot {
        let _ = writeln!(w, "    <smm state='on'/>");
    }
    let _ = writeln!(w, "  </features>");

    let _ = writeln!(
        w,
        "  <cpu mode='host-passthrough' check='none' migratable='on'>\n    <topology sockets='1' dies='1' clusters='1' cores='{}' threads='1'/>\n  </cpu>",
        d.vcpus
    );
    let _ = writeln!(
        w,
        "  <clock offset='{}'>
    <timer name='rtc' tickpolicy='catchup'/>
    <timer name='pit' tickpolicy='delay'/>
    <timer name='hpet' present='no'/>{}
  </clock>",
        if win { "localtime" } else { "utc" },
        if win {
            "\n    <timer name='hypervclock' present='yes'/>"
        } else {
            ""
        }
    );
    let _ = writeln!(w, "  <on_poweroff>destroy</on_poweroff>");
    let _ = writeln!(w, "  <on_reboot>restart</on_reboot>");
    let _ = writeln!(w, "  <on_crash>destroy</on_crash>");
    let _ = writeln!(
        w,
        "  <pm>\n    <suspend-to-mem enabled='no'/>\n    <suspend-to-disk enabled='no'/>\n  </pm>"
    );

    // --- devices ----------------------------------------------------------------
    let _ = writeln!(w, "  <devices>");
    let (disk_dev, cache) = match d.disk_bus {
        DiskBus::Virtio => ("vda", " cache='none'"),
        DiskBus::Sata => ("sda", ""),
    };
    let disk_boot = if d.boot_from_cdrom && !d.cdroms.is_empty() {
        2
    } else {
        1
    };
    let _ = writeln!(
        w,
        "    <disk type='file' device='disk'>
      <driver name='qemu' type='qcow2'{cache} discard='unmap'/>
      <source file='{}'/>
      <target dev='{disk_dev}' bus='{}'/>
      <boot order='{disk_boot}'/>
    </disk>",
        p(&d.disk_path),
        match d.disk_bus {
            DiskBus::Virtio => "virtio",
            DiskBus::Sata => "sata",
        }
    );
    // SATA cdroms in order. If the system disk is SATA it holds sda, so start after it.
    let first = usize::from(d.disk_bus == DiskBus::Sata);
    for (i, iso) in d.cdroms.iter().enumerate() {
        let boot = if d.boot_from_cdrom && i == 0 {
            "\n      <boot order='1'/>"
        } else {
            ""
        };
        let _ = writeln!(
            w,
            "    <disk type='file' device='cdrom'>
      <driver name='qemu' type='raw'/>
      <source file='{}'/>
      <target dev='{}' bus='sata'/>
      <readonly/>{boot}
    </disk>",
            p(iso),
            sata_dev(first + i)
        );
    }
    let _ = writeln!(
        w,
        "    <controller type='usb' model='qemu-xhci' ports='15'/>"
    );
    let _ = writeln!(w, "    <controller type='virtio-serial'/>");
    let _ = writeln!(
        w,
        "    <interface type='network'>\n      <source network='{}'/>\n      <model type='virtio'/>\n    </interface>",
        esc(&d.network)
    );
    let _ = writeln!(
        w,
        "    <channel type='unix'>\n      <target type='virtio' name='org.qemu.guest_agent.0'/>\n    </channel>"
    );
    let _ = writeln!(w, "    <input type='tablet' bus='usb'/>");
    if d.tpm {
        let _ = writeln!(
            w,
            "    <tpm model='tpm-crb'>\n      <backend type='emulator' version='2.0'/>\n    </tpm>"
        );
    }
    let pw = esc(&d.console_password);
    let _ = writeln!(
        w,
        "    <graphics type='vnc' port='-1' autoport='yes' listen='127.0.0.1' passwd='{pw}'>
      <listen type='address' address='127.0.0.1'/>
    </graphics>
    <audio id='1' type='none'/>
    <video>
      <model type='virtio' heads='1' primary='yes'/>
    </video>"
    );
    let _ = writeln!(
        w,
        "    <memballoon model='virtio'>\n      <stats period='5'/>\n    </memballoon>"
    );
    let _ = writeln!(
        w,
        "    <rng model='virtio'>\n      <backend model='random'>/dev/urandom</backend>\n    </rng>"
    );
    let _ = writeln!(w, "  </devices>");
    let _ = writeln!(w, "</domain>");
    x
}

fn yn(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

/// sda, sdb, ... sdz, sdaa ...
pub fn sata_dev(i: usize) -> String {
    let mut n = i;
    let mut s = Vec::new();
    loop {
        s.push(b'a' + (n % 26) as u8);
        if n < 26 {
            break;
        }
        n = n / 26 - 1;
    }
    s.reverse();
    format!("sd{}", String::from_utf8_lossy(&s))
}

/// Best-effort libosinfo id so virt-manager shows the right icon/defaults.
fn libosinfo_id(os: OsFamily, variant: &str) -> Option<&'static str> {
    let v = variant.to_ascii_lowercase();
    Some(match os {
        OsFamily::Windows if v.contains("10") && !v.contains("11") => "http://microsoft.com/win/10",
        OsFamily::Windows if v.contains("2022") => "http://microsoft.com/win/2k22",
        OsFamily::Windows if v.contains("2025") => "http://microsoft.com/win/2k25",
        OsFamily::Windows => "http://microsoft.com/win/11",
        OsFamily::Linux => "http://libosinfo.org/linux/2022",
        OsFamily::MacOs => return None,
    })
}

/// Snapshot XML for an internal snapshot (disks + NVRAM + memory if running, all in qcow2).
pub fn render_internal_snapshot(name: &str, description: &str) -> String {
    format!(
        "<domainsnapshot>\n  <name>{}</name>\n  <description>{}</description>\n</domainsnapshot>\n",
        esc(name),
        esc(description)
    )
}

/// One disk entry of an external snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalDisk {
    /// Writable disk: new overlay at `file`.
    Overlay { target: String, file: PathBuf },
    /// Read-only media (cdroms) or unsupported disks: excluded.
    Skip { target: String },
}

/// Snapshot XML for an external snapshot. `memory` is set when the domain is running.
pub fn render_external_snapshot(
    name: &str,
    description: &str,
    memory: Option<&std::path::Path>,
    disks: &[ExternalDisk],
) -> String {
    let mut x = String::new();
    let _ = writeln!(x, "<domainsnapshot>");
    let _ = writeln!(x, "  <name>{}</name>", esc(name));
    let _ = writeln!(x, "  <description>{}</description>", esc(description));
    match memory {
        Some(m) => {
            let _ = writeln!(x, "  <memory snapshot='external' file='{}'/>", p(m));
        }
        None => {
            let _ = writeln!(x, "  <memory snapshot='no'/>");
        }
    }
    let _ = writeln!(x, "  <disks>");
    for d in disks {
        match d {
            ExternalDisk::Overlay { target, file } => {
                let _ = writeln!(
                    x,
                    "    <disk name='{}' snapshot='external'>\n      <driver type='qcow2'/>\n      <source file='{}'/>\n    </disk>",
                    esc(target),
                    p(file)
                );
            }
            ExternalDisk::Skip { target } => {
                let _ = writeln!(x, "    <disk name='{}' snapshot='no'/>", esc(target));
            }
        }
    }
    let _ = writeln!(x, "  </disks>");
    let _ = writeln!(x, "</domainsnapshot>");
    x
}

/// Rewrite `<memory>`, `<currentMemory>`, `<vcpu>`, and `<cpu><topology .../></cpu>` in an
/// existing inactive libvirt domain XML document while preserving every other element verbatim.
pub fn rewrite_resources(xml: &str, vcpus: u32, memory_mib: u64) -> lab_core::LabResult<String> {
    if vcpus == 0 || memory_mib < 256 {
        return Err(lab_core::LabError::invalid(
            "a machine needs at least 1 vCPU and 256 MiB of memory",
            Some("Raise the CPU or memory values."),
        ));
    }
    let doc = roxmltree::Document::parse(xml).map_err(|e| {
        lab_core::LabError::backend(format!("could not parse domain XML for resize: {e}"), None)
    })?;
    let root = doc.root_element();
    let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    let mut saw_memory = false;
    let mut saw_vcpu = false;

    for child in root.children().filter(roxmltree::Node::is_element) {
        match child.tag_name().name() {
            "memory" => {
                saw_memory = true;
                edits.push((
                    child.range(),
                    format!("<memory unit='MiB'>{memory_mib}</memory>"),
                ));
            }
            "currentMemory" => {
                edits.push((
                    child.range(),
                    format!("<currentMemory unit='MiB'>{memory_mib}</currentMemory>"),
                ));
            }
            "vcpu" => {
                saw_vcpu = true;
                edits.push((
                    child.range(),
                    format!("<vcpu placement='static'>{vcpus}</vcpu>"),
                ));
            }
            "cpu" => {
                if let Some(topo) = child
                    .children()
                    .find(|n| n.is_element() && n.has_tag_name("topology"))
                {
                    edits.push((
                        topo.range(),
                        format!(
                            "<topology sockets='1' dies='1' clusters='1' cores='{vcpus}' threads='1'/>"
                        ),
                    ));
                }
            }
            _ => {}
        }
    }

    if !saw_memory || !saw_vcpu {
        return Err(lab_core::LabError::backend(
            "domain XML is missing <memory> or <vcpu> elements",
            None,
        ));
    }

    edits.sort_by_key(|a| std::cmp::Reverse(a.0.start));
    let mut out = xml.to_owned();
    for (range, replacement) in edits {
        out.replace_range(range, &replacement);
    }
    Ok(out)
}

/// Inputs for [`rewrite_for_clone`].
pub struct CloneXmlParams<'a> {
    pub target_name: &'a str,
    pub uuid: uuid::Uuid,
    pub created: &'a str,
    pub instance: &'a str,
    pub console_password: &'a str,
    pub os_hint: OsFamily,
    pub variant_hint: &'a str,
    /// Immutable golden base image path if the cloned disk keeps a backing file; `None` if flattened.
    pub base_image: Option<&'a str>,
    pub src_dir: &'a std::path::Path,
    /// `(source_path, target_path)` pairs for every copied writable disk.
    pub disk_renames: &'a [(PathBuf, PathBuf)],
    /// Target path for the copied qcow2 NVRAM file, if the domain uses UEFI NVRAM.
    pub nvram_dest: Option<&'a std::path::Path>,
    /// Optional resource overrides (`vcpus`, `memory_mib`).
    pub resources: Option<&'a lab_core::Resources>,
    /// Optional libvirt network name override.
    pub network: Option<&'a str>,
}

fn render_testlab_machine_element(
    os: OsFamily,
    variant: &str,
    created: &str,
    instance: &str,
    base: Option<&str>,
) -> String {
    let mut out = format!(
        "<testlab:machine xmlns:testlab='{TESTLAB_NS}' os='{}' variant='{}' created='{}' instance='{}'",
        os_slug(&os),
        esc(variant),
        esc(created),
        esc(instance),
    );
    if let Some(b) = base {
        let _ = write!(out, " base='{}'", esc(b));
    }
    out.push_str("/>");
    out
}

/// Rewrite a VNC `<graphics ...>` opening tag in `slice` to set `passwd='<new_pw>'`.
fn rewrite_vnc_password(slice: &str, new_pw: &str) -> String {
    let escaped = esc(new_pw);
    let end_of_open = slice.find('>').unwrap_or(slice.len());
    let open_tag = &slice[..end_of_open];
    let rest = &slice[end_of_open..];
    for quote in ['\'', '"'] {
        let needle = format!("passwd={quote}");
        if let Some(start) = open_tag.find(&needle) {
            let val_start = start + needle.len();
            if let Some(rel_end) = open_tag[val_start..].find(quote) {
                let mut out = String::with_capacity(slice.len() + 16);
                out.push_str(&open_tag[..val_start]);
                out.push_str(&escaped);
                out.push_str(&open_tag[val_start + rel_end..]);
                out.push_str(rest);
                return out;
            }
        }
    }
    // No existing passwd attribute: inject before `/>` or `>`.
    let insert_at = if open_tag.ends_with('/') {
        open_tag.len() - 1
    } else {
        open_tag.len()
    };
    let mut out = String::with_capacity(slice.len() + escaped.len() + 10);
    out.push_str(&open_tag[..insert_at]);
    let _ = write!(out, " passwd='{escaped}'");
    out.push_str(&open_tag[insert_at..]);
    out.push_str(rest);
    out
}

/// Rewrite `<driver ... type='...' .../>` to ensure `type='qcow2'`.
fn rewrite_driver_qcow2(slice: &str) -> Option<String> {
    for quote in ['\'', '"'] {
        let needle = format!("type={quote}");
        if let Some(start) = slice.find(&needle) {
            let val_start = start + needle.len();
            if let Some(rel_end) = slice[val_start..].find(quote) {
                let cur = &slice[val_start..val_start + rel_end];
                if cur == "qcow2" {
                    return None;
                }
                let mut out = String::with_capacity(slice.len() + 8);
                out.push_str(&slice[..val_start]);
                out.push_str("qcow2");
                out.push_str(&slice[val_start + rel_end..]);
                return Some(out);
            }
        }
    }
    None
}

/// Rewrite an inactive source domain XML document into a completely independent forked domain:
/// fresh name, fresh UUID, fresh Testlab metadata stamp, fresh VNC password, stripped MAC
/// addresses (so libvirt generates unique MACs), stripped network filters/link state, stripped
/// parent-directory CD-ROMs and missing ISOs, stripped QGA socket paths, and updated disk/NVRAM
/// paths.
pub fn rewrite_for_clone(
    xml: &str,
    params: &CloneXmlParams<'_>,
    media_exists: impl Fn(&std::path::Path) -> bool,
) -> lab_core::LabResult<String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| {
        lab_core::LabError::backend(format!("could not parse domain XML for clone: {e}"), None)
    })?;
    let root = doc.root_element();
    let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();

    let name_node = root
        .children()
        .find(|n| n.is_element() && n.has_tag_name("name"))
        .ok_or_else(|| lab_core::LabError::backend("domain XML is missing <name>", None))?;
    let uuid_node = root
        .children()
        .find(|n| n.is_element() && n.has_tag_name("uuid"));
    let meta_node = root
        .children()
        .find(|n| n.is_element() && n.has_tag_name("metadata"));

    let testlab_el = render_testlab_machine_element(
        params.os_hint,
        params.variant_hint,
        params.created,
        params.instance,
        params.base_image,
    );

    let mut name_replacement = format!("<name>{}</name>", esc(params.target_name));
    if uuid_node.is_none() {
        let _ = write!(name_replacement, "\n  <uuid>{}</uuid>", params.uuid);
    }
    if meta_node.is_none() {
        let _ = write!(
            name_replacement,
            "\n  <metadata>\n    {testlab_el}\n  </metadata>"
        );
    }
    edits.push((name_node.range(), name_replacement));

    if let Some(u) = uuid_node {
        edits.push((u.range(), format!("<uuid>{}</uuid>", params.uuid)));
    }

    if let Some(title) = root
        .children()
        .find(|n| n.is_element() && n.has_tag_name("title"))
    {
        edits.push((
            title.range(),
            format!("<title>{}</title>", esc(params.target_name)),
        ));
    }

    if let Some(meta) = meta_node {
        if let Some(tl) = meta.descendants().find(|n| {
            n.is_element()
                && n.tag_name().namespace() == Some(TESTLAB_NS)
                && n.tag_name().name() == "machine"
        }) {
            edits.push((tl.range(), testlab_el));
        } else {
            let meta_slice = &xml[meta.range()];
            if let Some(close_rel) = meta_slice.rfind("</metadata>") {
                let pos = meta.range().start + close_rel;
                edits.push((pos..pos, format!("  {testlab_el}\n  ")));
            }
        }
    }

    if let Some(nv_dst) = params.nvram_dest
        && let Some(os_node) = root
            .children()
            .find(|n| n.is_element() && n.has_tag_name("os"))
        && let Some(nv) = os_node
            .children()
            .find(|n| n.is_element() && n.has_tag_name("nvram"))
    {
        edits.push((
            nv.range(),
            format!("<nvram format='qcow2'>{}</nvram>", p(nv_dst)),
        ));
    }

    if let Some(devs) = root
        .children()
        .find(|n| n.is_element() && n.has_tag_name("devices"))
    {
        for child in devs.children().filter(roxmltree::Node::is_element) {
            match child.tag_name().name() {
                "disk" => {
                    let device = child.attribute("device").unwrap_or("disk");
                    if device == "cdrom" {
                        if let Some(src) = child
                            .children()
                            .find(|c| c.is_element() && c.has_tag_name("source"))
                            && let Some(file) = src.attribute("file")
                        {
                            let fp = std::path::Path::new(file);
                            if fp.starts_with(params.src_dir) || !media_exists(fp) {
                                edits.push((src.range(), String::new()));
                            }
                        }
                    } else if device == "disk" {
                        let mut matched = false;
                        if let Some(src) = child
                            .children()
                            .find(|c| c.is_element() && c.has_tag_name("source"))
                            && let Some(file) = src.attribute("file")
                            && let Some((_, dst)) = params
                                .disk_renames
                                .iter()
                                .find(|(s, _)| s == std::path::Path::new(file))
                        {
                            matched = true;
                            edits.push((src.range(), format!("<source file='{}'/>", p(dst))));
                        }
                        if matched {
                            if let Some(drv) = child
                                .children()
                                .find(|c| c.is_element() && c.has_tag_name("driver"))
                                && let Some(updated) = rewrite_driver_qcow2(&xml[drv.range()])
                            {
                                edits.push((drv.range(), updated));
                            }
                            for bs in child
                                .children()
                                .filter(|c| c.is_element() && c.has_tag_name("backingStore"))
                            {
                                edits.push((bs.range(), String::new()));
                            }
                        }
                    }
                }
                "interface" => {
                    let is_net = child.attribute("type") == Some("network");
                    for ic in child.children().filter(roxmltree::Node::is_element) {
                        match ic.tag_name().name() {
                            "mac" | "filterref" | "link" | "target" => {
                                edits.push((ic.range(), String::new()));
                            }
                            "source" if is_net => {
                                if let Some(net) = params.network {
                                    edits.push((
                                        ic.range(),
                                        format!("<source network='{}'/>", esc(net)),
                                    ));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "graphics" if child.attribute("type") == Some("vnc") => {
                    let updated =
                        rewrite_vnc_password(&xml[child.range()], params.console_password);
                    edits.push((child.range(), updated));
                }
                "channel" if child.attribute("type") == Some("unix") => {
                    if let Some(src) = child
                        .children()
                        .find(|c| c.is_element() && c.has_tag_name("source"))
                    {
                        edits.push((src.range(), String::new()));
                    }
                }
                "tpm" => {
                    if let Some(backend) = child
                        .children()
                        .find(|c| c.is_element() && c.has_tag_name("backend"))
                        && let Some(src) = backend
                            .children()
                            .find(|c| c.is_element() && c.has_tag_name("source"))
                    {
                        edits.push((src.range(), String::new()));
                    }
                }
                _ => {}
            }
        }
    }

    edits.sort_by_key(|a| std::cmp::Reverse(a.0.start));
    let mut out = xml.to_owned();
    for (range, replacement) in edits {
        out.replace_range(range, &replacement);
    }

    if let Some(r) = params.resources {
        out = rewrite_resources(&out, r.vcpus, r.memory_mib)?;
    }

    // Sanity check: rewritten document must still be well-formed XML.
    roxmltree::Document::parse(&out).map_err(|e| {
        lab_core::LabError::backend(format!("cloned domain XML failed validation: {e}"), None)
    })?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_all_specials() {
        assert_eq!(esc(r#"a&b<c>d"e'f"#), "a&amp;b&lt;c&gt;d&quot;e&apos;f");
        assert_eq!(esc("tab\tok\u{1}gone"), "tab\tokgone");
        assert_eq!(esc("plain-name_1.2"), "plain-name_1.2");
    }

    #[test]
    fn sata_names() {
        assert_eq!(sata_dev(0), "sda");
        assert_eq!(sata_dev(1), "sdb");
        assert_eq!(sata_dev(25), "sdz");
        assert_eq!(sata_dev(26), "sdaa");
    }

    #[test]
    fn os_slug_roundtrip() {
        for os in [OsFamily::Windows, OsFamily::Linux, OsFamily::MacOs] {
            assert_eq!(os_from_slug(os_slug(&os)), Some(os));
        }
        assert_eq!(os_from_slug("beos"), None);
    }

    #[test]
    fn external_snapshot_xml() {
        let x = render_external_snapshot(
            "clean",
            "a <b>",
            Some(std::path::Path::new("/m/tl-x/snap/clean.mem")),
            &[
                ExternalDisk::Overlay {
                    target: "vda".into(),
                    file: "/m/tl-x/snap/clean-vda.qcow2".into(),
                },
                ExternalDisk::Skip {
                    target: "sda".into(),
                },
            ],
        );
        let doc = roxmltree::Document::parse(&x).unwrap();
        let root = doc.root_element();
        assert_eq!(
            root.descendants()
                .find(|n| n.has_tag_name("description"))
                .unwrap()
                .text(),
            Some("a <b>")
        );
        let mem = root.children().find(|n| n.has_tag_name("memory")).unwrap();
        assert_eq!(mem.attribute("snapshot"), Some("external"));
        let disks: Vec<_> = root
            .descendants()
            .filter(|n| n.has_tag_name("disk"))
            .map(|n| {
                (
                    n.attribute("name").unwrap(),
                    n.attribute("snapshot").unwrap(),
                )
            })
            .collect();
        assert_eq!(disks, vec![("vda", "external"), ("sda", "no")]);

        let x = render_external_snapshot("off", "", None, &[]);
        assert!(x.contains("<memory snapshot='no'/>"));
    }

    #[test]
    fn internal_snapshot_xml_escapes() {
        let x = render_internal_snapshot("clean", "before 'agent' & co");
        let doc = roxmltree::Document::parse(&x).unwrap();
        let d = doc
            .descendants()
            .find(|n| n.has_tag_name("description"))
            .unwrap();
        assert_eq!(d.text(), Some("before 'agent' & co"));
    }

    /// What libvirt shows after `virDomainSetMetadata(ELEMENT, <machine .../>, "testlab", NS)`.
    fn as_libvirt_shows(element: &str) -> String {
        let inner = element.replacen(
            "<machine",
            &format!("<testlab:machine xmlns:testlab=\"{TESTLAB_NS}\""),
            1,
        );
        format!("<domain><name>tl-old</name><metadata>{inner}</metadata></domain>")
    }

    #[test]
    fn claim_element_keeps_attributes_and_sets_instance() {
        use crate::inspect::parse_domain;
        // A legacy Testlab domain: metadata without an instance id.
        let old = format!(
            "<domain><name>tl-old</name><metadata><testlab:machine xmlns:testlab='{TESTLAB_NS}' \
             os='windows' variant='win11-24h2' created='2026-01-01T00:00:00Z' \
             base='/img/a&amp;b.qcow2'/></metadata></domain>"
        );
        let f = parse_domain(&old).unwrap();
        let t = f.testlab.as_ref().unwrap();
        assert_eq!(t.instance, None);
        let el = render_claim_element(&t.attributes, &f.os_hint(), "inst-1");
        assert!(el.starts_with("<machine ") && el.ends_with("/>"), "{el}");
        let after = parse_domain(&as_libvirt_shows(&el)).unwrap();
        let t2 = after.testlab.unwrap();
        assert_eq!(t2.instance.as_deref(), Some("inst-1"));
        assert_eq!(t2.os, Some(OsFamily::Windows));
        assert_eq!(t2.variant.as_deref(), Some("win11-24h2"));
        assert_eq!(t2.base.as_deref(), Some("/img/a&b.qcow2"));

        // Re-claiming replaces the instance instead of adding a second one.
        let again = render_claim_element(&t2.attributes, &OsFamily::Linux, "inst-2");
        assert_eq!(again.matches("instance=").count(), 1, "{again}");
        let t3 = parse_domain(&as_libvirt_shows(&again))
            .unwrap()
            .testlab
            .unwrap();
        assert_eq!(t3.instance.as_deref(), Some("inst-2"));
        assert_eq!(t3.os, Some(OsFamily::Windows));

        // Prefix-only legacy domain (no metadata at all): os comes from the hint.
        let bare = render_claim_element(&[], &OsFamily::Linux, "inst-1");
        let t4 = parse_domain(&as_libvirt_shows(&bare))
            .unwrap()
            .testlab
            .unwrap();
        assert_eq!(t4.os, Some(OsFamily::Linux));
        assert_eq!(t4.instance.as_deref(), Some("inst-1"));
    }

    #[test]
    fn rewrite_resources_updates_memory_vcpu_and_topology() {
        use crate::inspect::parse_domain;
        let sample = "<domain type='kvm'>\n  <name>tl-a</name>\n  <memory unit='KiB'>4194304</memory>\n  <currentMemory unit='KiB'>4194304</currentMemory>\n  <vcpu placement='static'>2</vcpu>\n  <cpu mode='host-passthrough' check='none'>\n    <topology sockets='1' dies='1' clusters='1' cores='2' threads='1'/>\n  </cpu>\n</domain>";
        let updated = rewrite_resources(sample, 6, 12288).unwrap();
        let parsed = parse_domain(&updated).unwrap();
        assert_eq!(parsed.vcpus, 6);
        assert_eq!(parsed.memory_mib, 12288);
        assert!(updated.contains("<currentMemory unit='MiB'>12288</currentMemory>"));
        assert!(
            updated.contains("<topology sockets='1' dies='1' clusters='1' cores='6' threads='1'/>"),
            "{updated}"
        );
        // Preserves unrelated attributes.
        assert!(updated.contains("mode='host-passthrough'"));
    }

    #[test]
    fn rewrite_resources_rejects_invalid_values_and_missing_tags() {
        assert!(rewrite_resources("<domain/>", 2, 1024).is_err());
        assert!(
            rewrite_resources(
                "<domain><memory unit='MiB'>1024</memory><vcpu>1</vcpu></domain>",
                0,
                1024
            )
            .is_err()
        );
        assert!(
            rewrite_resources(
                "<domain><memory unit='MiB'>1024</memory><vcpu>1</vcpu></domain>",
                1,
                128
            )
            .is_err()
        );
    }

    #[test]
    fn rewrite_for_clone_gives_fresh_identity_and_strips_parent_refs() {
        use crate::inspect::parse_domain;
        let sample = format!(
            "<domain type='kvm'>
  <name>tl-alice-parent-1111</name>
  <uuid>11111111-1111-1111-1111-111111111111</uuid>
  <title>tl-alice-parent-1111</title>
  <metadata>
    <testlab:machine xmlns:testlab='{TESTLAB_NS}' os='windows' variant='win11-24h2' created='2026-01-01T00:00:00Z' instance='inst-old' base='/srv/images/golden/win11.qcow2'/>
  </metadata>
  <memory unit='MiB'>4096</memory>
  <currentMemory unit='MiB'>4096</currentMemory>
  <vcpu placement='static'>2</vcpu>
  <os firmware='efi'>
    <type arch='x86_64' machine='q35'>hvm</type>
    <loader readonly='yes' secure='yes' type='pflash' format='raw'>/usr/share/OVMF/CODE.fd</loader>
    <nvram format='qcow2'>/srv/machines/tl-alice-parent-1111/VARS.qcow2</nvram>
  </os>
  <cpu mode='host-passthrough' check='none'>
    <topology sockets='1' dies='1' clusters='1' cores='2' threads='1'/>
  </cpu>
  <devices>
    <disk type='file' device='disk'>
      <driver name='qemu' type='qcow2' cache='none' discard='unmap'/>
      <source file='/srv/machines/tl-alice-parent-1111/disk0.qcow2'/>
      <backingStore type='file'>
        <format type='qcow2'/>
        <source file='/srv/images/golden/win11.qcow2'/>
      </backingStore>
      <target dev='vda' bus='virtio'/>
    </disk>
    <disk type='file' device='cdrom'>
      <driver name='qemu' type='raw'/>
      <source file='/srv/machines/tl-alice-parent-1111/seed.iso'/>
      <target dev='sda' bus='sata'/>
      <readonly/>
    </disk>
    <interface type='network'>
      <mac address='52:54:00:aa:bb:cc'/>
      <source network='default'/>
      <target dev='vnet0'/>
      <model type='virtio'/>
      <link state='down'/>
      <filterref filter='testlab-isolated-v1'/>
    </interface>
    <channel type='unix'>
      <source mode='bind' path='/var/lib/libvirt/qemu/channel/target/domain-1/org.qemu.guest_agent.0'/>
      <target type='virtio' name='org.qemu.guest_agent.0'/>
    </channel>
    <tpm model='tpm-crb'>
      <backend type='emulator' version='2.0'/>
    </tpm>
    <graphics type='vnc' port='-1' autoport='yes' listen='127.0.0.1' passwd='oldpass1'>
      <listen type='address' address='127.0.0.1'/>
    </graphics>
  </devices>
</domain>"
        );
        let new_uuid = uuid::Uuid::new_v4();
        let renames = vec![(
            PathBuf::from("/srv/machines/tl-alice-parent-1111/disk0.qcow2"),
            PathBuf::from("/srv/machines/tl-alice-child-2222/disk0.qcow2"),
        )];
        let nvram_dest = PathBuf::from("/srv/machines/tl-alice-child-2222/VARS.qcow2");
        let out = rewrite_for_clone(
            &sample,
            &CloneXmlParams {
                target_name: "tl-alice-child-2222",
                uuid: new_uuid,
                created: "2026-06-01T12:00:00Z",
                instance: "inst-new",
                console_password: "newpw999",
                os_hint: OsFamily::Windows,
                variant_hint: "win11-24h2",
                base_image: Some("/srv/images/golden/win11.qcow2"),
                src_dir: std::path::Path::new("/srv/machines/tl-alice-parent-1111"),
                disk_renames: &renames,
                nvram_dest: Some(&nvram_dest),
                resources: Some(&lab_core::Resources {
                    vcpus: 4,
                    memory_mib: 8192,
                    disk_gib: 80,
                }),
                network: Some("lab"),
            },
            |_| true,
        )
        .unwrap();

        assert!(!out.contains("tl-alice-parent-1111"), "{out}");
        assert!(
            !out.contains("11111111-1111-1111-1111-111111111111"),
            "{out}"
        );
        assert!(!out.contains("52:54:00:aa:bb:cc"), "{out}");
        assert!(!out.contains("oldpass1"), "{out}");
        assert!(!out.contains("filterref"), "{out}");
        assert!(!out.contains("link state='down'"), "{out}");
        assert!(!out.contains("vnet0"), "{out}");
        assert!(!out.contains("domain-1"), "{out}");
        assert!(!out.contains("backingStore"), "{out}");
        assert!(out.contains(&new_uuid.to_string()), "{out}");
        assert!(out.contains("passwd='newpw999'"), "{out}");
        assert!(out.contains("network='lab'"), "{out}");

        let parsed = parse_domain(&out).unwrap();
        assert_eq!(parsed.name, "tl-alice-child-2222");
        assert_eq!(parsed.vcpus, 4);
        assert_eq!(parsed.memory_mib, 8192);
        assert_eq!(parsed.nvram.as_deref(), Some(nvram_dest.as_path()));
        let tl = parsed.testlab.unwrap();
        assert_eq!(tl.instance.as_deref(), Some("inst-new"));
        assert_eq!(tl.base.as_deref(), Some("/srv/images/golden/win11.qcow2"));
        assert_eq!(parsed.graphics[0].password.as_deref(), Some("newpw999"));
        assert_eq!(
            parsed.disks[0].source.as_deref(),
            Some(std::path::Path::new(
                "/srv/machines/tl-alice-child-2222/disk0.qcow2"
            ))
        );
    }
}
