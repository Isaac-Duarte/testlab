//! Virtual thermal sensor support for libvirt/KVM domains (ACPI Thermal Zones + IPMI 2.0 BMC).
//!
//! Attaches:
//! 1. Standard QEMU `isa-ipmi-kcs` (`ioport=0x03e0,irq=0`) + `ipmi-bmc-extern` backed by an
//!    embedded loopback TCP IPMI 2.0 BMC ([`server::ThermalBmcManager`]) — exposing `Microsoft_IPMI`,
//!    `ipmitool`, and `ipmi_hwmon` without Q35 ISA/IRQ resource conflicts on Windows.
//! 2. Pure-Rust ACPI 2.0+ `SSDT` (`-acpitable file=.../thermal-ssdt.aml`) + loopback `isa-serial`
//!    (`index=3,iobase=0x02e0,irq=0`) — exposing native ACPI `ThermalZone` objects (`\_TZ.TZ00`..
//!    `TZ0F`) so Windows Performance Counters (`\Thermal Zone Information(*)\Temperature`), WMI
//!    `MSAcpi_ThermalZoneTemperature`, and Linux `/sys/class/thermal/thermal_zone*/temp` update
//!    live with UEFI Secure Boot enabled and zero custom guest drivers.

pub mod acpi;
pub(crate) mod ipmi;
pub(crate) mod server;
pub(crate) mod wire;

use std::fmt::Write as _;
use std::path::PathBuf;

use lab_core::{LabError, LabResult, ThermalConfig};
use roxmltree::Document;
use virt::connect::Connect;
use virt::sys;

use crate::connection::{Inner, is_active, lookup_for_with_facts};
use crate::error::from_virt;
use crate::guard::{Access, DomainClass};

/// Libvirt QEMU command-line XML namespace URI.
pub const QEMU_NS: &str = "http://libvirt.org/schemas/domain/qemu/1.0";
/// Chardev ID used by Testlab's virtual IPMI BMC in `<qemu:commandline>`.
pub const THERMAL_CHARDEV_ID: &str = "tlbmc0";
/// QEMU device ID of Testlab's external IPMI BMC backend.
pub const THERMAL_BMC_ID: &str = "tlbmc";
/// Chardev ID used by Testlab's ACPI thermal UART in `<qemu:commandline>`.
pub const THERMAL_ACPI_CHARDEV_ID: &str = "tlthm0";
/// Base ISA I/O port for `isa-ipmi-kcs` (`<= 0x03FF` avoids Windows Q35 ICH9 LPC Code 12).
pub const THERMAL_IPMI_IOPORT: u16 = 0x03E0;
/// QEMU 9.2.0 (`major * 1_000_000 + minor * 1_000 + release`) introduced `-chardev socket,reconnect-ms=`
/// and deprecated `reconnect=` (which QEMU 10.x/11.x removed).
pub const QEMU_RECONNECT_MS_MIN_VERSION: u32 = 9_002_000;

/// Loopback thermal hardware attachment parameters rendered into `<qemu:commandline>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThermalBmcAttachment {
    /// Host loopback TCP port bound for QEMU `ipmi-bmc-extern`.
    pub bmc_port: u16,
    /// Host loopback TCP port bound for QEMU `isa-serial` (`0x02E0`) ACPI thermal polling.
    pub acpi_port: u16,
    /// Host path to the domain's generated `thermal-ssdt.aml` table.
    pub ssdt_path: PathBuf,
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

fn socket_chardev_arg(id: &str, port: u16, reconnect_ms: bool) -> String {
    let reconnect = if reconnect_ms {
        "reconnect-ms=1000"
    } else {
        "reconnect=1"
    };
    format!("socket,id={id},host=127.0.0.1,port={port},{reconnect}")
}

/// Format the exact list of `<qemu:arg>` strings for `bmc`.
#[must_use]
pub fn qemu_args(bmc: &ThermalBmcAttachment) -> Vec<String> {
    vec![
        "-chardev".into(),
        socket_chardev_arg(THERMAL_CHARDEV_ID, bmc.bmc_port, bmc.reconnect_ms),
        "-device".into(),
        format!("ipmi-bmc-extern,id={THERMAL_BMC_ID},chardev={THERMAL_CHARDEV_ID}"),
        "-device".into(),
        format!("isa-ipmi-kcs,bmc={THERMAL_BMC_ID},ioport=0x{THERMAL_IPMI_IOPORT:04x},irq=0"),
        "-chardev".into(),
        socket_chardev_arg(THERMAL_ACPI_CHARDEV_ID, bmc.acpi_port, bmc.reconnect_ms),
        "-device".into(),
        format!(
            "isa-serial,index=3,iobase=0x{:04x},irq=0,chardev={THERMAL_ACPI_CHARDEV_ID}",
            acpi::THERMAL_ACPI_UART_IOBASE
        ),
        "-acpitable".into(),
        format!("file={}", bmc.ssdt_path.display()),
    ]
}

