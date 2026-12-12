//! Network conditions on libvirt (see ADR-0005).
//!
//! * **Offline**: the interface's link state (`<link state='down'/>`), changed with
//!   `virDomainUpdateDeviceFlags` on the live domain and its persistent definition. The guest
//!   sees the cable unplugged; the console (VNC) and the guest agent (virtio-serial) keep
//!   working. libvirtd does it: labd needs no privilege.
//! * **Isolated**: the libvirt network filter [`ISOLATED_FILTER`] on the interface
//!   (`<filterref>` with one `PEERS` parameter per MAC address of the machine's group).
//!   Its rules are layer-2 only (ebtables, applied by libvirtd): ARP, DHCP with the
//!   network's own server, and frames to or from a peer's MAC get through; everything else
//!   is dropped, so the machine reaches its group's machines but not the gateway (no
//!   internet, no LAN, no host services, no DNS). iptables (Docker's FORWARD/DOCKER-USER
//!   rules) is not touched. libvirt re-instantiates the filter when the parameters change on
//!   a running domain.
//! * **Slow**: `tc` on the host side of the NIC (the tap, `vnetN`): `netem` (latency,
//!   jitter, loss) as the root qdisc with a `tbf` child (bandwidth to the machine), and an
//!   ingress `police` filter (bandwidth from the machine). Needs `CAP_NET_ADMIN`
//!   (deploy/labd.service). The tap name comes from the live definition of the domain
//!   itself (never from user input), so only that domain's tap is touched.
//!
//! Only domains this labd created ([`DomainClass::Ours`](crate::guard::DomainClass)) are
//! changed; imported and other instances' domains are refused.

use std::process::Command;

use lab_core::{LabError, LabResult, NetShaping};
use roxmltree::Document;
use virt::connect::Connect;
use virt::sys;

use crate::connection::{Inner, is_active, lookup_for_with_facts};
use crate::error::from_virt;
use crate::guard::{Access, DomainClass};

/// The libvirt network filter for isolated machines. Versioned: a change to the rules gets a
/// new name, so labds of different versions on one host never fight over its definition.
pub const ISOLATED_FILTER: &str = "testlab-isolated-v1";
/// Prefix of every filter Testlab defines (and the only filterrefs it removes).
pub const FILTER_PREFIX: &str = "testlab-";
/// Parameter of [`ISOLATED_FILTER`]: the group's MAC addresses (a list).
pub const PEERS_PARAM: &str = "PEERS";

/// The definition of [`ISOLATED_FILTER`].
pub fn isolated_filter_xml() -> String {
    format!(
        "<filter name='{ISOLATED_FILTER}' chain='root'>
  <!-- Testlab: isolated machines reach their group's MACs only. Defined by labd. -->
  <rule action='accept' direction='inout' priority='100'>
    <mac protocolid='arp'/>
  </rule>
  <rule action='accept' direction='out' priority='110'>
    <ip protocol='udp' srcportstart='68' dstportstart='67'/>
  </rule>
  <rule action='accept' direction='in' priority='110'>
    <ip protocol='udp' srcportstart='67' dstportstart='68'/>
  </rule>
  <rule action='accept' direction='out' priority='200'>
    <mac dstmacaddr='${PEERS_PARAM}'/>
  </rule>
  <rule action='accept' direction='in' priority='200'>
    <mac srcmacaddr='${PEERS_PARAM}'/>
  </rule>
  <rule action='drop' direction='inout' priority='1000'>
    <mac/>
  </rule>
</filter>"
    )
}

/// One network card of a domain, from its XML.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NicFacts {
    pub mac: Option<String>,
    /// `<target dev=…>`: only in the live definition.
    pub tap: Option<String>,
    /// The filter it already has, if any.
    pub filter: Option<String>,
    /// The `<interface>` element as written in the definition.
    pub xml: String,
}

fn xml_err(e: &roxmltree::Error) -> LabError {
    LabError::backend(format!("could not parse libvirt XML: {e}"), None)
}

