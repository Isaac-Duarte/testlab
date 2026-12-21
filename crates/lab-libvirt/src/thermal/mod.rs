//! Virtual IPMI 2.0 thermal sensor support for libvirt/KVM domains.
//!
//! Attaches a standard QEMU `isa-ipmi-kcs` + `ipmi-bmc-extern` device backed by an embedded
//! loopback TCP BMC responder ([`server::ThermalBmcManager`]) inside `lab-node`. Both Linux
//! (`ipmi_si` + `ipmi_hwmon` / `lm-sensors` / `ipmitool`) and Windows (inbox `ipmidrv.sys` /
//! WMI `Microsoft_IPMI` / `ipmitool`) discover the virtual thermal sensors automatically with
//! UEFI Secure Boot enabled and zero guest driver installs.

pub(crate) mod ipmi;
pub(crate) mod server;
pub(crate) mod wire;

use std::fmt::Write as _;

use lab_core::{LabError, LabResult, ThermalConfig};
use roxmltree::Document;
use virt::connect::Connect;
use virt::sys;

use crate::connection::{Inner, is_active, lookup_for_with_facts};
use crate::error::from_virt;
use crate::guard::{Access, DomainClass};

/// Libvirt QEMU command-line XML namespace URI.
pub const QEMU_NS: &str = "http://libvirt.org/schemas/domain/qemu/1.0";
/// Chardev ID prefix used by Testlab's virtual thermal BMC in `<qemu:commandline>`.
pub const THERMAL_CHARDEV_ID: &str = "tlbmc0";
/// QEMU device ID of Testlab's external IPMI BMC backend.
pub const THERMAL_BMC_ID: &str = "tlbmc";
/// QEMU 9.2.0 (`major * 1_000_000 + minor * 1_000 + release`) introduced `-chardev socket,reconnect-ms=`
/// and deprecated `reconnect=` (which QEMU 10.x/11.x removed).
pub const QEMU_RECONNECT_MS_MIN_VERSION: u32 = 9_002_000;

/// Loopback BMC attachment parameters rendered into `<qemu:commandline>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThermalBmcAttachment {
    /// Host loopback TCP port bound by [`server::ThermalBmcManager`].
    pub port: u16,
    /// Use `reconnect-ms=1000` (QEMU ≥ 9.2) instead of legacy `reconnect=1` (QEMU < 9.2).
    pub reconnect_ms: bool,
}

/// Detect whether the connected QEMU hypervisor supports `-chardev socket,reconnect-ms=`
/// (QEMU ≥ 9.2.0; required on QEMU 10.x/11.x where `reconnect=` was removed).
#[must_use]
pub fn qemu_uses_reconnect_ms(conn: &Connect) -> bool {
    conn.hyp_version()
        .is_ok_and(|ver| ver >= QEMU_RECONNECT_MS_MIN_VERSION)
}

/// Format the `-chardev` socket argument value for `bmc`.
#[must_use]
pub fn chardev_arg(bmc: ThermalBmcAttachment) -> String {
    let reconnect = if bmc.reconnect_ms {
        "reconnect-ms=1000"
    } else {
        "reconnect=1"
    };
    format!(
        "socket,id={THERMAL_CHARDEV_ID},host=127.0.0.1,port={},{reconnect}",
        bmc.port
    )
}

/// Render the `<qemu:commandline>` block attaching `ipmi-bmc-extern` + `isa-ipmi-kcs`.
#[must_use]
pub fn render_qemu_commandline(bmc: ThermalBmcAttachment) -> String {
    let mut out = String::with_capacity(320);
    let _ = writeln!(out, "  <qemu:commandline>");
    let _ = writeln!(out, "    <qemu:arg value='-chardev'/>");
    let _ = writeln!(out, "    <qemu:arg value='{}'/>", chardev_arg(bmc));
    let _ = writeln!(out, "    <qemu:arg value='-device'/>");
    let _ = writeln!(
        out,
        "    <qemu:arg value='ipmi-bmc-extern,id={THERMAL_BMC_ID},chardev={THERMAL_CHARDEV_ID}'/>"
    );
    let _ = writeln!(out, "    <qemu:arg value='-device'/>");
    let _ = writeln!(
        out,
        "    <qemu:arg value='isa-ipmi-kcs,bmc={THERMAL_BMC_ID},irq=5'/>"
    );
    let _ = writeln!(out, "  </qemu:commandline>");
    out
}

