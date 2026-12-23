//! Physical USB Wi-Fi adapter discovery and libvirt `<hostdev>` passthrough management.
//!
//! Linux KVM nodes discover attached physical USB Wi-Fi dongles (such as Realtek/MediaTek
//! 802.11 USB adapters) via `/sys/class/net/*` (`wireless`/`phy80211` backed by a USB port) and
//! `/sys/bus/usb/devices/<port>` (preserving adapters while their host driver is unbound for a
//! running VM, plus recognizing unbound/driver-blacklisted 802.11 USB dongles).
//!
//! Every adapter is identified by its stable physical USB port path (e.g. `"1-9"` or `"1-13.2"`)
//! paired with its `(vendor_id, product_id)` rather than ephemeral `devnum`, because USB resets
//! re-enumerate `devnum` and unplugging a dongle to insert a different USB device (such as a
//! security key or USB disk) into the same port must immediately evict the remembered port and
//! refuse passthrough.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use lab_core::wifi::{normalize_usb_hex_id, validate_usb_port_id};
use lab_core::{HostWifiAdapter, LabError, LabResult, MachineWifiAttachment};
use virt::connect::Connect;
use virt::sys;

use crate::connection::{
    Inner, class_of, has_managed_save, hibernated_conflict, is_active, lookup_for,
};
use crate::error::from_virt;
use crate::guard::{Access, DomainClass};

/// Key identifying a live attached USB device: `(vendor_id, product_id, bus, device)`.
pub(crate) type UsbAttachKey = (String, String, u16, u16);

/// Parsed `<hostdev mode='subsystem' type='usb'>` device entry from a libvirt domain XML.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UsbHostdevFact {
    pub(crate) vendor_id: Option<String>,
    pub(crate) product_id: Option<String>,
    pub(crate) bus: Option<u16>,
    pub(crate) device: Option<u16>,
    pub(crate) raw_xml: String,
}

impl UsbHostdevFact {
    fn matches_device(&self, vendor_id: &str, product_id: &str, bus: u16, device: u16) -> bool {
        self.vendor_id.as_deref() == Some(vendor_id)
            && self.product_id.as_deref() == Some(product_id)
            && self.bus == Some(bus)
            && self.device == Some(device)
    }

    fn matches_vid_pid(&self, vendor_id: &str, product_id: &str) -> bool {
        self.vendor_id.as_deref() == Some(vendor_id)
            && self.product_id.as_deref() == Some(product_id)
    }
}

/// Render a libvirt `<hostdev>` XML block for USB passthrough with both vendor/product validation
/// and explicit `(bus, device)` addressing to disambiguate identical dongles.
#[must_use]
pub fn render_usb_hostdev_xml(vendor_id: &str, product_id: &str, bus: u16, device: u16) -> String {
    format!(
        "<hostdev mode='subsystem' type='usb' managed='yes'>\n  <source>\n    <vendor id='0x{vendor_id}'/>\n    <product id='0x{product_id}'/>\n    <address bus='{bus}' device='{device}'/>\n  </source>\n</hostdev>"
    )
}

/// Parse all `<hostdev mode='subsystem' type='usb'>` elements inside `<devices>` of `xml`.
pub(crate) fn parse_usb_hostdevs(xml: &str) -> LabResult<Vec<UsbHostdevFact>> {
    let doc = roxmltree::Document::parse(xml)
        .map_err(|e| LabError::backend(format!("could not parse domain XML: {e}"), None))?;
    let Some(devices) = doc
        .root_element()
        .children()
        .find(|n| n.is_element() && n.has_tag_name("devices"))
    else {
        return Ok(Vec::new());
    };

    let mut out = Vec::new();
    for child in devices
        .children()
        .filter(|n| n.is_element() && n.has_tag_name("hostdev"))
    {
        if child.attribute("mode") != Some("subsystem") || child.attribute("type") != Some("usb") {
            continue;
        }
        let mut vendor_id = None;
        let mut product_id = None;
        let mut bus = None;
        let mut device = None;
        if let Some(source) = child
            .children()
            .find(|n| n.is_element() && n.has_tag_name("source"))
        {
            for elem in source.children().filter(roxmltree::Node::is_element) {
                match elem.tag_name().name() {
                    "vendor" => {
                        if let Some(id) = elem.attribute("id") {
                            vendor_id = normalize_usb_hex_id(id, "vendor_id").ok();
                        }
                    }
                    "product" => {
                        if let Some(id) = elem.attribute("id") {
                            product_id = normalize_usb_hex_id(id, "product_id").ok();
                        }
                    }
                    "address" => {
                        bus = elem.attribute("bus").and_then(|s| s.parse::<u16>().ok());
                        device = elem.attribute("device").and_then(|s| s.parse::<u16>().ok());
                    }
                    _ => {}
                }
            }
        }
        out.push(UsbHostdevFact {
            vendor_id,
            product_id,
            bus,
            device,
            raw_xml: xml[child.range()].to_owned(),
        });
    }
    Ok(out)
}

