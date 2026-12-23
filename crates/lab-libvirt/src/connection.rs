//! Shared libvirt connection lifecycle, domain lookup, ownership checks, and low-level
//! domain queries.
//!
//! [`Inner`] holds one shared [`Connect`] handle behind a mutex. Because libvirtd can
//! restart underneath a long-running `labd`, [`Inner::conn`] checks `virConnectIsAlive`
//! before returning the handle and reconnects transparently if the connection dropped.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use lab_core::{LabError, LabResult};
use virt::connect::Connect;
use virt::domain::Domain;
use virt::enumutil::Enum;
use virt::error::ErrorNumber;
use virt::sys;

use crate::LibvirtConfig;
use crate::error::{CONNECT_HINT, from_virt};
use crate::firmware::FirmwareSet;
use crate::guard::{self, Access, DomainClass};
use crate::inspect::{self, DomainFacts};
use crate::xml;

/// Shared state behind [`crate::LibvirtProvider`].
pub(crate) struct Inner {
    pub(crate) uri: String,
    pub(crate) cfg: LibvirtConfig,
    pub(crate) firmware: FirmwareSet,
    pub(crate) conn: Mutex<Option<Connect>>,
    pub(crate) rfb_pool: Arc<lab_rfb::RfbSessionPool>,
    pub(crate) thermal: Arc<crate::thermal::server::ThermalBmcManager>,
    pub(crate) battery: Arc<crate::battery::server::BatteryAcpiManager>,
    pub(crate) known_wifi_ports: Mutex<HashMap<String, (String, String)>>,
}

/// Open a new libvirt connection to `uri`.
pub(crate) fn open(uri: &str) -> LabResult<Connect> {
    Connect::open(Some(uri)).map_err(|e| {
        LabError::backend(
            format!("could not connect to libvirt at {uri}: {}", e.message()),
            Some(CONNECT_HINT),
        )
    })
}

impl Inner {
    /// Return a live libvirt connection, reconnecting if libvirtd restarted or dropped it.
    pub(crate) fn conn(&self) -> LabResult<Connect> {
        let mut slot = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(c) = slot.as_ref()
            && c.is_alive().unwrap_or(false)
        {
            return Ok(c.clone());
        }
        tracing::info!(uri = %self.uri, "(re)connecting to libvirt");
        let c = open(&self.uri)?;
        *slot = Some(c.clone());
        Ok(c)
    }

    /// Per-machine directory (`<machines_dir>/<name>/`) for disks, NVRAM, and snapshots.
    pub(crate) fn machine_dir(&self, name: &str) -> PathBuf {
        guard::machine_dir(&self.cfg.machines_dir, name)
    }
}

/// Look up a domain by exact name, mapping `NoDomain` to [`LabError::NotFound`].
pub(crate) fn lookup(conn: &Connect, name: &str) -> LabResult<Domain> {
    conn.lookup_domain_by_name(name).map_err(|e| {
        if e.code() == Enum::Known(ErrorNumber::NoDomain) {
            LabError::not_found(format!("machine '{name}'"))
        } else {
            from_virt(&e, &format!("look up '{name}'"))
        }
    })
}

/// Read and parse a domain's XML definition with the given `virDomainXMLFlags`.
pub(crate) fn facts(
    dom: &Domain,
    flags: sys::virDomainXMLFlags,
    name: &str,
) -> LabResult<DomainFacts> {
    let xml = dom
        .xml_desc(flags)
        .map_err(|e| from_virt(&e, &format!("read the definition of '{name}'")))?;
    inspect::parse_domain(&xml)
}

/// Classify `dom` relative to this instance's configured prefix and instance id.
pub(crate) fn class_of(inner: &Inner, dom: &Domain, name: &str) -> LabResult<DomainClass> {
    let f = facts(dom, 0, name)?;
    Ok(guard::classify(
        name,
        f.testlab.as_ref(),
        &inner.cfg.name_prefix,
        &inner.cfg.instance_id,
    ))
}