fn extract_bmc_chardev_arg(domain_xml: &str) -> Option<String> {
    let doc = Document::parse(domain_xml).ok()?;
    for node in doc.descendants() {
        if node.is_element()
            && node.tag_name().name() == "arg"
            && node.tag_name().namespace() == Some(QEMU_NS)
            && let Some(val) = node.attribute("value")
            && val.contains(&format!("id={THERMAL_CHARDEV_ID}"))
        {
            return Some(val.to_owned());
        }
    }
    None
}

/// Extract Testlab's virtual thermal BMC loopback port from a libvirt domain XML document, if
/// attached.
#[must_use]
pub fn extract_bmc_port(domain_xml: &str) -> Option<u16> {
    let val = extract_bmc_chardev_arg(domain_xml)?;
    for part in val.split(',') {
        if let Some(p) = part.strip_prefix("port=") {
            return p.parse::<u16>().ok();
        }
    }
    None
}

/// Remove Testlab's thermal BMC `<qemu:arg>` entries (and an empty `<qemu:commandline>` wrapper)
/// from `domain_xml`, preserving any unrelated `<qemu:commandline>` arguments.
pub fn detach_bmc_xml(domain_xml: &str) -> LabResult<String> {
    let doc = Document::parse(domain_xml)
        .map_err(|e| LabError::backend(format!("could not parse libvirt XML: {e}"), None))?;
    let Some(cmdline) = doc.root_element().children().find(|n| {
        n.is_element()
            && n.tag_name().name() == "commandline"
            && n.tag_name().namespace() == Some(QEMU_NS)
    }) else {
        return Ok(domain_xml.to_owned());
    };

    let args: Vec<&str> = cmdline
        .children()
        .filter(|n| {
            n.is_element()
                && n.tag_name().name() == "arg"
                && n.tag_name().namespace() == Some(QEMU_NS)
        })
        .filter_map(|n| n.attribute("value"))
        .collect();

    // Filter out our three `-chardev` / `-device` pairs.
    let mut kept: Vec<&str> = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let is_ours = if i + 1 < args.len() {
            let next = args[i + 1];
            (args[i] == "-chardev" && next.contains(&format!("id={THERMAL_CHARDEV_ID}")))
                || (args[i] == "-device"
                    && (next.contains(&format!("id={THERMAL_BMC_ID}"))
                        || next.contains(&format!("bmc={THERMAL_BMC_ID}"))))
        } else {
            false
        };
        if is_ours {
            i += 2;
        } else {
            kept.push(args[i]);
            i += 1;
        }
    }

    let range = cmdline.range();
    // Trim leading spaces on the line before `<qemu:commandline>` if we are removing the whole block.
    let mut start = range.start;
    while start > 0 && domain_xml.as_bytes()[start - 1] == b' ' {
        start -= 1;
    }
    let mut end = range.end;
    if domain_xml.as_bytes().get(end) == Some(&b'\n') {
        end += 1;
    }

    let mut out = String::with_capacity(domain_xml.len());
    out.push_str(&domain_xml[..start]);
    if !kept.is_empty() {
        let _ = writeln!(out, "  <qemu:commandline>");
        for val in kept {
            let _ = writeln!(out, "    <qemu:arg value='{}'/>", crate::xml::esc(val));
        }
        let _ = writeln!(out, "  </qemu:commandline>");
    }
    out.push_str(&domain_xml[end..]);
    Ok(out)
}