/// Remove every `<hostdev mode='subsystem' type='usb'>` element from `xml` (used when cloning,
/// exporting, or importing machines so a physical USB adapter is never shared across domains or
/// leaked onto another compute node).
pub fn detach_usb_hostdevs_xml(xml: &str) -> LabResult<String> {
    let doc = roxmltree::Document::parse(xml)
        .map_err(|e| LabError::backend(format!("could not parse domain XML: {e}"), None))?;
    let Some(devices) = doc
        .root_element()
        .children()
        .find(|n| n.is_element() && n.has_tag_name("devices"))
    else {
        return Ok(xml.to_owned());
    };

    let mut ranges: Vec<std::ops::Range<usize>> = devices
        .children()
        .filter(|n| {
            n.is_element()
                && n.has_tag_name("hostdev")
                && n.attribute("mode") == Some("subsystem")
                && n.attribute("type") == Some("usb")
        })
        .map(|n| n.range())
        .collect();
    if ranges.is_empty() {
        return Ok(xml.to_owned());
    }
    ranges.sort_by_key(|r| std::cmp::Reverse(r.start));
    let mut out = xml.to_owned();
    for range in ranges {
        out.replace_range(range, "");
    }
    Ok(out)
}

fn read_trimmed(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Parse Linux `/proc/net/route` and return interface names carrying an active (`RTF_UP`) default
/// IPv4 route (`Destination == 00000000` and `Mask == 00000000`).
fn parse_default_ipv4_route_ifaces(proc_route: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in proc_route.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 8 {
            continue;
        }
        let iface = fields[0];
        let dest = fields[1];
        let flags = u32::from_str_radix(fields[3], 16).unwrap_or(0);
        let mask = fields[7];
        // RTF_UP = 0x1
        if dest == "00000000" && mask == "00000000" && (flags & 0x1) != 0 {
            out.insert(iface.to_owned());
        }
    }
    out
}

/// Parse Linux `/proc/net/ipv6_route` and return interface names carrying an active (`RTF_UP`)
/// default IPv6 route (`dest == 0000...0000` and `plen == 00`).
fn parse_default_ipv6_route_ifaces(proc_ipv6_route: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in proc_ipv6_route.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 10 {
            continue;
        }
        let dest = fields[0];
        let plen = fields[1];
        let flags = u32::from_str_radix(fields[8], 16).unwrap_or(0);
        let iface = fields[9];
        // RTF_UP = 0x1
        if dest == "00000000000000000000000000000000" && plen == "00" && (flags & 0x1) != 0 {
            out.insert(iface.to_owned());
        }
    }
    out
}

/// Format a human-friendly USB adapter label from `manufacturer`, `product`, and `vid:pid`.
fn format_adapter_label(
    manufacturer: Option<&str>,
    product: Option<&str>,
    vendor_id: &str,
    product_id: &str,
) -> String {
    let mfr = manufacturer.map(str::trim).filter(|s| !s.is_empty());
    let prod = product.map(str::trim).filter(|s| !s.is_empty());
    match (mfr, prod) {
        (Some(m), Some(p)) => {
            if p.to_ascii_lowercase().starts_with(&m.to_ascii_lowercase()) {
                p.to_owned()
            } else {
                format!("{m} {p}")
            }
        }
        (None, Some(p)) => p.to_owned(),
        (Some(m), None) => format!("{m} USB Wi-Fi ({vendor_id}:{product_id})"),
        (None, None) => format!("USB Wi-Fi ({vendor_id}:{product_id})"),
    }
}

/// Returns `true` if `usb_dev_dir` has a disallowed USB device class (Bluetooth `0xe0` or
/// USB Hub `0x09`).
fn is_disallowed_usb_class(usb_dev_dir: &Path) -> bool {
    let class = read_trimmed(&usb_dev_dir.join("bDeviceClass")).unwrap_or_default();
    class.eq_ignore_ascii_case("e0") || class.eq_ignore_ascii_case("09")
}

/// Returns `true` if any USB interface under `usb_dev_dir` currently has a non-`usbfs` Linux
/// kernel driver bound (e.g. `usbhid`, `usb-storage`, `uas`, `snd-usb-audio`, `btusb`).
fn has_non_usbfs_bound_driver(usb_dev_dir: &Path) -> bool {
    let Some(dir_name) = usb_dev_dir.file_name().and_then(|s| s.to_str()) else {
        return true;
    };
    let iface_prefix = format!("{dir_name}:");
    let Ok(entries) = fs::read_dir(usb_dev_dir) else {
        return true;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(&iface_prefix) {
            continue;
        }
        if let Ok(driver_target) = fs::read_link(entry.path().join("driver"))
            && let Some(drv) = driver_target.file_name().and_then(|s| s.to_str())
            && drv != "usbfs"
        {
            return true;
        }
    }
    false
}

/// Heuristic fallback for unbound USB Wi-Fi adapters (e.g. host driver blacklisted or Windows-only
/// chipset) without false-matching Bluetooth (`0xe0`), audio, HID, storage, or hubs.
fn looks_like_unbound_usb_wifi(usb_dev_dir: &Path, product: Option<&str>) -> bool {
    if is_disallowed_usb_class(usb_dev_dir) {
        return false;
    }
    let Some(prod) = product else {
        return false;
    };
    let lower = prod.to_ascii_lowercase();
    let is_wifi_name = lower.contains("802.11")
        || lower.contains("wlan")
        || lower.contains("wi-fi")
        || lower.contains("wifi");
    if !is_wifi_name || lower.contains("bluetooth") {
        return false;
    }
    !has_non_usbfs_bound_driver(usb_dev_dir)
}

