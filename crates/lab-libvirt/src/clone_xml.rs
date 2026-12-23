//! Domain XML rewriting for cloned/forked libvirt machines.
//!
//! Takes an inactive source domain XML document and produces an independent target domain XML
//! with fresh identity (name, UUID, Testlab metadata stamp, VNC password), fresh QEMU/KVM unicast
//! MAC addresses (avoiding DHCP/ARP collisions per ADR-0005), stripped network filters/link states,
//! stripped CD-ROM media sources (so forked machines start with empty trays), stripped QGA socket
//! paths, and updated disk/NVRAM paths.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use lab_core::{LabError, LabResult, OsFamily, Resources};

use crate::xml::{TESTLAB_NS, esc, os_slug, rewrite_resources};

fn p(path: &Path) -> String {
    esc(&path.to_string_lossy())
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
    pub src_dir: &'a Path,
    /// `(source_path, target_path)` pairs for every copied writable disk.
    pub disk_renames: &'a [(PathBuf, PathBuf)],
    /// Target path for the copied qcow2 NVRAM file, if the domain uses UEFI NVRAM.
    pub nvram_dest: Option<&'a Path>,
    /// Optional resource overrides (`vcpus`, `memory_mib`).
    pub resources: Option<&'a Resources>,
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

/// Generate a fresh QEMU/KVM locally-administered unicast MAC address (`52:54:00:xx:yy:zz`)
/// guaranteed not to collide with any address in `avoid` (source MACs and already-assigned MACs).
pub fn fresh_kvm_mac(avoid: &[String]) -> String {
    loop {
        let bytes = *uuid::Uuid::new_v4().as_bytes();
        let (b3, b4, b5) = (bytes[0], bytes[1], bytes[2]);
        if (b3 == 0x00 && b4 == 0x00 && b5 == 0x00) || (b3 == 0xff && b4 == 0xff && b5 == 0xff) {
            continue;
        }
        let mac = format!("52:54:00:{b3:02x}:{b4:02x}:{b5:02x}");
        if !avoid
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&mac))
        {
            return mac;
        }
    }
}