/// Attach (or replace the port/options of) Testlab's thermal BMC `<qemu:commandline>` in
/// `domain_xml`, ensuring `xmlns:qemu` is declared on `<domain ...>`.
pub fn attach_bmc_xml(domain_xml: &str, bmc: ThermalBmcAttachment) -> LabResult<String> {
    let cleaned = detach_bmc_xml(domain_xml)?;
    let with_ns = ensure_qemu_ns(&cleaned)?;

    let doc = Document::parse(&with_ns)
        .map_err(|e| LabError::backend(format!("could not parse libvirt XML: {e}"), None))?;

    // If an existing `<qemu:commandline>` survived (from unrelated args), append our args inside it.
    if let Some(cmdline) = doc.root_element().children().find(|n| {
        n.is_element()
            && n.tag_name().name() == "commandline"
            && n.tag_name().namespace() == Some(QEMU_NS)
    }) {
        let close_pos = with_ns[cmdline.range()]
            .rfind("</")
            .map(|rel| cmdline.range().start + rel)
            .ok_or_else(|| {
                LabError::backend("malformed <qemu:commandline> element in domain XML", None)
            })?;
        let mut out = String::with_capacity(with_ns.len() + 256);
        out.push_str(&with_ns[..close_pos]);
        let _ = writeln!(out, "    <qemu:arg value='-chardev'/>");
        let _ = writeln!(out, "    <qemu:arg value='{}'/>", chardev_arg(bmc));
        let _ = writeln!(out, "    <qemu:arg value='-device'/>");
        let _ = writeln!(
            out,
            "    <qemu:arg value='ipmi-bmc-extern,id={THERMAL_BMC_ID},chardev={THERMAL_CHARDEV_ID}'/>"
        );
        let _ = writeln!(out, "    <qemu:arg value='-device'/>");
        let _ = writeln!(
            out,
            "    <qemu:arg value='isa-ipmi-kcs,bmc={THERMAL_BMC_ID},irq=5'/>"
        );
        out.push_str(&with_ns[close_pos..]);
        return Ok(out);
    }

    let close_domain = with_ns
        .rfind("</domain>")
        .ok_or_else(|| LabError::backend("malformed libvirt XML: missing </domain>", None))?;
    let mut out = String::with_capacity(with_ns.len() + 320);
    out.push_str(&with_ns[..close_domain]);
    out.push_str(&render_qemu_commandline(bmc));
    out.push_str(&with_ns[close_domain..]);
    Ok(out)
}

fn ensure_qemu_ns(domain_xml: &str) -> LabResult<String> {
    let doc = Document::parse(domain_xml)
        .map_err(|e| LabError::backend(format!("could not parse libvirt XML: {e}"), None))?;
    let root = doc.root_element();
    if root.namespaces().any(|ns| ns.uri() == QEMU_NS) {
        return Ok(domain_xml.to_owned());
    }
    let open_end = domain_xml[root.range().start..]
        .find('>')
        .map(|rel| root.range().start + rel)
        .ok_or_else(|| LabError::backend("malformed <domain> opening tag", None))?;
    let mut out = String::with_capacity(domain_xml.len() + 64);
    out.push_str(&domain_xml[..open_end]);
    let _ = write!(out, " xmlns:qemu='{QEMU_NS}'");
    out.push_str(&domain_xml[open_end..]);
    Ok(out)
}

/// Inspect a domain's virtual thermal hardware attachment and active config.
pub(crate) fn thermal_state_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
) -> LabResult<(bool, Option<ThermalConfig>)> {
    let (dom, class, _) = lookup_for_with_facts(inner, conn, name, Access::Read, 0)?;
    if class != DomainClass::Ours {
        return Ok((false, None));
    }
    let xml = dom
        .xml_desc(sys::VIR_DOMAIN_XML_INACTIVE)
        .or_else(|_| dom.xml_desc(0))
        .map_err(|e| from_virt(&e, &format!("read the definition of '{name}'")))?;
    let attached = extract_bmc_port(&xml).is_some();
    let live = inner.thermal.current_config(name);
    Ok((attached, live))
}