/// Walk up from a netdev's resolved `device` sysfs path to find its enclosing USB port directory
/// (`<bus>-<port>[.<port>]*` containing `idVendor` and `idProduct`).
fn find_usb_port_dir(device_path: &Path) -> Option<(String, PathBuf)> {
    let mut cur = Some(device_path);
    while let Some(dir) = cur {
        if let Some(name) = dir.file_name().and_then(|s| s.to_str())
            && validate_usb_port_id(name).is_ok()
            && dir.join("idVendor").is_file()
            && dir.join("idProduct").is_file()
        {
            return Some((name.to_owned(), dir.to_path_buf()));
        }
        cur = dir.parent();
    }
    None
}

/// Read a single USB device directory under `<sysfs_root>/bus/usb/devices/<port_id>`.
fn read_usb_device_dir(
    usb_dir: &Path,
    port_id: &str,
    interface_name: Option<String>,
    attached_domain: Option<String>,
) -> Option<HostWifiAdapter> {
    let vendor_id =
        normalize_usb_hex_id(&read_trimmed(&usb_dir.join("idVendor"))?, "vendor_id").ok()?;
    let product_id =
        normalize_usb_hex_id(&read_trimmed(&usb_dir.join("idProduct"))?, "product_id").ok()?;
    let bus = read_trimmed(&usb_dir.join("busnum"))?.parse::<u16>().ok()?;
    let device = read_trimmed(&usb_dir.join("devnum"))?.parse::<u16>().ok()?;
    let manufacturer = read_trimmed(&usb_dir.join("manufacturer"));
    let product = read_trimmed(&usb_dir.join("product"));
    let speed_mbps = read_trimmed(&usb_dir.join("speed")).and_then(|s| s.parse::<u32>().ok());
    let label = format_adapter_label(
        manufacturer.as_deref(),
        product.as_deref(),
        &vendor_id,
        &product_id,
    );
    Some(HostWifiAdapter {
        id: port_id.to_owned(),
        vendor_id,
        product_id,
        label,
        interface_name,
        bus,
        device,
        speed_mbps,
        attached_domain,
    })
}

/// Discovered USB wireless network interface mapped by sysfs USB port id (`(iface, vid, pid)`).
type UsbNetdevMap = BTreeMap<String, (String, String, String)>;

