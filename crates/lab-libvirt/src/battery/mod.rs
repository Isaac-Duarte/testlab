//! Virtual ACPI battery, AC adapter, and battery health emulation for libvirt/KVM domains.
//!
//! Attaches a pure-Rust ACPI 2.0+ `SSDT` (`-acpitable file=.../battery-ssdt.aml`) backed by a
//! dedicated loopback `isa-serial` UART (`index=2,iobase=0x02d0,irq=0,chardev=tlbat0`) served by
//! [`server::BatteryAcpiManager`]:
//!
//! - **`\_SB.AC0`** (`ACPI0003`): AC adapter `_PSR` (online/offline).
//! - **`\_SB.BAT0`** (`PNP0C0A`): Control Method Battery `_STA` (present/absent), `_BST` (live
//!   charge/state/rate/voltage), Revision 0 `_BIX` (health, cycle count, identity strings), and
//!   `_BIF` legacy fallback.
//! - **`\_TZ.BTZN`**: 1.0 s OS-driven poll triggering `Notify (\_SB.AC0, 0x80)`,
//!   `Notify (\_SB.BAT0, 0x81)`, and `Notify (\_SB.BAT0, 0x80)` whenever live state changes.
//!
//! Coexists cleanly with [`crate::thermal`] inside a single `<qemu:commandline>` block.

pub mod acpi;
pub(crate) mod server;

use std::fmt::Write as _;
use std::path::PathBuf;

use lab_core::{BatteryConfig, LabError, LabResult};
use roxmltree::Document;
use virt::connect::Connect;
use virt::sys;

pub use crate::thermal::QEMU_NS;
pub use acpi::BATTERY_ACPI_UART_IOBASE;

use crate::connection::{Inner, is_active, lookup_for_with_facts};
use crate::error::from_virt;
use crate::guard::{Access, DomainClass};
use crate::thermal::qemu_uses_reconnect_ms;

/// Chardev ID used by Testlab's virtual ACPI battery UART in `<qemu:commandline>`.
pub const BATTERY_CHARDEV_ID: &str = "tlbat0";

/// Loopback battery hardware attachment parameters rendered into `<qemu:commandline>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatteryAttachment {
    /// Host loopback TCP port bound for QEMU `isa-serial` (`0x02D0`) ACPI battery polling.
    pub acpi_port: u16,
    /// Host path to the domain's generated `battery-ssdt.aml` table.
    pub ssdt_path: PathBuf,
    /// Use `reconnect-ms=1000` (QEMU ≥ 9.2) instead of legacy `reconnect=1` (QEMU < 9.2).
    pub reconnect_ms: bool,
}

fn socket_chardev_arg(port: u16, reconnect_ms: bool) -> String {
    let reconnect = if reconnect_ms {
        "reconnect-ms=1000"
    } else {
        "reconnect=1"
    };
    format!("socket,id={BATTERY_CHARDEV_ID},host=127.0.0.1,port={port},{reconnect}")
}

/// Format the exact list of `<qemu:arg>` strings for `bat`.
#[must_use]
pub fn qemu_args(bat: &BatteryAttachment) -> Vec<String> {
    vec![
        "-chardev".into(),
        socket_chardev_arg(bat.acpi_port, bat.reconnect_ms),
        "-device".into(),
        format!(
            "isa-serial,index=2,iobase=0x{BATTERY_ACPI_UART_IOBASE:04x},irq=0,chardev={BATTERY_CHARDEV_ID}"
        ),
        "-acpitable".into(),
        format!("file={}", bat.ssdt_path.display()),
    ]
}

/// Render a standalone `<qemu:commandline>` block attaching virtual ACPI battery hardware.
#[must_use]
pub fn render_qemu_commandline(bat: &BatteryAttachment) -> String {
    let mut out = String::with_capacity(256);
    let _ = writeln!(out, "  <qemu:commandline>");
    for arg in qemu_args(bat) {
        let _ = writeln!(out, "    <qemu:arg value='{}'/>", crate::xml::esc(&arg));
    }
    let _ = writeln!(out, "  </qemu:commandline>");
    out
}