/// Look up `name`, dump XML once with `xml_flags`, classify it, and verify this instance may
/// perform `access` ([`guard::ensure_access`]).
///
/// For [`Access::Destroy`], the name-prefix check runs before any libvirt call so unmanaged
/// domains fail fast even if the host is unreachable.
pub(crate) fn lookup_for_with_facts(
    inner: &Inner,
    conn: &Connect,
    name: &str,
    access: Access,
    xml_flags: sys::virDomainXMLFlags,
) -> LabResult<(Domain, DomainClass, DomainFacts)> {
    if access == Access::Destroy {
        guard::ensure_managed(name, &inner.cfg.name_prefix)?;
    }
    let dom = lookup(conn, name)?;
    let f = facts(&dom, xml_flags, name)?;
    let class = guard::classify(
        name,
        f.testlab.as_ref(),
        &inner.cfg.name_prefix,
        &inner.cfg.instance_id,
    );
    guard::ensure_access(name, &class, access)?;
    Ok((dom, class, f))
}

/// Look up `name` and verify this instance may perform `access` ([`guard::ensure_access`]).
///
/// For [`Access::Destroy`], the name-prefix check runs before any libvirt call so unmanaged
/// domains fail fast even if the host is unreachable.
pub(crate) fn lookup_for(
    inner: &Inner,
    conn: &Connect,
    name: &str,
    access: Access,
) -> LabResult<Domain> {
    lookup_for_with_facts(inner, conn, name, access, 0).map(|(dom, _, _)| dom)
}

/// Write this instance's id into the domain's Testlab metadata (preserving existing
/// attributes), updating the persistent definition and, when running, the live one.
pub(crate) fn stamp(inner: &Inner, dom: &Domain, name: &str) -> LabResult<()> {
    let f = facts(dom, sys::VIR_DOMAIN_XML_INACTIVE, name)?;
    let existing = f
        .testlab
        .as_ref()
        .map(|t| t.attributes.clone())
        .unwrap_or_default();
    let element = xml::render_claim_element(&existing, &f.os_hint(), &inner.cfg.instance_id);
    let mut flags = sys::VIR_DOMAIN_AFFECT_CONFIG;
    if is_active(dom, name)? {
        flags |= sys::VIR_DOMAIN_AFFECT_LIVE;
    }
    dom.set_metadata(
        sys::VIR_DOMAIN_METADATA_ELEMENT as i32,
        Some(&element),
        Some(xml::TESTLAB_KEY),
        Some(xml::TESTLAB_NS),
        flags,
    )
    .map_err(|e| from_virt(&e, &format!("mark '{name}' as this labd's machine")))
}

/// Whether `dom` is currently running.
pub(crate) fn is_active(dom: &Domain, name: &str) -> LabResult<bool> {
    dom.is_active()
        .map_err(|e| from_virt(&e, &format!("check whether '{name}' is running")))
}

/// Whether `dom` has a libvirt managed save image on disk (hibernated).
pub(crate) fn has_managed_save(dom: &Domain) -> bool {
    dom.has_managed_save(0).unwrap_or(false)
}

/// Standard error when an operation requires a running domain.
pub(crate) fn not_running(name: &str) -> LabError {
    LabError::invalid(
        format!("'{name}' is not running"),
        Some("Start the machine first."),
    )
}

/// Standard conflict error when an operation cannot run on a hibernated domain.
pub(crate) fn hibernated_conflict(name: &str, hint: &str) -> LabError {
    LabError::conflict(format!("'{name}' is hibernated"), Some(hint))
}

/// Map a blocking-pool join failure into a backend [`LabError`].
pub(crate) fn join_err(e: &tokio::task::JoinError) -> LabError {
    LabError::backend(format!("libvirt worker thread failed: {e}"), None)
}

