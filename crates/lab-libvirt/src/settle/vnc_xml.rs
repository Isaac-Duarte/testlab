//! Zero-SSRF loopback VNC target resolution from libvirt live domain XML.
//!
//! Security invariants:
//! - Every domain lookup enforces ADR-0003 [`DomainClass::Ours`] before reading graphics XML.
//! - Zero-SSRF: only loopback (`127.0.0.1` / `::1`) VNC listeners extracted directly from
//!   libvirt's live domain XML are ever dialed via [`lab_rfb::RfbClient::connect_loopback`].
//! - VNC passwords are read from `VIR_DOMAIN_XML_SECURE` and redacted from `Debug` output.

use std::fmt;
use std::net::SocketAddr;

use lab_core::{ConsoleProtocol, LabError, LabResult};
use virt::connect::Connect;
use virt::sys;

use crate::connection::{Inner, is_active, lookup_for_with_facts, not_running};
use crate::guard::{Access, DomainClass};
use crate::inspect::DomainFacts;
use crate::node_probe::extract_loopback_graphics_endpoint;

/// Authoritatively resolved loopback VNC target for a running, Testlab-owned KVM domain.
#[derive(Clone, PartialEq, Eq)]
pub struct LoopbackVncTarget {
    /// Loopback socket address (`127.0.0.1:<port>` or `[::1]:<port>`).
    pub addr: SocketAddr,
    /// Optional VNC password from `VIR_DOMAIN_XML_SECURE`.
    pub password: Option<String>,
}

impl fmt::Debug for LoopbackVncTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoopbackVncTarget")
            .field("addr", &self.addr)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Extract an authoritative loopback VNC target (`127.0.0.1` / `::1`) from parsed domain facts.
///
/// Refuses any non-loopback listen address to preserve the zero-SSRF invariant.
pub fn extract_loopback_vnc_target(
    backend_ref: &str,
    domain_facts: &DomainFacts,
) -> LabResult<LoopbackVncTarget> {
    let (addr, password) =
        extract_loopback_graphics_endpoint(backend_ref, domain_facts, ConsoleProtocol::Vnc)?;
    Ok(LoopbackVncTarget { addr, password })
}

/// Verify `DomainClass::Ours` + active state and resolve the domain's loopback VNC target (if
/// configured) directly from libvirt.
///
/// Ownership and not-running errors propagate immediately; an absent or non-loopback VNC device
/// returns `Ok(None)` so callers can fall back cleanly to `virDomainScreenshot` /
/// [`lab_core::execute_guest_act_default`].
pub(crate) fn resolve_loopback_vnc_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
    access: Access,
) -> LabResult<Option<LoopbackVncTarget>> {
    let (dom, class, f) =
        lookup_for_with_facts(inner, conn, name, access, sys::VIR_DOMAIN_XML_SECURE)?;
    if class != DomainClass::Ours {
        return Err(LabError::forbidden(
            format!("'{name}' wasn't created by this Testlab, so its display can't be accessed"),
            None,
        ));
    }
    if !is_active(&dom, name)? {
        return Err(not_running(name));
    }
    match extract_loopback_vnc_target(name, &f) {
        Ok(target) => Ok(Some(target)),
        Err(err) => {
            tracing::debug!(
                domain = %name,
                error = %err,
                "loopback VNC target unavailable; falling back to non-RFB path"
            );
            Ok(None)
        }
    }
}