/// The domain's `<interface>` elements, in order.
pub fn nics(domain_xml: &str) -> LabResult<Vec<NicFacts>> {
    let doc = Document::parse(domain_xml).map_err(|e| xml_err(&e))?;
    let Some(devices) = doc
        .root_element()
        .children()
        .find(|n| n.is_element() && n.has_tag_name("devices"))
    else {
        return Ok(vec![]);
    };
    Ok(devices
        .children()
        .filter(|n| n.is_element() && n.has_tag_name("interface"))
        .map(|n| {
            let attr = |tag: &str, a: &str| {
                n.children()
                    .find(|c| c.is_element() && c.has_tag_name(tag))
                    .and_then(|c| c.attribute(a))
                    .map(str::to_owned)
            };
            NicFacts {
                mac: attr("mac", "address").map(|m| m.to_ascii_lowercase()),
                tap: attr("target", "dev"),
                filter: attr("filterref", "filter"),
                xml: domain_xml[n.range()].to_owned(),
            }
        })
        .collect())
}

/// A MAC address as libvirt writes it: six lower-case hex pairs.
pub fn valid_mac(m: &str) -> bool {
    let parts: Vec<&str> = m.split(':').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// A host network device name `tc` may be pointed at: what libvirt names taps (`vnet12`,
/// `macvtap0`, a custom `<target dev>`), no option-like or path-like names.
pub fn valid_tap(dev: &str) -> bool {
    !dev.is_empty()
        && dev.len() <= 15
        && !dev.starts_with(['-', '.'])
        && dev
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && dev != "lo"
}

/// `interface` with its `<link>` set to `link_up` and its Testlab filter set to `peers`
/// (None = no Testlab filter). Everything else in the element is kept as it was. Refuses
/// to replace a filter Testlab didn't put there.
pub fn rewrite_interface(
    interface_xml: &str,
    link_up: bool,
    peers: Option<&[String]>,
) -> LabResult<String> {
    let doc = Document::parse(interface_xml).map_err(|e| xml_err(&e))?;
    let root = doc.root_element();
    if !root.has_tag_name("interface") {
        return Err(LabError::backend("not an <interface> element", None));
    }
    let mut cut: Vec<std::ops::Range<usize>> = Vec::new();
    for c in root.children().filter(roxmltree::Node::is_element) {
        if c.has_tag_name("link") {
            cut.push(c.range());
        } else if c.has_tag_name("filterref") {
            let name = c.attribute("filter").unwrap_or_default();
            if name.starts_with(FILTER_PREFIX) {
                cut.push(c.range());
            } else if peers.is_some() {
                return Err(LabError::conflict(
                    format!("This machine's network card already has the filter '{name}'"),
                    Some("Remove it on the host (virsh edit), then try again."),
                ));
            }
        }
    }
    // Drop the removed elements (with the whitespace before them), keep the rest verbatim.
    let mut out = String::with_capacity(interface_xml.len() + 256);
    let mut pos = 0;
    for r in &cut {
        let start = interface_xml[..r.start].trim_end().len();
        out.push_str(&interface_xml[pos..start]);
        pos = r.end;
    }
    out.push_str(&interface_xml[pos..]);
    let close = out
        .rfind("</interface>")
        .ok_or_else(|| LabError::backend("an <interface> element without children", None))?;
    let body = out[..close].trim_end().to_owned();
    let mut add = format!(
        "\n  <link state='{}'/>",
        if link_up { "up" } else { "down" }
    );
    if let Some(peers) = peers {
        let _ = std::fmt::Write::write_fmt(
            &mut add,
            format_args!("\n  <filterref filter='{ISOLATED_FILTER}'>"),
        );
        for p in peers {
            if !valid_mac(p) {
                return Err(LabError::backend(
                    format!("'{p}' isn't a MAC address"),
                    None,
                ));
            }
            let _ = std::fmt::Write::write_fmt(
                &mut add,
                format_args!(
                    "\n    <parameter name='{PEERS_PARAM}' value='{}'/>",
                    p.to_ascii_lowercase()
                ),
            );
        }
        add.push_str("\n  </filterref>");
    }
    Ok(format!("{body}{add}\n</interface>"))
}

/// One `tc` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TcCmd {
    pub args: Vec<String>,
    /// Clearing what may not be there: an error is expected and ignored.
    pub may_fail: bool,
}