/// Render the `<qemu:commandline>` block attaching virtual IPMI + ACPI thermal sensors.
#[must_use]
pub fn render_qemu_commandline(bmc: &ThermalBmcAttachment) -> String {
    let mut out = String::with_capacity(512);
    let _ = writeln!(out, "  <qemu:commandline>");
    for arg in qemu_args(bmc) {
        let _ = writeln!(out, "    <qemu:arg value='{}'/>", crate::xml::esc(&arg));
    }
    let _ = writeln!(out, "  </qemu:commandline>");
    out
}

fn extract_chardev_port(domain_xml: &str, id: &str) -> Option<u16> {
    let doc = Document::parse(domain_xml).ok()?;
    let needle = format!("id={id}");
    for node in doc.descendants() {
        if node.is_element()
            && node.tag_name().name() == "arg"
            && node.tag_name().namespace() == Some(QEMU_NS)
            && let Some(val) = node.attribute("value")
            && val.contains(&needle)
        {
            for part in val.split(',') {
                if let Some(p) = part.strip_prefix("port=") {
                    return p.parse::<u16>().ok();
                }
            }
        }
    }
    None
}

/// Extract Testlab's virtual IPMI BMC loopback port from a libvirt domain XML document, if attached.
#[must_use]
pub fn extract_bmc_port(domain_xml: &str) -> Option<u16> {
    extract_chardev_port(domain_xml, THERMAL_CHARDEV_ID)
}

/// Extract Testlab's virtual ACPI thermal UART loopback port from a libvirt domain XML document.
#[must_use]
pub fn extract_acpi_port(domain_xml: &str) -> Option<u16> {
    extract_chardev_port(domain_xml, THERMAL_ACPI_CHARDEV_ID)
}

fn is_our_thermal_pair(flag: &str, val: &str) -> bool {
    (flag == "-chardev"
        && (val.contains(&format!("id={THERMAL_CHARDEV_ID}"))
            || val.contains(&format!("id={THERMAL_ACPI_CHARDEV_ID}"))))
        || (flag == "-device"
            && (val.contains(&format!("id={THERMAL_BMC_ID}"))
                || val.contains(&format!("bmc={THERMAL_BMC_ID}"))
                || val.contains(&format!("chardev={THERMAL_ACPI_CHARDEV_ID}"))))
        || (flag == "-acpitable" && val.ends_with(acpi::THERMAL_SSDT_FILE))
}

fn domain_has_exact_thermal_args(domain_xml: &str, expected: &[String]) -> bool {
    let Ok(doc) = Document::parse(domain_xml) else {
        return false;
    };
    let Some(cmdline) = doc.root_element().children().find(|n| {
        n.is_element()
            && n.tag_name().name() == "commandline"
            && n.tag_name().namespace() == Some(QEMU_NS)
    }) else {
        return false;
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
    let mut ours: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if i + 1 < args.len() && is_our_thermal_pair(args[i], args[i + 1]) {
            ours.push(args[i]);
            ours.push(args[i + 1]);
            i += 2;
        } else {
            i += 1;
        }
    }
    ours.len() == expected.len() && ours.iter().zip(expected.iter()).all(|(a, b)| *a == b)
}

/// Remove Testlab's thermal `<qemu:arg>` entries (and an empty `<qemu:commandline>` wrapper)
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

    let mut kept: Vec<&str> = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        if i + 1 < args.len() && is_our_thermal_pair(args[i], args[i + 1]) {
            i += 2;
        } else {
            kept.push(args[i]);
            i += 1;
        }
    }

    let range = cmdline.range();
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

/// Attach (or replace the ports/options of) Testlab's thermal `<qemu:commandline>` in
/// `domain_xml`, ensuring `xmlns:qemu` is declared on `<domain ...>`.
pub fn attach_bmc_xml(domain_xml: &str, bmc: &ThermalBmcAttachment) -> LabResult<String> {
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
        let mut out = String::with_capacity(with_ns.len() + 512);
        out.push_str(&with_ns[..close_pos]);
        for arg in qemu_args(bmc) {
            let _ = writeln!(out, "    <qemu:arg value='{}'/>", crate::xml::esc(&arg));
        }
        out.push_str(&with_ns[close_pos..]);
        return Ok(out);
    }

    let close_domain = with_ns
        .rfind("</domain>")
        .ok_or_else(|| LabError::backend("malformed libvirt XML: missing </domain>", None))?;
    let mut out = String::with_capacity(with_ns.len() + 512);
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
    let attached = extract_bmc_port(&xml).is_some() || extract_acpi_port(&xml).is_some();
    let live = inner.thermal.current_config(name);
    Ok((attached, live))
}