/// Scan `<sysfs_root>/class/net/*` for wireless USB interfaces, separating passthrough-eligible
/// ports (`port_id -> (iface_name, vid, pid)`) from host-uplink default-route ports that must be
/// blocked.
fn scan_wireless_netdevs(
    sysfs_root: &Path,
    proc_route_path: &Path,
    proc_ipv6_route_path: &Path,
) -> (UsbNetdevMap, BTreeSet<String>) {
    let mut default_route_ifaces = fs::read_to_string(proc_route_path)
        .map(|raw| parse_default_ipv4_route_ifaces(&raw))
        .unwrap_or_default();
    if let Ok(raw6) = fs::read_to_string(proc_ipv6_route_path) {
        default_route_ifaces.extend(parse_default_ipv6_route_ifaces(&raw6));
    }

    let mut netdev_by_port: BTreeMap<String, (String, String, String)> = BTreeMap::new();
    let mut blocked_ports: BTreeSet<String> = BTreeSet::new();
    let class_net = sysfs_root.join("class").join("net");
    if let Ok(entries) = fs::read_dir(&class_net) {
        for entry in entries.flatten() {
            let iface_dir = entry.path();
            let is_wireless =
                iface_dir.join("wireless").exists() || iface_dir.join("phy80211").exists();
            if !is_wireless {
                continue;
            }
            let Some(iface_name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Ok(device_real) = fs::canonicalize(iface_dir.join("device")) else {
                continue;
            };
            let Some((port_id, usb_dir)) = find_usb_port_dir(&device_real) else {
                // PCIe / SDIO / virtual wireless interface: skip.
                continue;
            };
            let operstate = read_trimmed(&iface_dir.join("operstate")).unwrap_or_default();
            if default_route_ifaces.contains(&iface_name) && !operstate.eq_ignore_ascii_case("down")
            {
                blocked_ports.insert(port_id);
                continue;
            }
            let Some(vid) = read_trimmed(&usb_dir.join("idVendor"))
                .and_then(|v| normalize_usb_hex_id(&v, "vendor_id").ok())
            else {
                continue;
            };
            let Some(pid) = read_trimmed(&usb_dir.join("idProduct"))
                .and_then(|v| normalize_usb_hex_id(&v, "product_id").ok())
            else {
                continue;
            };
            netdev_by_port.insert(port_id, (iface_name, vid, pid));
        }
    }
    (netdev_by_port, blocked_ports)
}

/// Discover physical USB Wi-Fi adapters from a sysfs root (normally `/sys`) and host route tables.
///
/// Safety guards:
/// - Never includes PCIe/internal Wi-Fi cards (only USB-backed wireless interfaces).
/// - Never includes a USB Wi-Fi interface carrying an active IPv4 or IPv6 default route unless it
///   is explicitly `down`, preventing Testlab from disconnecting the compute node itself.
/// - Remembers `(vendor_id, product_id)` per USB port and immediately evicts the port if an
///   unrelated USB device (`YubiKey`, storage drive, HID, etc.) is plugged into that port.
/// - Retains any USB device currently attached to a running `DomainClass::Ours` VM only when
///   `(vendor_id, product_id, bus, device)` all match.
pub(crate) fn discover_usb_wifi_adapters_from(
    sysfs_root: &Path,
    proc_route_path: &Path,
    proc_ipv6_route_path: &Path,
    known_ports: &Mutex<HashMap<String, (String, String)>>,
    attached_domains: &HashMap<UsbAttachKey, String>,
) -> Vec<HostWifiAdapter> {
    let (netdev_by_port, blocked_ports) =
        scan_wireless_netdevs(sysfs_root, proc_route_path, proc_ipv6_route_path);

    // Update remembered USB Wi-Fi (port -> (vid, pid)) map from currently bound wireless netdevs.
    let remembered: HashMap<String, (String, String)> = {
        let mut guard = known_ports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (port, (_, vid, pid)) in &netdev_by_port {
            guard.insert(port.clone(), (vid.clone(), pid.clone()));
        }
        for port in &blocked_ports {
            guard.remove(port);
        }
        guard.clone()
    };

    // Enumerate /sys/bus/usb/devices/* to read live metadata for all candidate Wi-Fi dongles.
    let usb_root = sysfs_root.join("bus").join("usb").join("devices");
    let mut out = Vec::new();
    let mut evicted_ports: Vec<String> = Vec::new();
    let mut newly_attached_ports: Vec<(String, String, String)> = Vec::new();
    let Ok(entries) = fs::read_dir(&usb_root) else {
        return out;
    };
    for entry in entries.flatten() {
        let Some(port_id) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if validate_usb_port_id(&port_id).is_err() || blocked_ports.contains(&port_id) {
            continue;
        }
        let usb_dir = entry.path();
        let Some(vid) = read_trimmed(&usb_dir.join("idVendor"))
            .and_then(|v| normalize_usb_hex_id(&v, "vendor_id").ok())
        else {
            continue;
        };
        let Some(pid) = read_trimmed(&usb_dir.join("idProduct"))
            .and_then(|v| normalize_usb_hex_id(&v, "product_id").ok())
        else {
            continue;
        };
        let Some(bus) = read_trimmed(&usb_dir.join("busnum")).and_then(|s| s.parse::<u16>().ok())
        else {
            continue;
        };
        let Some(device) =
            read_trimmed(&usb_dir.join("devnum")).and_then(|s| s.parse::<u16>().ok())
        else {
            continue;
        };

        let attached_dom = attached_domains
            .get(&(vid.clone(), pid.clone(), bus, device))
            .cloned();
        let iface_name = netdev_by_port.get(&port_id).map(|(n, _, _)| n.clone());

        // If a different USB device was plugged into a previously remembered Wi-Fi port, evict
        // that port immediately so unrelated hardware (YubiKey, disk, HID) is never exposed.
        let remembered_matches = match remembered.get(&port_id) {
            Some((rem_vid, rem_pid)) if rem_vid == &vid && rem_pid == &pid => {
                !is_disallowed_usb_class(&usb_dir) && !has_non_usbfs_bound_driver(&usb_dir)
            }
            Some(_) => {
                evicted_ports.push(port_id.clone());
                false
            }
            None => false,
        };

        let product = read_trimmed(&usb_dir.join("product"));
        let is_candidate = iface_name.is_some()
            || remembered_matches
            || attached_dom.is_some()
            || looks_like_unbound_usb_wifi(&usb_dir, product.as_deref());
        if !is_candidate {
            continue;
        }
        if attached_dom.is_some() {
            newly_attached_ports.push((port_id.clone(), vid, pid));
        }
        if let Some(adapter) = read_usb_device_dir(&usb_dir, &port_id, iface_name, attached_dom) {
            out.push(adapter);
        }
    }

    if !evicted_ports.is_empty() || !newly_attached_ports.is_empty() {
        let mut guard = known_ports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for port in evicted_ports {
            guard.remove(&port);
        }
        for (port, vid, pid) in newly_attached_ports {
            guard.insert(port, (vid, pid));
        }
    }

    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// Lightweight sysfs-only probe used before `Welcome` initializes the libvirt provider (during
/// the initial `Hello` handshake).
#[must_use]
pub fn discover_host_usb_wifi_adapters_sysfs() -> Vec<HostWifiAdapter> {
    let empty_known = Mutex::new(HashMap::new());
    let empty_attached = HashMap::new();
    discover_usb_wifi_adapters_from(
        Path::new("/sys"),
        Path::new("/proc/net/route"),
        Path::new("/proc/net/ipv6_route"),
        &empty_known,
        &empty_attached,
    )
}

/// Inspect all **running** `DomainClass::Ours` domains on `conn` and return
/// `(vendor_id, product_id, bus, device) -> domain_name` for every live USB `<hostdev>`.
///
/// Stopped domains are intentionally excluded because they do not hold host USB hardware and
/// their persistent XML may carry stale `devnum` addresses from before a reboot or USB reset.
fn collect_attached_usb_domains(inner: &Inner, conn: &Connect) -> HashMap<UsbAttachKey, String> {
    let mut map = HashMap::new();
    let Ok(doms) = conn.list_all_domains(sys::VIR_CONNECT_LIST_DOMAINS_ACTIVE) else {
        return map;
    };
    for dom in doms {
        if !dom.is_active().unwrap_or(false) {
            continue;
        }
        let Ok(name) = dom.name() else {
            continue;
        };
        if !matches!(class_of(inner, &dom, &name), Ok(DomainClass::Ours)) {
            continue;
        }
        let Ok(xml) = dom.xml_desc(0) else {
            continue;
        };
        let Ok(hostdevs) = parse_usb_hostdevs(&xml) else {
            continue;
        };
        for hd in hostdevs {
            if let (Some(vid), Some(pid), Some(bus), Some(device)) =
                (hd.vendor_id, hd.product_id, hd.bus, hd.device)
            {
                map.insert((vid, pid, bus, device), name.clone());
            }
        }
    }
    map
}

/// Discover all physical USB Wi-Fi adapters on the host, annotated with which owned running VM
/// currently holds each dongle.
pub(crate) fn list_wifi_adapters_blocking(inner: &Inner, conn: &Connect) -> Vec<HostWifiAdapter> {
    let attached = collect_attached_usb_domains(inner, conn);
    discover_usb_wifi_adapters_from(
        Path::new("/sys"),
        Path::new("/proc/net/route"),
        Path::new("/proc/net/ipv6_route"),
        &inner.known_wifi_ports,
        &attached,
    )
}

/// Direct sysfs fallback used ONLY when re-syncing a previously leased `(port_id, vid, pid)`
/// after a `lab-node` restart where the dongle's host driver is unbound and its USB product
/// string does not contain a generic Wi-Fi keyword (e.g. `"MT7921U"` or `"Archer T3U"`).
fn lookup_expected_usb_device_direct(
    sysfs_root: &Path,
    proc_route_path: &Path,
    proc_ipv6_route_path: &Path,
    port_id: &str,
    expected_vid: &str,
    expected_pid: &str,
    attached: &HashMap<UsbAttachKey, String>,
) -> Option<HostWifiAdapter> {
    let (_, blocked_ports) =
        scan_wireless_netdevs(sysfs_root, proc_route_path, proc_ipv6_route_path);
    if blocked_ports.contains(port_id) {
        return None;
    }
    let usb_dir = sysfs_root
        .join("bus")
        .join("usb")
        .join("devices")
        .join(port_id);
    if !usb_dir.is_dir()
        || is_disallowed_usb_class(&usb_dir)
        || has_non_usbfs_bound_driver(&usb_dir)
    {
        return None;
    }
    let adapter = read_usb_device_dir(&usb_dir, port_id, None, None)?;
    if adapter.vendor_id != expected_vid || adapter.product_id != expected_pid {
        return None;
    }
    let attached_domain = attached
        .get(&(
            adapter.vendor_id.clone(),
            adapter.product_id.clone(),
            adapter.bus,
            adapter.device,
        ))
        .cloned();
    Some(HostWifiAdapter {
        attached_domain,
        ..adapter
    })
}

/// Inspect whether a USB Wi-Fi adapter is currently attached to `name`.
pub(crate) fn wifi_state_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
) -> LabResult<Option<MachineWifiAttachment>> {
    let dom = lookup_for(inner, conn, name, Access::Read)?;
    let active = is_active(&dom, name)?;
    let flags = if active {
        0
    } else {
        sys::VIR_DOMAIN_XML_INACTIVE
    };
    let xml = dom
        .xml_desc(flags)
        .map_err(|e| from_virt(&e, &format!("read the definition of '{name}'")))?;
    let hostdevs = parse_usb_hostdevs(&xml)?;
    let Some(hd) = hostdevs.first() else {
        return Ok(None);
    };
    let adapters = list_wifi_adapters_blocking(inner, conn);
    if let (Some(vid), Some(pid), Some(bus), Some(dev)) = (
        hd.vendor_id.as_deref(),
        hd.product_id.as_deref(),
        hd.bus,
        hd.device,
    ) && let Some(found) = adapters
        .iter()
        .find(|a| a.vendor_id == vid && a.product_id == pid && a.bus == bus && a.device == dev)
    {
        return Ok(Some(MachineWifiAttachment {
            adapter_id: found.id.clone(),
            vendor_id: found.vendor_id.clone(),
            product_id: found.product_id.clone(),
            label: found.label.clone(),
            active: true,
        }));
    }
    let vendor_id = hd.vendor_id.clone().unwrap_or_else(|| "0000".to_owned());
    let product_id = hd.product_id.clone().unwrap_or_else(|| "0000".to_owned());
    Ok(Some(MachineWifiAttachment {
        adapter_id: adapters
            .iter()
            .find(|a| a.vendor_id == vendor_id && a.product_id == product_id)
            .map_or_else(|| "unknown".to_owned(), |a| a.id.clone()),
        label: format!("USB Wi-Fi ({vendor_id}:{product_id})"),
        vendor_id,
        product_id,
        active: true,
    }))
}

/// Attach (or refresh `<address bus/device>` on) the physical USB Wi-Fi adapter at `adapter_id`
/// onto `name` (stopped or running hot-plug).
pub(crate) fn attach_wifi_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
    adapter_id: &str,
    expected_vendor_id: Option<&str>,
    expected_product_id: Option<&str>,
) -> LabResult<MachineWifiAttachment> {
    let dom = lookup_for(inner, conn, name, Access::Destroy)?;
    if has_managed_save(&dom) {
        return Err(hibernated_conflict(
            name,
            "Resume or stop the machine before attaching a USB Wi-Fi adapter.",
        ));
    }

    let port_id = validate_usb_port_id(adapter_id)?;
    let norm_exp_vid = expected_vendor_id
        .map(|v| normalize_usb_hex_id(v, "expected_vendor_id"))
        .transpose()?;
    let norm_exp_pid = expected_product_id
        .map(|v| normalize_usb_hex_id(v, "expected_product_id"))
        .transpose()?;

    let attached = collect_attached_usb_domains(inner, conn);
    let adapters = discover_usb_wifi_adapters_from(
        Path::new("/sys"),
        Path::new("/proc/net/route"),
        Path::new("/proc/net/ipv6_route"),
        &inner.known_wifi_ports,
        &attached,
    );
    let adapter = adapters
        .into_iter()
        .find(|a| a.id == port_id)
        .or_else(
            || match (norm_exp_vid.as_deref(), norm_exp_pid.as_deref()) {
                (Some(vid), Some(pid)) => lookup_expected_usb_device_direct(
                    Path::new("/sys"),
                    Path::new("/proc/net/route"),
                    Path::new("/proc/net/ipv6_route"),
                    &port_id,
                    vid,
                    pid,
                    &attached,
                ),
                _ => None,
            },
        )
        .ok_or_else(|| {
            LabError::not_found(format!(
                "USB Wi-Fi adapter on host port '{port_id}' (verify the dongle is plugged in)"
            ))
        })?;

    if let Some(norm) = norm_exp_vid.as_deref()
        && adapter.vendor_id != norm
    {
        return Err(LabError::conflict(
            format!(
                "USB port '{port_id}' now holds vendor 0x{} instead of expected 0x{norm}",
                adapter.vendor_id
            ),
            Some("Re-attach the intended USB Wi-Fi adapter before starting this machine."),
        ));
    }
    if let Some(norm) = norm_exp_pid.as_deref()
        && adapter.product_id != norm
    {
        return Err(LabError::conflict(
            format!(
                "USB port '{port_id}' now holds product 0x{} instead of expected 0x{norm}",
                adapter.product_id
            ),
            Some("Re-attach the intended USB Wi-Fi adapter before starting this machine."),
        ));
    }

    if let Some(holder) = adapter.attached_domain.as_deref()
        && holder != name
    {
        return Err(LabError::conflict(
            format!("USB Wi-Fi adapter '{port_id}' is already attached to '{holder}'"),
            Some("Detach it from that machine first."),
        ));
    }

    let hostdev_xml = render_usb_hostdev_xml(
        &adapter.vendor_id,
        &adapter.product_id,
        adapter.bus,
        adapter.device,
    );

    let active = is_active(&dom, name)?;
    if active {
        let live_xml = dom
            .xml_desc(0)
            .map_err(|e| from_virt(&e, &format!("read live definition of '{name}'")))?;
        let live_hostdevs = parse_usb_hostdevs(&live_xml)?;
        let has_different_live = live_hostdevs.iter().any(|hd| {
            !hd.matches_device(
                &adapter.vendor_id,
                &adapter.product_id,
                adapter.bus,
                adapter.device,
            ) && !hd.matches_vid_pid(&adapter.vendor_id, &adapter.product_id)
        });
        if has_different_live {
            return Err(LabError::conflict(
                format!("'{name}' already has a different USB Wi-Fi adapter attached"),
                Some("Detach the current USB Wi-Fi adapter before attaching another one."),
            ));
        }
    }

    let config_xml = dom
        .xml_desc(sys::VIR_DOMAIN_XML_INACTIVE | sys::VIR_DOMAIN_XML_SECURE)
        .map_err(|e| from_virt(&e, &format!("read persistent definition of '{name}'")))?;
    let config_hostdevs = parse_usb_hostdevs(&config_xml)?;

    let already_in_config = config_hostdevs.len() == 1
        && config_hostdevs[0].matches_device(
            &adapter.vendor_id,
            &adapter.product_id,
            adapter.bus,
            adapter.device,
        );
    let mut attached_new_config = false;
    if !already_in_config {
        for old in &config_hostdevs {
            dom.detach_device_flags(&old.raw_xml, sys::VIR_DOMAIN_AFFECT_CONFIG)
                .map_err(|e| {
                    from_virt(
                        &e,
                        &format!("remove previous USB device from '{name}' config"),
                    )
                })?;
        }
        dom.attach_device_flags(&hostdev_xml, sys::VIR_DOMAIN_AFFECT_CONFIG)
            .map_err(|e| {
                from_virt(
                    &e,
                    &format!("attach USB Wi-Fi '{port_id}' to '{name}' config"),
                )
            })?;
        attached_new_config = true;
    }

    if active {
        let live_xml = dom
            .xml_desc(0)
            .map_err(|e| from_virt(&e, &format!("read live definition of '{name}'")))?;
        let live_hostdevs = parse_usb_hostdevs(&live_xml)?;
        let already_live = live_hostdevs.len() == 1
            && live_hostdevs[0].matches_device(
                &adapter.vendor_id,
                &adapter.product_id,
                adapter.bus,
                adapter.device,
            );
        if !already_live {
            for old in &live_hostdevs {
                dom.detach_device_flags(&old.raw_xml, sys::VIR_DOMAIN_AFFECT_LIVE)
                    .map_err(|e| {
                        from_virt(
                            &e,
                            &format!("detach previous live USB device from '{name}'"),
                        )
                    })?;
            }
            if let Err(e) = dom.attach_device_flags(&hostdev_xml, sys::VIR_DOMAIN_AFFECT_LIVE) {
                if attached_new_config {
                    let _ = dom.detach_device_flags(&hostdev_xml, sys::VIR_DOMAIN_AFFECT_CONFIG);
                }
                return Err(from_virt(
                    &e,
                    &format!("hot-plug USB Wi-Fi '{port_id}' into running '{name}'"),
                ));
            }
        }
    }

    {
        let mut guard = inner
            .known_wifi_ports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(
            port_id.clone(),
            (adapter.vendor_id.clone(), adapter.product_id.clone()),
        );
    }

    tracing::info!(
        %name,
        adapter_id = %port_id,
        vid = %adapter.vendor_id,
        pid = %adapter.product_id,
        bus = adapter.bus,
        device = adapter.device,
        active,
        "attached physical USB Wi-Fi adapter"
    );
    Ok(MachineWifiAttachment {
        adapter_id: adapter.id,
        vendor_id: adapter.vendor_id,
        product_id: adapter.product_id,
        label: adapter.label,
        active: true,
    })
}