/// Extract Testlab's virtual ACPI battery UART loopback port from a libvirt domain XML document.
#[must_use]
pub fn extract_battery_port(domain_xml: &str) -> Option<u16> {
    let doc = Document::parse(domain_xml).ok()?;
    let needle = format!("id={BATTERY_CHARDEV_ID}");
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

fn is_our_battery_pair(flag: &str, val: &str) -> bool {
    (flag == "-chardev" && val.contains(&format!("id={BATTERY_CHARDEV_ID}")))
        || (flag == "-device" && val.contains(&format!("chardev={BATTERY_CHARDEV_ID}")))
        || (flag == "-acpitable" && val.ends_with(acpi::BATTERY_SSDT_FILE))
}

fn domain_has_exact_battery_args(domain_xml: &str, expected: &[String]) -> bool {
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
        if i + 1 < args.len() && is_our_battery_pair(args[i], args[i + 1]) {
            ours.push(args[i]);
            ours.push(args[i + 1]);
            i += 2;
        } else {
            i += 1;
        }
    }
    ours.len() == expected.len() && ours.iter().zip(expected.iter()).all(|(a, b)| *a == b)
}

/// Remove Testlab's battery `<qemu:arg>` entries (and an empty `<qemu:commandline>` wrapper)
/// from `domain_xml`, preserving thermal and any unrelated `<qemu:commandline>` arguments.
pub fn detach_battery_xml(domain_xml: &str) -> LabResult<String> {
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
        if i + 1 < args.len() && is_our_battery_pair(args[i], args[i + 1]) {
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

/// Attach (or replace the port/options of) Testlab's battery `<qemu:arg>` entries inside
/// `domain_xml`, ensuring `xmlns:qemu` is declared on `<domain ...>` and merging into any
/// existing `<qemu:commandline>` block (e.g. thermal sensors).
pub fn attach_battery_xml(domain_xml: &str, bat: &BatteryAttachment) -> LabResult<String> {
    let cleaned = detach_battery_xml(domain_xml)?;
    let with_ns = ensure_qemu_ns(&cleaned)?;

    let doc = Document::parse(&with_ns)
        .map_err(|e| LabError::backend(format!("could not parse libvirt XML: {e}"), None))?;

    // If an existing `<qemu:commandline>` survived (from thermal or unrelated args), append inside it.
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
        let mut line_start = close_pos;
        while line_start > 0 && matches!(with_ns.as_bytes()[line_start - 1], b' ' | b'\t') {
            line_start -= 1;
        }
        let close_indent = &with_ns[line_start..close_pos];
        let mut out = String::with_capacity(with_ns.len() + 256);
        out.push_str(&with_ns[..line_start]);
        if !out.ends_with('\n') {
            out.push('\n');
        }
        for arg in qemu_args(bat) {
            let _ = writeln!(out, "    <qemu:arg value='{}'/>", crate::xml::esc(&arg));
        }
        out.push_str(close_indent);
        out.push_str(&with_ns[close_pos..]);
        return Ok(out);
    }

    let close_domain = with_ns
        .rfind("</domain>")
        .ok_or_else(|| LabError::backend("malformed libvirt XML: missing </domain>", None))?;
    let mut out = String::with_capacity(with_ns.len() + 256);
    out.push_str(&with_ns[..close_domain]);
    out.push_str(&render_qemu_commandline(bat));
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

/// Inspect a domain's virtual battery hardware attachment and active config.
pub(crate) fn battery_state_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
) -> LabResult<(bool, Option<BatteryConfig>)> {
    let (dom, class, _) = lookup_for_with_facts(inner, conn, name, Access::Read, 0)?;
    if class != DomainClass::Ours {
        return Ok((false, None));
    }
    let xml = dom
        .xml_desc(sys::VIR_DOMAIN_XML_INACTIVE)
        .or_else(|_| dom.xml_desc(0))
        .map_err(|e| from_virt(&e, &format!("read the definition of '{name}'")))?;
    let attached = extract_battery_port(&xml).is_some();
    let live = inner.battery.current_config(name);
    Ok((attached, live))
}

/// Ensure a domain's virtual battery UART listener and `battery-ssdt.aml` are ready before
/// `virDomainCreate`, rewriting `<qemu:commandline>` if the port or QEMU reconnect flag changed.
pub(crate) fn ensure_battery_for_start(
    inner: &Inner,
    conn: &Connect,
    dom: virt::domain::Domain,
    name: &str,
) -> LabResult<virt::domain::Domain> {
    let Ok(xml) = dom.xml_desc(sys::VIR_DOMAIN_XML_INACTIVE | sys::VIR_DOMAIN_XML_SECURE) else {
        return Ok(dom);
    };
    let Some(existing_port) = extract_battery_port(&xml) else {
        return Ok(dom);
    };
    let cfg = inner
        .battery
        .current_config(name)
        .unwrap_or_else(BatteryConfig::default_enabled);
    let acpi_port = inner
        .battery
        .ensure_running(name, existing_port, cfg.clone())?;

    let mdir = inner.machine_dir(name);
    let ssdt_path = acpi::write_ssdt_file(&mdir, &cfg)?;
    let attachment = BatteryAttachment {
        acpi_port,
        ssdt_path,
        reconnect_ms: qemu_uses_reconnect_ms(conn),
    };
    let expected = qemu_args(&attachment);
    if !domain_has_exact_battery_args(&xml, &expected) {
        let next_xml = attach_battery_xml(&xml, &attachment)?;
        let updated = conn.define_domain_xml(&next_xml).map_err(|e| {
            from_virt(
                &e,
                &format!("update virtual battery hardware arguments on '{name}'"),
            )
        })?;
        return Ok(updated);
    }
    Ok(dom)
}

/// Apply `config` to domain `name` (`DomainClass::Ours` only).
///
/// * If running and virtual battery hardware is already attached: updates charge, AC state,
///   health, cycle count, and identity live via the loopback UART + `BTZN` `Notify`!
/// * If running and attaching/detaching hardware is requested: returns an actionable conflict
///   asking the caller to stop the machine once (ISA devices and ACPI tables are not hot-pluggable).
/// * If stopped: attaches or detaches `<qemu:commandline>`, writes/removes `battery-ssdt.aml`,
///   and starts/stops the loopback listener accordingly.
pub(crate) fn apply_battery_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
    config: &BatteryConfig,
) -> LabResult<bool> {
    let (dom, class, _) = lookup_for_with_facts(inner, conn, name, Access::Destroy, 0)?;
    if class != DomainClass::Ours {
        return Err(LabError::forbidden(
            "virtual battery emulation can only be changed on machines created by Testlab",
            None,
        ));
    }
    let running = is_active(&dom, name)?;
    let inactive_xml = dom
        .xml_desc(sys::VIR_DOMAIN_XML_INACTIVE | sys::VIR_DOMAIN_XML_SECURE)
        .map_err(|e| from_virt(&e, &format!("read the definition of '{name}'")))?;
    let existing_port = extract_battery_port(&inactive_xml);
    let already_attached = existing_port.is_some();
    let mdir = inner.machine_dir(name);

    if !config.enabled {
        if running && already_attached {
            return Err(LabError::conflict(
                format!("stop '{name}' before disabling virtual battery hardware"),
                Some("Virtual battery hardware cannot be hot-unplugged from a running VM."),
            ));
        }
        if already_attached {
            let next_xml = detach_battery_xml(&inactive_xml)?;
            conn.define_domain_xml(&next_xml).map_err(|e| {
                from_virt(
                    &e,
                    &format!("remove virtual battery hardware from '{name}'"),
                )
            })?;
        }
        acpi::remove_ssdt_file(&mdir);
        inner.battery.stop(name);
        return Ok(false);
    }

    let reconnect_ms = qemu_uses_reconnect_ms(conn);
    if already_attached {
        let existing_port = existing_port.unwrap_or(0);
        if running {
            let _ = inner
                .battery
                .ensure_running_exact(name, existing_port, config.clone())?;
            return Ok(true);
        }
        // Stopped VM with battery hardware already attached: store config and refresh SSDT
        // without keeping a loopback TCP listener open while powered off.
        inner.battery.set_stopped_config(name, config.clone());
        let ssdt_path = acpi::write_ssdt_file(&mdir, config)?;
        let attachment = BatteryAttachment {
            acpi_port: existing_port,
            ssdt_path,
            reconnect_ms,
        };
        let expected = qemu_args(&attachment);
        if !domain_has_exact_battery_args(&inactive_xml, &expected) {
            let next_xml = attach_battery_xml(&inactive_xml, &attachment)?;
            conn.define_domain_xml(&next_xml).map_err(|e| {
                from_virt(&e, &format!("update virtual battery hardware on '{name}'"))
            })?;
        }
        return Ok(true);
    }

    if running {
        return Err(LabError::conflict(
            format!("stop '{name}' once to attach virtual battery hardware"),
            Some(
                "Once attached, charge level, AC status, and battery health can be changed live while the VM runs.",
            ),
        ));
    }

    let acpi_port = server::BatteryAcpiManager::allocate_ephemeral_port()?;
    let ssdt_path = acpi::write_ssdt_file(&mdir, config)?;
    let attachment = BatteryAttachment {
        acpi_port,
        ssdt_path,
        reconnect_ms,
    };
    let next_xml = attach_battery_xml(&inactive_xml, &attachment)?;
    if let Err(e) = conn.define_domain_xml(&next_xml) {
        acpi::remove_ssdt_file(&mdir);
        inner.battery.stop(name);
        return Err(from_virt(
            &e,
            &format!("attach virtual battery hardware to '{name}'"),
        ));
    }
    inner.battery.set_stopped_config(name, config.clone());
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thermal::{self, ThermalBmcAttachment};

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
        assert_eq!(extract_battery_port(SAMPLE_XML), None);

        let legacy = BatteryAttachment {
            acpi_port: 45123,
            ssdt_path: PathBuf::from("/var/lib/testlab/machines/tl-demo/battery-ssdt.aml"),
            reconnect_ms: false,
        };
        let attached = attach_battery_xml(SAMPLE_XML, &legacy).unwrap();
        assert!(attached.contains(QEMU_NS));
        assert_eq!(extract_battery_port(&attached), Some(45123));
        assert!(attached.contains("id=tlbat0,host=127.0.0.1,port=45123,reconnect=1"));
        assert!(attached.contains("isa-serial,index=2,iobase=0x02d0,irq=0,chardev=tlbat0"));
        assert!(attached.contains("file=/var/lib/testlab/machines/tl-demo/battery-ssdt.aml"));
        assert_eq!(attached.matches("<qemu:commandline>").count(), 1);

        let modern = BatteryAttachment {
            acpi_port: 45999,
            ssdt_path: PathBuf::from("/var/lib/testlab/machines/tl-demo/battery-ssdt.aml"),
            reconnect_ms: true,
        };
        let replaced = attach_battery_xml(&attached, &modern).unwrap();
        assert_eq!(extract_battery_port(&replaced), Some(45999));
        assert!(replaced.contains("port=45999,reconnect-ms=1000"));
        assert!(!replaced.contains("reconnect=1"));
        assert_eq!(replaced.matches("isa-serial").count(), 1);
        assert_eq!(replaced.matches("-acpitable").count(), 1);
        assert_eq!(replaced.matches("<qemu:commandline>").count(), 1);
        assert!(domain_has_exact_battery_args(
            &replaced,
            &qemu_args(&modern)
        ));

        let detached = detach_battery_xml(&replaced).unwrap();
        assert_eq!(extract_battery_port(&detached), None);
        assert!(!detached.contains("tlbat0"));
        assert!(!detached.contains("battery-ssdt.aml"));
        assert!(!detached.contains("<qemu:commandline>"));
    }

    #[test]
    fn battery_and_thermal_coexist_in_single_qemu_commandline_and_detach_independently() {
        let thm = ThermalBmcAttachment {
            bmc_port: 41001,
            acpi_port: 41002,
            ssdt_path: PathBuf::from("/m/tl-both/thermal-ssdt.aml"),
            reconnect_ms: true,
        };
        let bat = BatteryAttachment {
            acpi_port: 41003,
            ssdt_path: PathBuf::from("/m/tl-both/battery-ssdt.aml"),
            reconnect_ms: true,
        };

        // Attach thermal first, then battery -> strictly ONE <qemu:commandline>.
        let with_thm = thermal::attach_bmc_xml(SAMPLE_XML, &thm).unwrap();
        let with_both = attach_battery_xml(&with_thm, &bat).unwrap();
        assert_eq!(with_both.matches("<qemu:commandline>").count(), 1);
        assert_eq!(with_both.matches("</qemu:commandline>").count(), 1);
        assert_eq!(thermal::extract_bmc_port(&with_both), Some(41001));
        assert_eq!(thermal::extract_acpi_port(&with_both), Some(41002));
        assert_eq!(extract_battery_port(&with_both), Some(41003));
        assert!(with_both.contains("thermal-ssdt.aml"));
        assert!(with_both.contains("battery-ssdt.aml"));
        Document::parse(&with_both).expect("valid XML");

        // Detach battery -> thermal stays intact.
        let only_thm = detach_battery_xml(&with_both).unwrap();
        assert_eq!(only_thm.matches("<qemu:commandline>").count(), 1);
        assert_eq!(thermal::extract_bmc_port(&only_thm), Some(41001));
        assert_eq!(thermal::extract_acpi_port(&only_thm), Some(41002));
        assert_eq!(extract_battery_port(&only_thm), None);
        assert!(only_thm.contains("thermal-ssdt.aml"));
        assert!(!only_thm.contains("battery-ssdt.aml"));

        // Attach battery first, then thermal, then detach thermal -> battery stays intact.
        let with_bat = attach_battery_xml(SAMPLE_XML, &bat).unwrap();
        let with_both_rev = thermal::attach_bmc_xml(&with_bat, &thm).unwrap();
        assert_eq!(with_both_rev.matches("<qemu:commandline>").count(), 1);
        let only_bat = thermal::detach_bmc_xml(&with_both_rev).unwrap();
        assert_eq!(only_bat.matches("<qemu:commandline>").count(), 1);
        assert_eq!(thermal::extract_bmc_port(&only_bat), None);
        assert_eq!(thermal::extract_acpi_port(&only_bat), None);
        assert_eq!(extract_battery_port(&only_bat), Some(41003));
        assert!(!only_bat.contains("thermal-ssdt.aml"));
        assert!(only_bat.contains("battery-ssdt.aml"));
    }

    #[test]
    fn detach_preserves_unrelated_qemu_args() {
        let xml = format!(
            "<domain type='kvm' xmlns:qemu='{QEMU_NS}'>\n  <name>tl-x</name>\n  <qemu:commandline>\n    <qemu:arg value='-cpu'/>\n    <qemu:arg value='host'/>\n  </qemu:commandline>\n</domain>\n"
        );
        let attached = attach_battery_xml(
            &xml,
            &BatteryAttachment {
                acpi_port: 41236,
                ssdt_path: PathBuf::from("/tmp/tl-x/battery-ssdt.aml"),
                reconnect_ms: true,
            },
        )
        .unwrap();
        assert_eq!(attached.matches("<qemu:commandline>").count(), 1);
        assert_eq!(extract_battery_port(&attached), Some(41236));
        assert!(attached.contains("value='-cpu'"));
        assert!(
            attached.contains("\n    <qemu:arg value='-chardev'/>\n"),
            "appended args must keep 4-space indentation:\n{attached}"
        );
        assert!(
            attached.contains("\n  </qemu:commandline>\n"),
            "closing tag must keep 2-space indentation:\n{attached}"
        );

        let detached = detach_battery_xml(&attached).unwrap();
        assert_eq!(extract_battery_port(&detached), None);
        assert!(detached.contains("value='-cpu'"));
        assert!(detached.contains("value='host'"));
    }
}