fn tc(args: &[&str], may_fail: bool) -> TcCmd {
    TcCmd {
        args: args.iter().map(std::string::ToString::to_string).collect(),
        may_fail,
    }
}

/// Bytes a token bucket for `rate_kbit` may send at once: `ms` milliseconds of traffic,
/// at least `min` bytes (a few full-size packets).
fn burst_bytes(rate_kbit: u32, ms: u64, min: u64) -> u64 {
    (u64::from(rate_kbit) * 1000 / 8 * ms / 1000).max(min)
}

fn fmt_loss(p: f32) -> String {
    let r = (p * 10.0).round() / 10.0;
    if r.fract() == 0.0 {
        format!("{r:.0}%")
    } else {
        format!("{r:.1}%")
    }
}

/// The `tc` calls that make `dev` behave as `shaping` says (None = as normal): first clear
/// what Testlab may have set before (root and ingress qdiscs), then add the new ones.
pub fn tc_commands(dev: &str, shaping: Option<&NetShaping>) -> LabResult<Vec<TcCmd>> {
    if !valid_tap(dev) {
        return Err(LabError::backend(
            format!("refusing to change the network device '{dev}'"),
            None,
        ));
    }
    let mut cmds = vec![
        tc(&["qdisc", "del", "dev", dev, "root"], true),
        tc(&["qdisc", "del", "dev", dev, "ingress"], true),
    ];
    let Some(s) = shaping else {
        return Ok(cmds);
    };
    let s = s.validated()?;
    let mut netem: Vec<String> = [
        "qdisc", "add", "dev", dev, "root", "handle", "1:", "netem", "limit", "10000",
    ]
    .iter()
    .map(std::string::ToString::to_string)
    .collect();
    if s.delay_ms > 0 {
        netem.push("delay".into());
        netem.push(format!("{}ms", s.delay_ms));
        if s.jitter_ms > 0 {
            netem.push(format!("{}ms", s.jitter_ms));
        }
    }
    if s.loss_pct > 0.0 {
        netem.push("loss".into());
        netem.push(fmt_loss(s.loss_pct));
    }
    cmds.push(TcCmd {
        args: netem,
        may_fail: false,
    });
    if let Some(rate) = s.rate_kbit {
        let rate_s = format!("{rate}kbit");
        let tbf_burst = burst_bytes(rate, 20, 3200).to_string();
        let police_burst = burst_bytes(rate, 100, 16384).to_string();
        cmds.push(tc(
            &[
                "qdisc", "add", "dev", dev, "parent", "1:1", "handle", "10:", "tbf", "rate",
                &rate_s, "burst", &tbf_burst, "latency", "400ms",
            ],
            false,
        ));
        cmds.push(tc(
            &["qdisc", "add", "dev", dev, "handle", "ffff:", "ingress"],
            false,
        ));
        cmds.push(tc(
            &[
                "filter",
                "add",
                "dev",
                dev,
                "parent",
                "ffff:",
                "protocol",
                "all",
                "prio",
                "1",
                "matchall",
                "action",
                "police",
                "rate",
                &rate_s,
                "burst",
                &police_burst,
                "conform-exceed",
                "drop",
            ],
            false,
        ));
    }
    Ok(cmds)
}

/// The hint for a `tc` that isn't allowed to change the device.
pub const TC_PERMISSION_HINT: &str = "labd needs the CAP_NET_ADMIN capability for slow networks: \
     apply the current deploy/labd.service (re-run sudo deploy/install.sh), or ask an admin.";