/// Detach any USB Wi-Fi `<hostdev>` from `name` (running hot-unplug or stopped config).
pub(crate) fn detach_wifi_blocking(inner: &Inner, conn: &Connect, name: &str) -> LabResult<()> {
    let dom = lookup_for(inner, conn, name, Access::Destroy)?;
    if has_managed_save(&dom) {
        return Err(hibernated_conflict(
            name,
            "Resume or stop the machine before detaching a USB Wi-Fi adapter.",
        ));
    }

    let active = is_active(&dom, name)?;
    if active {
        let live_xml = dom
            .xml_desc(0)
            .map_err(|e| from_virt(&e, &format!("read live definition of '{name}'")))?;
        for hd in parse_usb_hostdevs(&live_xml)? {
            dom.detach_device_flags(&hd.raw_xml, sys::VIR_DOMAIN_AFFECT_LIVE)
                .map_err(|e| {
                    from_virt(&e, &format!("hot-unplug USB Wi-Fi adapter from '{name}'"))
                })?;
        }
    }

    let config_xml = dom
        .xml_desc(sys::VIR_DOMAIN_XML_INACTIVE)
        .map_err(|e| from_virt(&e, &format!("read persistent definition of '{name}'")))?;
    for hd in parse_usb_hostdevs(&config_xml)? {
        dom.detach_device_flags(&hd.raw_xml, sys::VIR_DOMAIN_AFFECT_CONFIG)
            .map_err(|e| {
                from_virt(
                    &e,
                    &format!("detach USB Wi-Fi adapter from '{name}' persistent config"),
                )
            })?;
    }

    tracing::info!(%name, active, "detached physical USB Wi-Fi adapter");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn renders_parses_and_strips_usb_hostdev_xml() {
        let hostdev = render_usb_hostdev_xml("35bc", "0108", 1, 11);
        let domain = format!(
            "<domain type='kvm'><name>tl-test</name><devices>\n  {hostdev}\n  <disk type='file' device='disk'/>\n</devices></domain>"
        );
        let parsed = parse_usb_hostdevs(&domain).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].vendor_id.as_deref(), Some("35bc"));
        assert_eq!(parsed[0].product_id.as_deref(), Some("0108"));
        assert_eq!(parsed[0].bus, Some(1));
        assert_eq!(parsed[0].device, Some(11));

        let stripped = detach_usb_hostdevs_xml(&domain).unwrap();
        assert!(parse_usb_hostdevs(&stripped).unwrap().is_empty());
        assert!(stripped.contains("<disk type='file' device='disk'/>"));
    }

    #[test]
    fn discovers_usb_wifi_evicts_port_swap_and_blocks_ipv4_ipv6_default_routes() {
        let tmp = tempfile::tempdir().unwrap();
        let sys = tmp.path().join("sys");
        let proc_route = tmp.path().join("route");
        let proc_ipv6_route = tmp.path().join("ipv6_route");

        // IPv4 default route on enp7s0 & wlan2; IPv6 default route on wlan3.
        fs::write(
            &proc_route,
            "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n\
             enp7s0\t00000000\t0100A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
             wlan2\t00000000\t0100A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n",
        )
        .unwrap();
        fs::write(
            &proc_ipv6_route,
            "00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000064 00000001 00000000 00000003 wlan3\n",
        )
        .unwrap();

        let bus_usb = sys.join("bus/usb/devices");
        fs::create_dir_all(&bus_usb).unwrap();

        // 1. PCIe wlan0 -> ignored (not USB).
        let pcie_dev = sys.join("devices/pci0000:00/0000:00:14.3");
        fs::create_dir_all(&pcie_dev).unwrap();
        let wlan0 = sys.join("class/net/wlan0");
        fs::create_dir_all(wlan0.join("wireless")).unwrap();
        fs::write(wlan0.join("operstate"), "up\n").unwrap();
        symlink(&pcie_dev, wlan0.join("device")).unwrap();

        // 2. USB Wi-Fi dongle on port 1-9 (wlan1, down) -> discovered.
        let usb_1_9 = sys.join("devices/pci0000:00/0000:00:14.0/usb1/1-9");
        let usb_1_9_if = usb_1_9.join("1-9:1.0");
        fs::create_dir_all(&usb_1_9_if).unwrap();
        fs::write(usb_1_9.join("idVendor"), "35bc\n").unwrap();
        fs::write(usb_1_9.join("idProduct"), "0108\n").unwrap();
        fs::write(usb_1_9.join("busnum"), "1\n").unwrap();
        fs::write(usb_1_9.join("devnum"), "11\n").unwrap();
        fs::write(usb_1_9.join("manufacturer"), "Realtek\n").unwrap();
        fs::write(usb_1_9.join("product"), "802.11ax WLAN Adapter\n").unwrap();
        fs::write(usb_1_9.join("speed"), "480\n").unwrap();
        fs::write(usb_1_9.join("bDeviceClass"), "00\n").unwrap();
        symlink(&usb_1_9, bus_usb.join("1-9")).unwrap();

        let wlan1 = sys.join("class/net/wlan1");
        fs::create_dir_all(wlan1.join("wireless")).unwrap();
        fs::write(wlan1.join("operstate"), "down\n").unwrap();
        symlink(&usb_1_9_if, wlan1.join("device")).unwrap();

        // 3. IPv4 default-route USB dongle (wlan2, operstate=unknown) -> blocked!
        let usb_1_10 = sys.join("devices/pci0000:00/0000:00:14.0/usb1/1-10");
        let usb_1_10_if = usb_1_10.join("1-10:1.0");
        fs::create_dir_all(&usb_1_10_if).unwrap();
        fs::write(usb_1_10.join("idVendor"), "0bda").unwrap();
        fs::write(usb_1_10.join("idProduct"), "b812").unwrap();
        fs::write(usb_1_10.join("busnum"), "1").unwrap();
        fs::write(usb_1_10.join("devnum"), "12").unwrap();
        fs::write(usb_1_10.join("product"), "USB WLAN").unwrap();
        fs::write(usb_1_10.join("bDeviceClass"), "00").unwrap();
        symlink(&usb_1_10, bus_usb.join("1-10")).unwrap();

        let wlan2 = sys.join("class/net/wlan2");
        fs::create_dir_all(wlan2.join("wireless")).unwrap();
        fs::write(wlan2.join("operstate"), "unknown\n").unwrap();
        symlink(&usb_1_10_if, wlan2.join("device")).unwrap();

        // 4. IPv6 default-route USB dongle (wlan3, operstate=up) -> blocked!
        let usb_1_11 = sys.join("devices/pci0000:00/0000:00:14.0/usb1/1-11");
        let usb_1_11_if = usb_1_11.join("1-11:1.0");
        fs::create_dir_all(&usb_1_11_if).unwrap();
        fs::write(usb_1_11.join("idVendor"), "0e8d").unwrap();
        fs::write(usb_1_11.join("idProduct"), "7961").unwrap();
        fs::write(usb_1_11.join("busnum"), "1").unwrap();
        fs::write(usb_1_11.join("devnum"), "13").unwrap();
        fs::write(usb_1_11.join("product"), "MediaTek Wi-Fi").unwrap();
        fs::write(usb_1_11.join("bDeviceClass"), "00").unwrap();
        symlink(&usb_1_11, bus_usb.join("1-11")).unwrap();

        let wlan3 = sys.join("class/net/wlan3");
        fs::create_dir_all(wlan3.join("wireless")).unwrap();
        fs::write(wlan3.join("operstate"), "up\n").unwrap();
        symlink(&usb_1_11_if, wlan3.join("device")).unwrap();

        // 5. Bluetooth USB device (bDeviceClass=e0) -> skipped!
        let usb_bt = sys.join("devices/pci0000:00/0000:00:14.0/usb1/1-14");
        fs::create_dir_all(&usb_bt).unwrap();
        fs::write(usb_bt.join("idVendor"), "8087").unwrap();
        fs::write(usb_bt.join("idProduct"), "0026").unwrap();
        fs::write(usb_bt.join("busnum"), "1").unwrap();
        fs::write(usb_bt.join("devnum"), "7").unwrap();
        fs::write(usb_bt.join("product"), "Intel AX201 Bluetooth").unwrap();
        fs::write(usb_bt.join("bDeviceClass"), "e0").unwrap();
        symlink(&usb_bt, bus_usb.join("1-14")).unwrap();

        let known = Mutex::new(HashMap::new());
        let attached = HashMap::new();
        let found =
            discover_usb_wifi_adapters_from(&sys, &proc_route, &proc_ipv6_route, &known, &attached);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "1-9");
        assert_eq!(found[0].interface_name.as_deref(), Some("wlan1"));

        // QEMU unbinds wlan1 into usbfs -> retained with exact (vid, pid, bus, dev) match.
        fs::remove_dir_all(&wlan1).unwrap();
        let mut attached_now = HashMap::new();
        attached_now.insert(
            ("35bc".to_owned(), "0108".to_owned(), 1, 11),
            "tl-win11-abc".to_owned(),
        );
        let found_while_attached = discover_usb_wifi_adapters_from(
            &sys,
            &proc_route,
            &proc_ipv6_route,
            &known,
            &attached_now,
        );
        assert_eq!(found_while_attached.len(), 1);
        assert_eq!(
            found_while_attached[0].attached_domain.as_deref(),
            Some("tl-win11-abc")
        );

        // Critical security check: unplug Wi-Fi dongle from 1-9 and plug a YubiKey (1050:0407)
        // into port 1-9 -> MUST NOT be exposed as Wi-Fi and MUST be evicted from known_ports!
        fs::write(usb_1_9.join("idVendor"), "1050\n").unwrap();
        fs::write(usb_1_9.join("idProduct"), "0407\n").unwrap();
        fs::write(usb_1_9.join("manufacturer"), "Yubico\n").unwrap();
        fs::write(usb_1_9.join("product"), "YubiKey OTP+FIDO+CCID\n").unwrap();
        let fake_hid_drv = tmp.path().join("usbhid");
        fs::create_dir_all(&fake_hid_drv).unwrap();
        symlink(&fake_hid_drv, usb_1_9_if.join("driver")).unwrap();

        let after_swap = discover_usb_wifi_adapters_from(
            &sys,
            &proc_route,
            &proc_ipv6_route,
            &known,
            &attached_now,
        );
        assert!(
            after_swap.is_empty(),
            "swapped YubiKey on remembered port 1-9 must never be exposed: {after_swap:?}"
        );
        assert!(!known.lock().unwrap().contains_key("1-9"));
    }
}
