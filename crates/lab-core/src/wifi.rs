//! Physical USB Wi-Fi adapter passthrough contracts for Linux KVM compute nodes.
//!
//! Each Linux KVM `lab-node` discovers attached physical USB Wi-Fi dongles (e.g. Realtek/MediaTek
//! 802.11 adapters) by their stable physical USB port path (such as `"1-9"` or `"1-13.2"`) and
//! advertises them in [`crate::NodeCapacity::wifi_adapters`]. `labd` schedules and leases each
//! dongle exclusively to at most one machine at a time, and `lab-libvirt` attaches or hot-plugs it
//! into the guest via `<hostdev mode='subsystem' type='usb' managed='yes'>` on the VM's xHCI USB
//! controller so both Windows and Linux guests see a genuine hardware Wi-Fi adapter with Secure
//! Boot intact.

use uuid::Uuid;

use crate::{LabError, LabResult};

/// Maximum length of a Linux sysfs USB port path identifier (e.g. `"1-9"`, `"2-1.4.2"`).
pub const MAX_USB_PORT_ID_LEN: usize = 32;

/// Validate a Linux sysfs physical USB port path (`<bus>-<port>[.<port>]*`, e.g. `"1-9"` or
/// `"1-13.2"`).
///
/// Rejects path traversal, whitespace, interface suffixes (`:1.0`), and invalid characters so the
/// identifier is always safe to join under `/sys/bus/usb/devices/`.
pub fn validate_usb_port_id(id: &str) -> LabResult<String> {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_USB_PORT_ID_LEN {
        return Err(LabError::invalid(
            format!("invalid USB Wi-Fi adapter id '{id}'"),
            Some("Use a physical USB port path such as '1-9' or '1-13.2'."),
        ));
    }
    let Some((bus, ports)) = trimmed.split_once('-') else {
        return Err(LabError::invalid(
            format!("invalid USB Wi-Fi adapter id '{id}'"),
            Some("Use a physical USB port path such as '1-9' or '1-13.2'."),
        ));
    };
    if bus.is_empty() || !bus.bytes().all(|b| b.is_ascii_digit()) {
        return Err(LabError::invalid(
            format!("invalid USB bus prefix in adapter id '{id}'"),
            Some("Use a physical USB port path such as '1-9' or '1-13.2'."),
        ));
    }
    let mut segment_count = 0usize;
    for seg in ports.split('.') {
        if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
            return Err(LabError::invalid(
                format!("invalid USB port segment in adapter id '{id}'"),
                Some("Use a physical USB port path such as '1-9' or '1-13.2'."),
            ));
        }
        segment_count += 1;
    }
    if segment_count == 0 {
        return Err(LabError::invalid(
            format!("invalid USB Wi-Fi adapter id '{id}'"),
            Some("Use a physical USB port path such as '1-9' or '1-13.2'."),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Validate a 4-character lowercase hex USB vendor or product ID (e.g. `"35bc"` or `"0108"`).
pub fn normalize_usb_hex_id(raw: &str, field: &str) -> LabResult<String> {
    let trimmed = raw.trim().trim_start_matches("0x").trim_start_matches("0X");
    if trimmed.len() != 4 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(LabError::invalid(
            format!("invalid USB {field} '{raw}'"),
            Some("Expected a 4-digit hexadecimal USB identifier (for example '35bc')."),
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
}

api_type! {
    /// Physical USB Wi-Fi adapter discovered on a Linux KVM compute node.
    #[derive(Eq)]
    pub struct HostWifiAdapter {
        /// Stable physical USB port path on the host (e.g. `"1-9"` or `"1-13.2"`).
        pub id: String,
        /// Lowercase 4-hex-digit USB vendor ID (e.g. `"35bc"`).
        pub vendor_id: String,
        /// Lowercase 4-hex-digit USB product ID (e.g. `"0108"`).
        pub product_id: String,
        /// Human-friendly adapter name (e.g. `"Realtek 802.11ax WLAN Adapter"`).
        pub label: String,
        /// Current Linux host network interface name when bound to the host kernel (e.g. `"wlan1"`).
        /// Omitted while passed through to a guest VM or unbound.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub interface_name: Option<String>,
        /// Current live USB bus number (resolved dynamically at attach/start time).
        pub bus: u16,
        /// Current live USB device number (changes across USB resets; resolved from `id`).
        pub device: u16,
        /// Negotiated USB link speed in Mbps (e.g. `480` for USB 2.0 or `5000` for USB 3.0).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub speed_mbps: Option<u32>,
        /// Backend domain name currently holding this adapter on the node, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub attached_domain: Option<String>,
    }

    /// Physical USB Wi-Fi adapter lease attached to a machine (`Machine.wifi`).
    #[derive(Eq)]
    pub struct MachineWifiAttachment {
        /// Stable physical USB port path on the machine's compute node (e.g. `"1-9"`).
        pub adapter_id: String,
        /// Lowercase 4-hex-digit USB vendor ID (e.g. `"35bc"`).
        pub vendor_id: String,
        /// Lowercase 4-hex-digit USB product ID (e.g. `"0108"`).
        pub product_id: String,
        /// Human-friendly adapter name (e.g. `"Realtek 802.11ax WLAN Adapter"`).
        pub label: String,
        /// Whether the USB `<hostdev>` is currently attached in the hypervisor definition.
        #[serde(default)]
        pub active: bool,
    }

    /// Cluster-wide status view of one physical USB Wi-Fi adapter on a compute node.
    #[derive(Eq)]
    pub struct WifiAdapterStatus {
        /// Compute node identifier (e.g. `"kvm-main"`).
        pub node_id: String,
        /// Compute node display name.
        pub node_name: String,
        /// Whether the compute node is currently online.
        pub node_online: bool,
        /// Underlying host USB Wi-Fi adapter metadata.
        pub adapter: HostWifiAdapter,
        /// Machine ID currently leasing this adapter, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub in_use_by_machine_id: Option<Uuid>,
        /// Display name of the machine currently leasing this adapter, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub in_use_by_machine_name: Option<String>,
        /// True when the node is online and no machine currently leases this adapter.
        pub available: bool,
    }

    /// Cluster-wide USB Wi-Fi passthrough inventory (`GET /api/wifi-adapters`).
    #[derive(Eq)]
    pub struct WifiOptions {
        /// All discovered USB Wi-Fi adapters across compute nodes.
        pub adapters: Vec<WifiAdapterStatus>,
        /// Number of adapters on online nodes that are currently free to lease.
        pub available_count: u32,
        /// Total discovered adapters across all nodes.
        pub total_count: u32,
        /// True when at least one online node has a free USB Wi-Fi adapter available.
        pub available: bool,
        /// Human-readable reason when no adapter is currently available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub reason: Option<String>,
    }

    /// `PUT /api/machines/{id}/wifi` — attach a physical USB Wi-Fi adapter from the machine's node.
    #[derive(Default, Eq)]
    pub struct AttachWifiRequest {
        /// Optional specific USB port path on the machine's node (e.g. `"1-9"`).
        /// Omit to automatically claim the first available USB Wi-Fi adapter on that node.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub adapter_id: Option<String>,
    }

    /// `GET`/`PUT`/`DELETE /api/machines/{id}/wifi` — machine Wi-Fi passthrough state and node pool.
    #[derive(Eq)]
    pub struct MachineWifiResponse {
        /// Machine identifier.
        pub machine_id: Uuid,
        /// Whether a USB Wi-Fi adapter is currently leased to this machine.
        pub attached: bool,
        /// Attached USB Wi-Fi adapter lease details, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub wifi: Option<MachineWifiAttachment>,
        /// All USB Wi-Fi adapters discovered on this machine's compute node.
        #[serde(default)]
        pub node_adapters: Vec<WifiAdapterStatus>,
    }
}

impl MachineWifiAttachment {
    /// Short human-readable summary for job logs and audit records.
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "{} ({}:{} on USB {})",
            self.label, self.vendor_id, self.product_id, self.adapter_id
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_usb_port_ids() {
        assert_eq!(validate_usb_port_id("1-9").unwrap(), "1-9");
        assert_eq!(validate_usb_port_id(" 2-1.4.2 ").unwrap(), "2-1.4.2");

        for bad in ["", "../1-9", "1-9:1.0", "usb1", "1-", "-9", "1-9..1", "a-1"] {
            assert!(
                validate_usb_port_id(bad).is_err(),
                "expected '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn normalizes_usb_hex_ids() {
        assert_eq!(normalize_usb_hex_id("35BC", "vendor_id").unwrap(), "35bc");
        assert_eq!(
            normalize_usb_hex_id("0x0108", "product_id").unwrap(),
            "0108"
        );
        assert!(normalize_usb_hex_id("35b", "vendor_id").is_err());
        assert!(normalize_usb_hex_id("zzzz", "vendor_id").is_err());
    }
}