/// Rewrite an inactive source domain XML document into a completely independent forked domain:
/// fresh name, fresh UUID, fresh Testlab metadata stamp, fresh VNC password, fresh QEMU/KVM
/// unicast MAC addresses (avoiding DHCP/ARP collisions per ADR-0005), stripped network
/// filters/link state, stripped CD-ROM `<source>` elements (empty trays), stripped QGA socket
/// paths, and updated disk/NVRAM paths.
pub fn rewrite_for_clone(
    xml: &str,
    params: &CloneXmlParams<'_>,
    _media_exists: impl Fn(&Path) -> bool,
) -> LabResult<String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| {
        LabError::backend(format!("could not parse domain XML for clone: {e}"), None)
    })?;
    let root = doc.root_element();
    let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();

    let name_node = root
        .children()
        .find(|n| n.is_element() && n.has_tag_name("name"))
        .ok_or_else(|| LabError::backend("domain XML is missing <name>", None))?;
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
            if meta_slice.trim_end().ends_with("/>") {
                edits.push((
                    meta.range(),
                    format!("<metadata>\n    {testlab_el}\n  </metadata>"),
                ));
            } else if let Some(close_rel) = meta_slice.rfind("</metadata>") {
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
        let mut used_macs: Vec<String> = devs
            .children()
            .filter(|n| n.is_element() && n.has_tag_name("interface"))
            .flat_map(|iface| iface.children())
            .filter(|c| c.is_element() && c.has_tag_name("mac"))
            .filter_map(|m| m.attribute("address").map(str::to_ascii_lowercase))
            .collect();

        for child in devs.children().filter(roxmltree::Node::is_element) {
            match child.tag_name().name() {
                "disk" => {
                    let device = child.attribute("device").unwrap_or("disk");
                    if device == "cdrom" {
                        for src in child
                            .children()
                            .filter(|c| c.is_element() && c.has_tag_name("source"))
                        {
                            edits.push((src.range(), String::new()));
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
                                .find(|(s, _)| s == Path::new(file))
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
                    let fresh_mac = fresh_kvm_mac(&used_macs);
                    used_macs.push(fresh_mac.clone());
                    let mut replaced_mac = false;
                    for ic in child.children().filter(roxmltree::Node::is_element) {
                        match ic.tag_name().name() {
                            "mac" => {
                                replaced_mac = true;
                                edits.push((ic.range(), format!("<mac address='{fresh_mac}'/>")));
                            }
                            "filterref" | "link" | "target" => {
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
                    if !replaced_mac {
                        let iface_slice = &xml[child.range()];
                        if let Some(prefix) = iface_slice.trim_end().strip_suffix("/>") {
                            edits.push((
                                child.range(),
                                format!("{prefix}>\n      <mac address='{fresh_mac}'/>\n    </interface>"),
                            ));
                        } else if let Some(close_rel) = iface_slice.rfind("</interface>") {
                            let pos = child.range().start + close_rel;
                            edits.push((pos..pos, format!("  <mac address='{fresh_mac}'/>\n    ")));
                        }
                    }
                }
                "graphics" if matches!(child.attribute("type"), Some("vnc" | "spice")) => {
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

    // Never inherit the source VM's thermal BMC, battery UART loopback ports, or physical USB
    // hostdev passthrough devices; the controller re-attaches virtual hardware if enabled.
    out = crate::thermal::detach_bmc_xml(&out)?;
    out = crate::battery::detach_battery_xml(&out)?;
    out = crate::wifi::detach_usb_hostdevs_xml(&out)?;

    // Sanity check: rewritten document must still be well-formed XML.
    roxmltree::Document::parse(&out).map_err(|e| {
        LabError::backend(format!("cloned domain XML failed validation: {e}"), None)
    })?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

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
                src_dir: Path::new("/srv/machines/tl-alice-parent-1111"),
                disk_renames: &renames,
                nvram_dest: Some(&nvram_dest),
                resources: Some(&Resources {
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
            Some(Path::new("/srv/machines/tl-alice-child-2222/disk0.qcow2"))
        );
        // Fresh QEMU/KVM unicast MAC address is explicitly assigned and distinct from source MAC.
        let nics = crate::netcond::nics(&out).unwrap();
        assert_eq!(nics.len(), 1);
        let mac = nics[0].mac.as_deref().expect("fresh MAC assigned");
        assert!(mac.starts_with("52:54:00:"), "unexpected MAC {mac}");
        assert_ne!(mac, "52:54:00:aa:bb:cc");
    }

    #[test]
    fn repeated_checkpoint_clones_receive_distinct_uuids_and_fresh_macs() {
        let sample = format!(
            "<domain type='kvm'>
  <name>tl-golden-ckpt</name>
  <uuid>11111111-1111-1111-1111-111111111111</uuid>
  <metadata>
    <testlab:machine xmlns:testlab='{TESTLAB_NS}' os='linux' variant='ubuntu-24.04' created='2026-01-01T00:00:00Z' instance='inst-1'/>
  </metadata>
  <devices>
    <disk type='file' device='disk'>
      <driver name='qemu' type='qcow2'/>
      <source file='/srv/machines/tl-golden-ckpt/disk0.qcow2'/>
      <target dev='vda' bus='virtio'/>
    </disk>
    <interface type='network'>
      <mac address='52:54:00:11:22:33'/>
      <source network='default'/>
      <model type='virtio'/>
    </interface>
  </devices>
</domain>"
        );
        let uuid_a = uuid::Uuid::new_v4();
        let uuid_b = uuid::Uuid::new_v4();
        assert_ne!(uuid_a, uuid_b);

        let renames_a = vec![(
            PathBuf::from("/srv/machines/tl-golden-ckpt/disk0.qcow2"),
            PathBuf::from("/srv/machines/tl-run-a/disk0.qcow2"),
        )];
        let renames_b = vec![(
            PathBuf::from("/srv/machines/tl-golden-ckpt/disk0.qcow2"),
            PathBuf::from("/srv/machines/tl-run-b/disk0.qcow2"),
        )];
        let make = |name, uuid, renames| {
            rewrite_for_clone(
                &sample,
                &CloneXmlParams {
                    target_name: name,
                    uuid,
                    created: "2026-06-01T12:00:00Z",
                    instance: "inst-1",
                    console_password: "pw123456",
                    os_hint: OsFamily::Linux,
                    variant_hint: "ubuntu-24.04",
                    base_image: None,
                    src_dir: Path::new("/srv/machines/tl-golden-ckpt"),
                    disk_renames: renames,
                    nvram_dest: None,
                    resources: None,
                    network: None,
                },
                |_| true,
            )
            .unwrap()
        };

        let xml_a = make("tl-run-a", uuid_a, &renames_a);
        let xml_b = make("tl-run-b", uuid_b, &renames_b);

        assert!(xml_a.contains(&uuid_a.to_string()));
        assert!(xml_b.contains(&uuid_b.to_string()));
        assert!(!xml_a.contains("11111111-1111-1111-1111-111111111111"));
        assert!(!xml_b.contains("11111111-1111-1111-1111-111111111111"));

        let mac_a = crate::netcond::nics(&xml_a).unwrap()[0]
            .mac
            .clone()
            .unwrap();
        let mac_b = crate::netcond::nics(&xml_b).unwrap()[0]
            .mac
            .clone()
            .unwrap();
        assert!(mac_a.starts_with("52:54:00:"));
        assert!(mac_b.starts_with("52:54:00:"));
        assert_ne!(mac_a, "52:54:00:11:22:33");
        assert_ne!(mac_b, "52:54:00:11:22:33");
        assert_ne!(mac_a, mac_b);
    }

    #[test]
    fn self_closing_metadata_and_interface_receive_instance_and_mac_on_clone() {
        let src_xml = "<domain type='kvm'>\
            <name>preexisting-vm</name>\
            <uuid>11111111-1111-1111-1111-111111111111</uuid>\
            <metadata/>\
            <memory unit='MiB'>2048</memory>\
            <vcpu>2</vcpu>\
            <devices>\
              <interface type='network'/>\
              <graphics type='spice' port='-1' passwd='oldsecret'/>\
            </devices>\
          </domain>";
        let out = rewrite_for_clone(
            src_xml,
            &CloneXmlParams {
                target_name: "tl-child",
                uuid: uuid::Uuid::new_v4(),
                created: "2026-01-01T00:00:00Z",
                instance: "inst-42",
                console_password: "newpassword",
                os_hint: OsFamily::Linux,
                variant_hint: "ubuntu-24.04",
                base_image: None,
                src_dir: Path::new("/srv/machines/preexisting-vm"),
                disk_renames: &[],
                nvram_dest: None,
                resources: None,
                network: None,
            },
            |_| true,
        )
        .unwrap();

        let facts = crate::inspect::parse_domain(&out).unwrap();
        assert_eq!(facts.name, "tl-child");
        assert_eq!(
            facts.testlab.as_ref().and_then(|t| t.instance.as_deref()),
            Some("inst-42"),
            "self-closing <metadata/> must be expanded with <testlab:machine instance='...'/>"
        );
        let nics = crate::netcond::nics(&out).unwrap();
        assert!(
            nics[0]
                .mac
                .as_deref()
                .is_some_and(|m| m.starts_with("52:54:00:")),
            "self-closing <interface/> must get a fresh MAC: {out}"
        );
        assert!(
            out.contains("passwd='newpassword'"),
            "SPICE password must rotate: {out}"
        );
        assert!(!out.contains("oldsecret"));
    }

    #[test]
    fn clone_strips_all_cdrom_sources_including_library_isos() {
        let src_xml = format!(
            "<domain type='kvm'>
  <name>tl-iso-parent</name>
  <uuid>11111111-1111-1111-1111-111111111111</uuid>
  <metadata>
    <testlab:machine xmlns:testlab='{TESTLAB_NS}' os='linux' variant='custom-iso' created='2026-01-01T00:00:00Z' instance='inst-1'/>
  </metadata>
  <devices>
    <disk type='file' device='disk'>
      <driver name='qemu' type='qcow2'/>
      <source file='/srv/machines/tl-iso-parent/disk0.qcow2'/>
      <target dev='vda' bus='virtio'/>
    </disk>
    <disk type='file' device='cdrom'>
      <driver name='qemu' type='raw'/>
      <source file='/srv/testlab/cache/sha256/debian-13.iso'/>
      <target dev='sda' bus='sata'/>
      <readonly/>
      <boot order='1'/>
    </disk>
    <disk type='file' device='cdrom'>
      <driver name='qemu' type='raw'/>
      <source file='/srv/testlab/cache/sha256/virtio-win.iso'/>
      <target dev='sdb' bus='sata'/>
      <readonly/>
    </disk>
  </devices>
</domain>"
        );
        let renames = vec![(
            PathBuf::from("/srv/machines/tl-iso-parent/disk0.qcow2"),
            PathBuf::from("/srv/machines/tl-iso-child/disk0.qcow2"),
        )];
        let out = rewrite_for_clone(
            &src_xml,
            &CloneXmlParams {
                target_name: "tl-iso-child",
                uuid: uuid::Uuid::new_v4(),
                created: "2026-06-01T12:00:00Z",
                instance: "inst-1",
                console_password: "newpw123",
                os_hint: OsFamily::Linux,
                variant_hint: "custom-iso",
                base_image: None,
                src_dir: Path::new("/srv/machines/tl-iso-parent"),
                disk_renames: &renames,
                nvram_dest: None,
                resources: None,
                network: None,
            },
            |_| true,
        )
        .unwrap();

        let cdroms = crate::inspect::parse_cdroms(&out).unwrap();
        assert_eq!(cdroms.len(), 2);
        assert_eq!(cdroms[0].target_dev, "sda");
        assert_eq!(cdroms[0].source, None);
        assert_eq!(cdroms[0].boot_order, Some(1));
        assert_eq!(cdroms[1].target_dev, "sdb");
        assert_eq!(cdroms[1].source, None);
        assert!(!out.contains("debian-13.iso"), "{out}");
        assert!(!out.contains("virtio-win.iso"), "{out}");
    }

    #[test]
    fn clone_strips_thermal_and_battery_qemu_args() {
        let base = format!(
            "<domain type='kvm'>
  <name>tl-hw-parent</name>
  <uuid>11111111-1111-1111-1111-111111111111</uuid>
  <metadata>
    <testlab:machine xmlns:testlab='{TESTLAB_NS}' os='linux' variant='ubuntu-24.04' created='2026-01-01T00:00:00Z' instance='inst-1'/>
  </metadata>
  <devices>
    <disk type='file' device='disk'>
      <driver name='qemu' type='qcow2'/>
      <source file='/srv/machines/tl-hw-parent/disk0.qcow2'/>
      <target dev='vda' bus='virtio'/>
    </disk>
  </devices>
</domain>"
        );
        let with_thm = crate::thermal::attach_bmc_xml(
            &base,
            &crate::thermal::ThermalBmcAttachment {
                bmc_port: 42001,
                acpi_port: 42002,
                ssdt_path: PathBuf::from("/srv/machines/tl-hw-parent/thermal-ssdt.aml"),
                reconnect_ms: true,
            },
        )
        .unwrap();
        let with_both = crate::battery::attach_battery_xml(
            &with_thm,
            &crate::battery::BatteryAttachment {
                acpi_port: 42003,
                ssdt_path: PathBuf::from("/srv/machines/tl-hw-parent/battery-ssdt.aml"),
                reconnect_ms: true,
            },
        )
        .unwrap();
        let renames = vec![(
            PathBuf::from("/srv/machines/tl-hw-parent/disk0.qcow2"),
            PathBuf::from("/srv/machines/tl-hw-child/disk0.qcow2"),
        )];
        let cloned = rewrite_for_clone(
            &with_both,
            &CloneXmlParams {
                target_name: "tl-hw-child",
                uuid: uuid::Uuid::new_v4(),
                created: "2026-06-01T12:00:00Z",
                instance: "inst-1",
                console_password: "newpw123",
                os_hint: OsFamily::Linux,
                variant_hint: "ubuntu-24.04",
                base_image: None,
                src_dir: Path::new("/srv/machines/tl-hw-parent"),
                disk_renames: &renames,
                nvram_dest: None,
                resources: None,
                network: None,
            },
            |_| true,
        )
        .unwrap();
        assert_eq!(crate::thermal::extract_bmc_port(&cloned), None);
        assert_eq!(crate::thermal::extract_acpi_port(&cloned), None);
        assert_eq!(crate::battery::extract_battery_port(&cloned), None);
        assert!(!cloned.contains("tlbat0"), "{cloned}");
        assert!(!cloned.contains("battery-ssdt.aml"), "{cloned}");
        assert!(!cloned.contains("<qemu:commandline>"), "{cloned}");
    }
}