/// Ensure a domain's virtual thermal listeners and `thermal-ssdt.aml` are ready before
/// `virDomainCreate`, automatically migrating any legacy `<qemu:commandline>` flags (e.g., old
/// `reconnect=1`, `irq=5`, or missing ACPI SSDT/UART) to the current format before boot.
pub(crate) fn ensure_bmc_for_start(
    inner: &Inner,
    conn: &Connect,
    dom: virt::domain::Domain,
    name: &str,
) -> LabResult<virt::domain::Domain> {
    let Ok(xml) = dom.xml_desc(sys::VIR_DOMAIN_XML_INACTIVE | sys::VIR_DOMAIN_XML_SECURE) else {
        return Ok(dom);
    };
    let bmc_port = extract_bmc_port(&xml);
    let acpi_port = extract_acpi_port(&xml);
    if bmc_port.is_none() && acpi_port.is_none() {
        return Ok(dom);
    }
    let uuid = dom
        .uuid_string()
        .ok()
        .and_then(|s| uuid::Uuid::parse_str(&s).ok())
        .unwrap_or_else(uuid::Uuid::new_v4);
    let cfg = inner
        .thermal
        .current_config(name)
        .unwrap_or_else(ThermalConfig::default_enabled);
    let ports = inner.thermal.ensure_running(
        name,
        bmc_port.unwrap_or(0),
        acpi_port.unwrap_or(0),
        cfg.clone(),
        uuid,
    )?;

    let mdir = inner.machine_dir(name);
    let ssdt_path = acpi::write_ssdt_file(&mdir, &cfg)?;
    let attachment = ThermalBmcAttachment {
        bmc_port: ports.bmc_port,
        acpi_port: ports.acpi_port,
        ssdt_path,
        reconnect_ms: qemu_uses_reconnect_ms(conn),
    };
    let expected = qemu_args(&attachment);
    if !domain_has_exact_thermal_args(&xml, &expected) {
        let next_xml = attach_bmc_xml(&xml, &attachment)?;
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
/// * If running and virtual thermal hardware is already attached: updates temperatures,
///   thresholds, and fault flags live across both ACPI Thermal Zones and IPMI!
/// * If running and attaching/detaching hardware is requested: returns an actionable conflict
///   asking the caller to stop the machine once (ISA devices and ACPI tables are not hot-pluggable).
/// * If stopped: attaches or detaches `<qemu:commandline>`, writes/removes `thermal-ssdt.aml`,
///   and starts/stops the loopback listeners accordingly.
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
    let existing_bmc = extract_bmc_port(&inactive_xml);
    let existing_acpi = extract_acpi_port(&inactive_xml);
    let already_attached = existing_bmc.is_some() || existing_acpi.is_some();
    let uuid = dom
        .uuid_string()
        .ok()
        .and_then(|s| uuid::Uuid::parse_str(&s).ok())
        .unwrap_or_else(uuid::Uuid::new_v4);
    let mdir = inner.machine_dir(name);

    if !config.enabled {
        if running && already_attached {
            return Err(LabError::conflict(
                format!("stop '{name}' before disabling virtual thermal sensor hardware"),
                Some("Virtual thermal hardware cannot be hot-unplugged from a running VM."),
            ));
        }
        if already_attached {
            let next_xml = detach_bmc_xml(&inactive_xml)?;
            conn.define_domain_xml(&next_xml).map_err(|e| {
                from_virt(
                    &e,
                    &format!("remove virtual thermal hardware from '{name}'"),
                )
            })?;
        }
        acpi::remove_ssdt_file(&mdir);
        inner.thermal.stop(name);
        return Ok(false);
    }

    // Enabling or updating sensors.
    let reconnect_ms = qemu_uses_reconnect_ms(conn);
    if already_attached {
        let ports = inner.thermal.ensure_running(
            name,
            existing_bmc.unwrap_or(0),
            existing_acpi.unwrap_or(0),
            config.clone(),
            uuid,
        )?;
        if !running {
            let ssdt_path = acpi::write_ssdt_file(&mdir, config)?;
            let attachment = ThermalBmcAttachment {
                bmc_port: ports.bmc_port,
                acpi_port: ports.acpi_port,
                ssdt_path,
                reconnect_ms,
            };
            let expected = qemu_args(&attachment);
            if !domain_has_exact_thermal_args(&inactive_xml, &expected) {
                let next_xml = attach_bmc_xml(&inactive_xml, &attachment)?;
                conn.define_domain_xml(&next_xml).map_err(|e| {
                    from_virt(&e, &format!("update virtual thermal hardware on '{name}'"))
                })?;
            }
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

    let ports = inner
        .thermal
        .ensure_running(name, 0, 0, config.clone(), uuid)?;
    let ssdt_path = match acpi::write_ssdt_file(&mdir, config) {
        Ok(p) => p,
        Err(e) => {
            inner.thermal.stop(name);
            return Err(e);
        }
    };
    let attachment = ThermalBmcAttachment {
        bmc_port: ports.bmc_port,
        acpi_port: ports.acpi_port,
        ssdt_path,
        reconnect_ms,
    };
    let next_xml = attach_bmc_xml(&inactive_xml, &attachment)?;
    if let Err(e) = conn.define_domain_xml(&next_xml) {
        acpi::remove_ssdt_file(&mdir);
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
        assert_eq!(extract_acpi_port(SAMPLE_XML), None);

        let legacy = ThermalBmcAttachment {
            bmc_port: 43123,
            acpi_port: 43124,
            ssdt_path: PathBuf::from("/var/lib/testlab/machines/tl-demo/thermal-ssdt.aml"),
            reconnect_ms: false,
        };
        let attached = attach_bmc_xml(SAMPLE_XML, &legacy).unwrap();
        assert!(attached.contains(QEMU_NS));
        assert_eq!(extract_bmc_port(&attached), Some(43123));
        assert_eq!(extract_acpi_port(&attached), Some(43124));
        assert!(attached.contains("port=43123,reconnect=1"));
        assert!(attached.contains("port=43124,reconnect=1"));
        assert!(attached.contains("isa-ipmi-kcs,bmc=tlbmc,ioport=0x03e0,irq=0"));
        assert!(attached.contains("isa-serial,index=3,iobase=0x02e0,irq=0,chardev=tlthm0"));
        assert!(attached.contains("file=/var/lib/testlab/machines/tl-demo/thermal-ssdt.aml"));

        // Re-attaching with QEMU 9.2+ reconnect-ms replaces legacy args cleanly without duplicates.
        let modern = ThermalBmcAttachment {
            bmc_port: 44998,
            acpi_port: 44999,
            ssdt_path: PathBuf::from("/var/lib/testlab/machines/tl-demo/thermal-ssdt.aml"),
            reconnect_ms: true,
        };
        let replaced = attach_bmc_xml(&attached, &modern).unwrap();
        assert_eq!(extract_bmc_port(&replaced), Some(44998));
        assert_eq!(extract_acpi_port(&replaced), Some(44999));
        assert!(replaced.contains("port=44998,reconnect-ms=1000"));
        assert!(replaced.contains("port=44999,reconnect-ms=1000"));
        assert!(!replaced.contains("reconnect=1"));
        assert_eq!(replaced.matches("isa-ipmi-kcs").count(), 1);
        assert_eq!(replaced.matches("isa-serial").count(), 1);
        assert_eq!(replaced.matches("-acpitable").count(), 1);
        assert!(domain_has_exact_thermal_args(
            &replaced,
            &qemu_args(&modern)
        ));

        let detached = detach_bmc_xml(&replaced).unwrap();
        assert_eq!(extract_bmc_port(&detached), None);
        assert_eq!(extract_acpi_port(&detached), None);
        assert!(!detached.contains("tlbmc0"));
        assert!(!detached.contains("tlthm0"));
        assert!(!detached.contains("thermal-ssdt.aml"));
        assert!(!detached.contains("<qemu:commandline>"));
    }

    #[test]
    fn detach_preserves_unrelated_qemu_args() {
        let xml = format!(
            "<domain type='kvm' xmlns:qemu='{QEMU_NS}'>\n  <name>tl-x</name>\n  <qemu:commandline>\n    <qemu:arg value='-cpu'/>\n    <qemu:arg value='host'/>\n  </qemu:commandline>\n</domain>\n"
        );
        let attached = attach_bmc_xml(
            &xml,
            &ThermalBmcAttachment {
                bmc_port: 41234,
                acpi_port: 41235,
                ssdt_path: PathBuf::from("/tmp/tl-x/thermal-ssdt.aml"),
                reconnect_ms: true,
            },
        )
        .unwrap();
        assert_eq!(extract_bmc_port(&attached), Some(41234));
        assert_eq!(extract_acpi_port(&attached), Some(41235));
        assert!(attached.contains("port=41234,reconnect-ms=1000"));
        assert!(attached.contains("value='-cpu'"));

        let detached = detach_bmc_xml(&attached).unwrap();
        assert_eq!(extract_bmc_port(&detached), None);
        assert_eq!(extract_acpi_port(&detached), None);
        assert!(detached.contains("value='-cpu'"));
        assert!(detached.contains("value='host'"));
    }
}