/// Ensure a domain's virtual BMC listener is running before `virDomainCreate` if its XML defines
/// a thermal BMC port, and migrate stale `-chardev socket` reconnect flags (`reconnect=1` ↔
/// `reconnect-ms=1000`) to match the host QEMU version before boot.
pub(crate) fn ensure_bmc_for_start(
    inner: &Inner,
    conn: &Connect,
    dom: virt::domain::Domain,
    name: &str,
) -> LabResult<virt::domain::Domain> {
    let Ok(xml) = dom.xml_desc(sys::VIR_DOMAIN_XML_INACTIVE | sys::VIR_DOMAIN_XML_SECURE) else {
        return Ok(dom);
    };
    let Some(port) = extract_bmc_port(&xml) else {
        return Ok(dom);
    };
    let uuid = dom
        .uuid_string()
        .ok()
        .and_then(|s| uuid::Uuid::parse_str(&s).ok())
        .unwrap_or_else(uuid::Uuid::new_v4);
    let cfg = inner
        .thermal
        .current_config(name)
        .unwrap_or_else(ThermalConfig::default_enabled);
    inner.thermal.ensure_running(name, port, cfg, uuid)?;

    let bmc = ThermalBmcAttachment {
        port,
        reconnect_ms: qemu_uses_reconnect_ms(conn),
    };
    if extract_bmc_chardev_arg(&xml).as_deref() != Some(chardev_arg(bmc).as_str()) {
        let next_xml = attach_bmc_xml(&xml, bmc)?;
        let updated = conn.define_domain_xml(&next_xml).map_err(|e| {
            from_virt(
                &e,
                &format!("update virtual thermal hardware arguments on '{name}'"),
            )
        })?;
        return Ok(updated);
    }
    Ok(dom)
}