/// Run `cmds` with `program` (+ `prefix` arguments), in order. Stops at the first failure
/// that isn't allowed to fail.
pub fn run_tc(program: &[String], cmds: &[TcCmd]) -> LabResult<()> {
    let (bin, prefix) = program
        .split_first()
        .ok_or_else(|| LabError::backend("no tc command is configured", None))?;
    for c in cmds {
        let out = Command::new(bin)
            .args(prefix)
            .args(&c.args)
            .output()
            .map_err(|e| {
                LabError::backend(
                    format!("couldn't run {bin}: {e}"),
                    Some("Install iproute2 (it provides tc) on the host."),
                )
            })?;
        if out.status.success() || c.may_fail {
            continue;
        }
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        tracing::warn!(args = ?c.args, %err, "tc failed");
        if err.contains("Operation not permitted") || err.contains("permission") {
            return Err(LabError::backend(
                "the host didn't allow changing the machine's network speed",
                Some(TC_PERMISSION_HINT),
            ));
        }
        return Err(LabError::backend(
            format!("tc {} failed: {err}", c.args.join(" ")),
            None,
        ));
    }
    Ok(())
}

/// `tc qdisc show dev <dev>` (reading needs no privilege).
pub fn show_qdiscs(program: &[String], dev: &str) -> LabResult<String> {
    if !valid_tap(dev) {
        return Err(LabError::backend(format!("bad device '{dev}'"), None));
    }
    let (bin, prefix) = program
        .split_first()
        .ok_or_else(|| LabError::backend("no tc command is configured", None))?;
    let out = Command::new(bin)
        .args(prefix)
        .args(["qdisc", "show", "dev", dev])
        .output()
        .map_err(|e| LabError::backend(format!("couldn't run {bin}: {e}"), None))?;
    if !out.status.success() {
        return Err(LabError::backend(
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            None,
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Does `tc qdisc show` output have anything [`tc_commands`] sets?
pub fn has_shaping(qdiscs: &str) -> bool {
    qdiscs
        .split_whitespace()
        .any(|w| matches!(w, "netem" | "tbf" | "ingress"))
}

// --------------------------------------------------------------- libvirt ---

/// Define [`ISOLATED_FILTER`] unless libvirt already has an equivalent definition.
fn ensure_isolated_filter(conn: &Connect) -> LabResult<()> {
    let want = isolated_filter_xml();
    let existing = conn
        .list_all_nw_filters(0)
        .map_err(|e| from_virt(&e, "list the network filters"))?
        .into_iter()
        .find(|f| f.name().ok().as_deref() == Some(ISOLATED_FILTER));
    if let Some(f) = existing {
        // Same rules (libvirt adds a <uuid> and reformats): nothing to do.
        let have = f.xml_desc(0).unwrap_or_default();
        let norm = |x: &str| -> String {
            x.lines()
                .map(str::trim)
                .filter(|l| !l.starts_with("<uuid>") && !l.starts_with("<!--"))
                .collect::<Vec<_>>()
                .join("")
                .replace('"', "'")
        };
        if norm(&have) == norm(&want) {
            return Ok(());
        }
    }
    let c = std::ffi::CString::new(want)
        .map_err(|_| LabError::backend("the network filter has a NUL byte", None))?;
    #[expect(
        unsafe_code,
        reason = "virt 0.5 does not wrap virNWFilterDefineXML; FFI call required"
    )]
    // SAFETY: the connection pointer is valid for this call; libvirt copies the XML. The
    // returned filter object is freed right away (dropping the wrapper unrefs it).
    let ptr = unsafe { sys::virNWFilterDefineXML(conn.as_ptr(), c.as_ptr()) };
    if ptr.is_null() {
        let e = virt::error::Error::last_error();
        return Err(LabError::backend(
            format!(
                "couldn't define the network filter {ISOLATED_FILTER}: {}",
                e.message()
            ),
            Some("Isolated machines need libvirt's network filter driver (nwfilter) on the host."),
        ));
    }
    #[expect(
        unsafe_code,
        reason = "transfers ownership of non-null virNWFilterPtr returned by libvirt for RAII drop"
    )]
    // SAFETY: `ptr` is a new reference returned by libvirt; the wrapper frees it on drop.
    drop(unsafe { virt::nwfilter::NWFilter::from_ptr(ptr) });
    Ok(())
}