/// `(capacity, allocation)` of one disk via `virDomainGetBlockInfo`: the guest-visible size
/// and the host bytes its top image takes (for a linked clone, the overlay only).
///
/// Calls the C API directly because `virt` 0.5's `Domain::block_info` ignores libvirt error
/// return codes.
pub(crate) fn block_info(dom: &Domain, target: &str) -> Option<(u64, u64)> {
    let c = std::ffi::CString::new(target).ok()?;
    let mut info = std::mem::MaybeUninit::<sys::virDomainBlockInfo>::zeroed();
    #[expect(
        unsafe_code,
        reason = "virt 0.5 Domain::block_info ignores return codes; FFI call required"
    )]
    // SAFETY: `dom` keeps the domain pointer alive for this call; `info` is a plain C
    // struct we own, zero-initialised, written by libvirt only on success.
    let rc = unsafe { sys::virDomainGetBlockInfo(dom.as_ptr(), c.as_ptr(), info.as_mut_ptr(), 0) };
    if rc < 0 {
        return None;
    }
    #[expect(
        unsafe_code,
        reason = "virDomainGetBlockInfo succeeded and populated the POD struct"
    )]
    // SAFETY: zero-initialised POD, filled in by libvirt on success.
    let info = unsafe { info.assume_init() };
    Some((info.capacity, info.allocation))
}

/// Best guest IP address: prefers the guest agent, then DHCP leases, then the ARP table.
pub(crate) fn guest_ip(dom: &Domain) -> Option<String> {
    if !dom.is_active().unwrap_or(false) {
        return None;
    }
    for src in [
        sys::VIR_DOMAIN_INTERFACE_ADDRESSES_SRC_AGENT,
        sys::VIR_DOMAIN_INTERFACE_ADDRESSES_SRC_LEASE,
        sys::VIR_DOMAIN_INTERFACE_ADDRESSES_SRC_ARP,
    ] {
        match dom.interface_addresses(src, 0) {
            Ok(ifaces) => {
                let ip = inspect::pick_ip(
                    ifaces
                        .iter()
                        .filter(|i| i.name != "lo")
                        .flat_map(|i| i.addrs.iter().map(|a| a.addr.as_str())),
                );
                if ip.is_some() {
                    return ip;
                }
            }
            Err(e) => tracing::debug!(source = src, "interface addresses: {}", e.message()),
        }
    }
    None
}

/// Format the current UTC timestamp as RFC 3339 for domain metadata.
pub(crate) fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// Generate a fresh 8-character alphanumeric VNC/SPICE console password (~47.6 bits of entropy;
/// RFB/VNC caps passwords at 8 bytes).
pub(crate) fn random_password() -> String {
    const ALPHABET: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut out = String::with_capacity(8);
    // Rejection-sample over 62 symbols using bytes from random UUIDs so every character is uniform.
    while out.len() < 8 {
        for &byte in uuid::Uuid::new_v4().as_bytes() {
            if byte < 248 {
                out.push(ALPHABET[usize::from(byte % 62)] as char);
                if out.len() == 8 {
                    break;
                }
            }
        }
    }
    out
}

/// Verify that libvirt network `network` exists and is currently active.
pub(crate) fn ensure_network_active(conn: &Connect, network: &str) -> LabResult<()> {
    match conn.lookup_network_by_name(network) {
        Ok(n) if n.is_active().unwrap_or(false) => Ok(()),
        Ok(_) => Err(LabError::invalid(
            format!("the libvirt network '{network}' is not running"),
            Some(&format!(
                "Start it on the host: `virsh -c qemu:///system net-start {network}` \
                 (and `net-autostart {network}` so it survives reboots)."
            )),
        )),
        Err(_) => Err(LabError::invalid(
            format!("there is no libvirt network called '{network}'"),
            Some("Pick an existing network (`virsh -c qemu:///system net-list --all`)."),
        )),
    }
}