/// Apply `config` to domain `name` (`DomainClass::Ours` only).
///
/// * If running and virtual BMC is already attached: updates temperatures/thresholds/faults live!
/// * If running and attaching/detaching hardware is requested: returns an actionable conflict
///   asking the caller to stop the machine once (ISA KCS devices are not hot-pluggable in QEMU).
/// * If stopped: attaches or detaches `<qemu:commandline>` cleanly in the persistent domain XML
///   and starts/stops the loopback BMC listener accordingly.
pub(crate) fn apply_thermal_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
    config: &ThermalConfig,
) -> LabResult<bool> {
    let (dom, class, _) = lookup_for_with_facts(inner, conn, name, Access::Destroy, 0)?;
    if class != DomainClass::Ours {
        return Err(LabError::forbidden(
            "virtual thermal sensors can only be changed on machines created by Testlab",
            None,
        ));
    }
    let running = is_active(&dom, name)?;
    let inactive_xml = dom
        .xml_desc(sys::VIR_DOMAIN_XML_INACTIVE | sys::VIR_DOMAIN_XML_SECURE)
        .map_err(|e| from_virt(&e, &format!("read the definition of '{name}'")))?;
    let existing_port = extract_bmc_port(&inactive_xml);
    let uuid = dom
        .uuid_string()
        .ok()
        .and_then(|s| uuid::Uuid::parse_str(&s).ok())
        .unwrap_or_else(uuid::Uuid::new_v4);

    if !config.enabled {
        if running && existing_port.is_some() {
            return Err(LabError::conflict(
                format!("stop '{name}' before disabling virtual thermal sensor hardware"),
                Some("Virtual IPMI hardware cannot be hot-unplugged from a running VM."),
            ));
        }
        if existing_port.is_some() {
            let next_xml = detach_bmc_xml(&inactive_xml)?;
            conn.define_domain_xml(&next_xml).map_err(|e| {
                from_virt(
                    &e,
                    &format!("remove virtual thermal hardware from '{name}'"),
                )
            })?;
        }
        inner.thermal.stop(name);
        return Ok(false);
    }

    // Enabling or updating sensors.
    let reconnect_ms = qemu_uses_reconnect_ms(conn);
    if let Some(port) = existing_port {
        inner
            .thermal
            .ensure_running(name, port, config.clone(), uuid)?;
        let bmc = ThermalBmcAttachment { port, reconnect_ms };
        if !running
            && extract_bmc_chardev_arg(&inactive_xml).as_deref() != Some(chardev_arg(bmc).as_str())
        {
            let next_xml = attach_bmc_xml(&inactive_xml, bmc)?;
            conn.define_domain_xml(&next_xml).map_err(|e| {
                from_virt(&e, &format!("update virtual thermal hardware on '{name}'"))
            })?;
        }
        return Ok(true);
    }

    if running {
        return Err(LabError::conflict(
            format!("stop '{name}' once to attach virtual thermal sensor hardware"),
            Some(
                "Once attached, sensor temperatures and thresholds can be changed live while the VM runs.",
            ),
        ));
    }

    let port = inner
        .thermal
        .ensure_running(name, 0, config.clone(), uuid)?;
    let next_xml = attach_bmc_xml(&inactive_xml, ThermalBmcAttachment { port, reconnect_ms })?;
    if let Err(e) = conn.define_domain_xml(&next_xml) {
        inner.thermal.stop(name);
        return Err(from_virt(
            &e,
            &format!("attach virtual thermal hardware to '{name}'"),
        ));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_XML: &str = "\
<domain type='kvm'>
  <name>tl-demo</name>
  <devices>
    <rng model='virtio'/>
  </devices>
</domain>
";

    #[test]
    fn attach_extract_and_detach_round_trip() {
        assert_eq!(extract_bmc_port(SAMPLE_XML), None);

        let legacy = ThermalBmcAttachment {
            port: 43123,
            reconnect_ms: false,
        };
        let attached = attach_bmc_xml(SAMPLE_XML, legacy).unwrap();
        assert!(attached.contains(QEMU_NS));
        assert_eq!(extract_bmc_port(&attached), Some(43123));
        assert!(attached.contains("port=43123,reconnect=1"));
        assert!(attached.contains("isa-ipmi-kcs,bmc=tlbmc,irq=5"));

        // Re-attaching with QEMU 9.2+ reconnect-ms replaces legacy reconnect=1 cleanly.
        let modern = ThermalBmcAttachment {
            port: 44999,
            reconnect_ms: true,
        };
        let replaced = attach_bmc_xml(&attached, modern).unwrap();
        assert_eq!(extract_bmc_port(&replaced), Some(44999));
        assert!(replaced.contains("port=44999,reconnect-ms=1000"));
        assert!(!replaced.contains("reconnect=1"));
        assert_eq!(replaced.matches("isa-ipmi-kcs").count(), 1);

        let detached = detach_bmc_xml(&replaced).unwrap();
        assert_eq!(extract_bmc_port(&detached), None);
        assert!(!detached.contains("tlbmc0"));
        assert!(!detached.contains("<qemu:commandline>"));
    }

    #[test]
    fn detach_preserves_unrelated_qemu_args() {
        let xml = format!(
            "<domain type='kvm' xmlns:qemu='{QEMU_NS}'>\n  <name>tl-x</name>\n  <qemu:commandline>\n    <qemu:arg value='-cpu'/>\n    <qemu:arg value='host'/>\n  </qemu:commandline>\n</domain>\n"
        );
        let attached = attach_bmc_xml(
            &xml,
            ThermalBmcAttachment {
                port: 41234,
                reconnect_ms: true,
            },
        )
        .unwrap();
        assert_eq!(extract_bmc_port(&attached), Some(41234));
        assert!(attached.contains("port=41234,reconnect-ms=1000"));
        assert!(attached.contains("value='-cpu'"));

        let detached = detach_bmc_xml(&attached).unwrap();
        assert_eq!(extract_bmc_port(&detached), None);
        assert!(detached.contains("value='-cpu'"));
        assert!(detached.contains("value='host'"));
    }
}