/// Apply `plan` (link state, isolation filter, and host-side `tc` shaping) to a domain
/// owned by this instance. See [`lab_core::NetworkProvider::apply_network`].
pub(crate) fn apply_network_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
    plan: &lab_core::NetworkPlan,
) -> LabResult<lab_core::NicInfo> {
    let (dom, class, _) = lookup_for_with_facts(inner, conn, name, Access::Use, 0)?;
    if class != DomainClass::Ours {
        return Err(LabError::forbidden(
            format!("'{name}' wasn't created by this Testlab, so its network is left alone"),
            None,
        ));
    }
    let read = |flags| {
        dom.xml_desc(flags)
            .map_err(|e| from_virt(&e, &format!("read the definition of '{name}'")))
    };
    let inactive = read(sys::VIR_DOMAIN_XML_INACTIVE)?;
    let active = is_active(&dom, name)?;
    let config_nic = nics(&inactive)?
        .into_iter()
        .next()
        .ok_or_else(|| LabError::invalid(format!("'{name}' has no network card"), None))?;
    if plan.isolate_peers.is_some() {
        ensure_isolated_filter(conn)?;
    }
    let peers = plan.isolate_peers.as_deref();
    let update = |xml: &str, flags: u32, what: &str| {
        dom.update_device_flags(xml, flags)
            .map_err(|e| from_virt(&e, &format!("change the network of '{name}' ({what})")))
    };
    // Update the persistent definition first so the next boot inherits it, then the live VM.
    let new_config = rewrite_interface(&config_nic.xml, plan.link_up, peers)?;
    if new_config != config_nic.xml {
        update(&new_config, sys::VIR_DOMAIN_AFFECT_CONFIG, "definition")?;
    }
    let mut info = lab_core::NicInfo {
        mac: config_nic.mac,
        tap: None,
    };
    if !active {
        return Ok(info);
    }
    let live = nics(&read(0)?)?
        .into_iter()
        .next()
        .ok_or_else(|| LabError::invalid(format!("'{name}' has no network card"), None))?;
    let new_live = rewrite_interface(&live.xml, plan.link_up, peers)?;
    if new_live != live.xml {
        update(&new_live, sys::VIR_DOMAIN_AFFECT_LIVE, "running machine")?;
    }
    info.mac = live.mac.clone().or(info.mac);
    if let Some(tap) = live.tap {
        // When clearing shaping, skip running `tc` if the tap has no shaping qdiscs
        // (a fresh tap after boot has none, and reading qdiscs needs no privilege).
        let clear_needed = plan.shaping.is_some()
            || show_qdiscs(&inner.cfg.tc_command, &tap).map_or(true, |q| has_shaping(&q));
        if clear_needed {
            let cmds = tc_commands(&tap, plan.shaping.as_ref())?;
            run_tc(&inner.cfg.tc_command, &cmds)?;
        }
        info.tap = Some(tap);
    } else if plan.shaping.is_some() {
        return Err(LabError::backend(
            format!("'{name}' has no host network device to slow down"),
            None,
        ));
    }
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE: &str = "<domain type='kvm' id='3'><name>tl-a</name><devices>
    <disk type='file'/>
    <interface type='network'>
      <mac address='52:54:00:AB:cd:01'/>
      <source network='default' portid='3d8a' bridge='virbr0'/>
      <target dev='vnet7'/>
      <model type='virtio'/>
      <link state='up'/>
      <alias name='net0'/>
      <address type='pci' domain='0x0000' bus='0x01' slot='0x00' function='0x0'/>
    </interface>
  </devices></domain>";

    fn args(c: &TcCmd) -> String {
        c.args.join(" ")
    }

    #[test]
    fn nics_reads_mac_tap_and_the_element() {
        let n = nics(LIVE).unwrap();
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].mac.as_deref(), Some("52:54:00:ab:cd:01"));
        assert_eq!(n[0].tap.as_deref(), Some("vnet7"));
        assert_eq!(n[0].filter, None);
        assert!(n[0].xml.starts_with("<interface type='network'>"));
        assert!(n[0].xml.ends_with("</interface>"));
        assert!(nics("<domain><name>x</name></domain>").unwrap().is_empty());
    }

    #[test]
    fn rewrite_sets_link_and_filter_and_keeps_the_rest() {
        let xml = &nics(LIVE).unwrap()[0].xml;
        let down = rewrite_interface(xml, false, None).unwrap();
        assert!(down.contains("<link state='down'/>"), "{down}");
        assert_eq!(down.matches("<link").count(), 1);
        for keep in [
            "portid='3d8a'",
            "<target dev='vnet7'/>",
            "<alias name='net0'/>",
            "slot='0x00'",
        ] {
            assert!(down.contains(keep), "{keep} missing: {down}");
        }
        roxmltree::Document::parse(&down).unwrap();

        let peers = vec![
            "52:54:00:ab:cd:01".to_owned(),
            "52:54:00:00:00:02".to_owned(),
        ];
        let iso = rewrite_interface(&down, true, Some(&peers)).unwrap();
        assert!(iso.contains("<link state='up'/>"));
        assert!(iso.contains(&format!("<filterref filter='{ISOLATED_FILTER}'>")));
        assert_eq!(iso.matches("name='PEERS'").count(), 2);
        let doc = roxmltree::Document::parse(&iso).unwrap();
        assert_eq!(doc.root_element().tag_name().name(), "interface");

        // Back to normal: our filter goes, the link comes up, nothing piles up.
        let normal = rewrite_interface(&iso, true, None).unwrap();
        assert!(!normal.contains("filterref"), "{normal}");
        assert_eq!(normal.matches("<link").count(), 1);
        assert_eq!(
            rewrite_interface(&normal, true, None).unwrap(),
            normal,
            "idempotent"
        );
    }

    #[test]
    fn rewrite_keeps_and_refuses_to_replace_foreign_filters() {
        let xml = "<interface type='network'><mac address='52:54:00:00:00:01'/>\
                   <filterref filter='clean-traffic'/></interface>";
        let r = rewrite_interface(xml, false, None).unwrap();
        assert!(r.contains("clean-traffic"));
        let e = rewrite_interface(xml, true, Some(&["52:54:00:00:00:01".into()])).unwrap_err();
        assert!(e.to_string().contains("clean-traffic"), "{e}");
        // A peer that isn't a MAC address can't be injected into the XML.
        let e = rewrite_interface(
            xml.replace("<filterref filter='clean-traffic'/>", "")
                .as_str(),
            true,
            Some(&["x'/><evil".into()]),
        );
        assert!(e.is_err());
    }

    #[test]
    fn filter_is_layer_two_and_drops_the_rest() {
        let x = isolated_filter_xml();
        let doc = roxmltree::Document::parse(&x).unwrap();
        let rules: Vec<_> = doc
            .root_element()
            .children()
            .filter(|n| n.has_tag_name("rule"))
            .collect();
        // Only mac/ip (ebtables) matches: no tcp/udp/all elements, which would be iptables.
        for r in &rules {
            for m in r.children().filter(roxmltree::Node::is_element) {
                assert!(
                    ["mac", "ip"].contains(&m.tag_name().name()),
                    "{}",
                    m.tag_name().name()
                );
            }
        }
        let last = rules.last().unwrap();
        assert_eq!(last.attribute("action"), Some("drop"));
        let prio = |r: &roxmltree::Node| r.attribute("priority").unwrap().parse::<i32>().unwrap();
        assert!(rules.iter().all(|r| prio(r) <= prio(last)));
        assert!(x.contains("dstmacaddr='$PEERS'") && x.contains("srcmacaddr='$PEERS'"));
    }

    #[test]
    fn names() {
        assert!(valid_tap("vnet12") && valid_tap("macvtap0") && valid_tap("tl-tap.1"));
        for bad in ["", "-x", "lo", "vnet0; rm", "a/b", ".x", "abcdefghijklmnop"] {
            assert!(!valid_tap(bad), "{bad}");
        }
        assert!(valid_mac("52:54:00:ab:CD:01"));
        assert!(!valid_mac("52:54:00:ab:cd") && !valid_mac("zz:54:00:ab:cd:01"));
    }

    #[test]
    fn shaping_is_recognised() {
        assert!(!has_shaping(
            "qdisc fq_codel 0: root refcnt 2 limit 10240p\n"
        ));
        assert!(!has_shaping("qdisc noqueue 0: root refcnt 2\n"));
        assert!(has_shaping(
            "qdisc netem 1: root refcnt 2 limit 10000 delay 300ms\n"
        ));
        assert!(has_shaping(
            "qdisc ingress ffff: parent ffff:fff1 ----------------\n"
        ));
    }

    #[test]
    fn tc_normal_only_clears() {
        let c = tc_commands("vnet3", None).unwrap();
        assert_eq!(
            c.iter().map(args).collect::<Vec<_>>(),
            ["qdisc del dev vnet3 root", "qdisc del dev vnet3 ingress"]
        );
        assert!(c.iter().all(|c| c.may_fail));
    }

    #[test]
    fn tc_slow_wan() {
        let s = lab_core::network::preset("slow_wan").unwrap().shaping;
        let c = tc_commands("vnet3", Some(&s)).unwrap();
        let a: Vec<String> = c.iter().map(args).collect();
        assert_eq!(
            a,
            [
                "qdisc del dev vnet3 root",
                "qdisc del dev vnet3 ingress",
                "qdisc add dev vnet3 root handle 1: netem limit 10000 delay 300ms 20ms",
                "qdisc add dev vnet3 parent 1:1 handle 10: tbf rate 2000kbit burst 5000 latency 400ms",
                "qdisc add dev vnet3 handle ffff: ingress",
                "filter add dev vnet3 parent ffff: protocol all prio 1 matchall action police rate 2000kbit burst 25000 conform-exceed drop",
            ]
        );
        assert!(c[2..].iter().all(|c| !c.may_fail));
    }

    #[test]
    fn tc_loss_only_and_small_rates() {
        let s = NetShaping {
            delay_ms: 0,
            jitter_ms: 0,
            loss_pct: 0.5,
            rate_kbit: Some(64),
        };
        let a: Vec<String> = tc_commands("vnet9", Some(&s))
            .unwrap()
            .iter()
            .map(args)
            .collect();
        assert_eq!(
            a[2],
            "qdisc add dev vnet9 root handle 1: netem limit 10000 loss 0.5%"
        );
        // Bursts never go below a few packets.
        assert!(a[3].contains("burst 3200 "), "{}", a[3]);
        assert!(a[5].contains("burst 16384 "), "{}", a[5]);
        let lossy = lab_core::network::preset("lossy").unwrap().shaping;
        let a: Vec<String> = tc_commands("vnet9", Some(&lossy))
            .unwrap()
            .iter()
            .map(args)
            .collect();
        assert_eq!(a.len(), 3, "no rate: no tbf/police: {a:?}");
        assert!(a[2].ends_with("delay 40ms 10ms loss 5%"), "{}", a[2]);
    }

    #[test]
    fn tc_refuses_bad_devices_and_out_of_bounds_values() {
        assert!(tc_commands("-help", None).is_err());
        assert!(tc_commands("vnet1 root", None).is_err());
        let too_slow = NetShaping {
            delay_ms: 6000,
            jitter_ms: 0,
            loss_pct: 0.0,
            rate_kbit: None,
        };
        assert!(tc_commands("vnet1", Some(&too_slow)).is_err());
    }

    #[test]
    fn run_tc_reports_permission_problems_and_skips_expected_failures() {
        let sh = |script: &str| {
            vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                script.to_owned(),
                "tc".to_owned(),
            ]
        };
        // Clearing may fail.
        run_tc(&sh("exit 2"), &tc_commands("vnet1", None).unwrap()).unwrap();
        let s = lab_core::network::preset("lossy").unwrap().shaping;
        let cmds = tc_commands("vnet1", Some(&s)).unwrap();
        let e = run_tc(
            &sh("echo 'RTNETLINK answers: Operation not permitted' >&2; exit 2"),
            &cmds,
        )
        .unwrap_err();
        assert!(e.hint().unwrap().contains("CAP_NET_ADMIN"), "{e:?}");
        let e = run_tc(&sh("echo 'Error: nope' >&2; exit 1"), &cmds).unwrap_err();
        assert!(e.to_string().contains("nope"), "{e}");
        run_tc(&sh("exit 0"), &cmds).unwrap();
        assert!(run_tc(&[], &cmds).is_err());
    }
}
