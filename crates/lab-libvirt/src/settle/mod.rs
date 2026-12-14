//! Authoritative loopback VNC/RFB resolution, cached display geometry queries, and worker-side
//! `execute_guest_act` delegated to [`lab_rfb::RfbSessionPool`].
//!
//! Security invariants:
//! - Every domain lookup enforces ADR-0003 [`crate::guard::DomainClass::Ours`] before reading
//!   graphics XML.
//! - Zero-SSRF: only loopback (`127.0.0.1` / `::1`) VNC listeners extracted directly from
//!   libvirt's live domain XML are ever dialed via [`lab_rfb::RfbClient::connect_loopback`].
//! - VNC passwords are read from `VIR_DOMAIN_XML_SECURE` and redacted from `Debug` output.

mod vnc_xml;

#[cfg(test)]
mod tests;

use std::time::Duration;

use lab_core::{
    CuaProvider, DisplayGeometry, GuestActRequest, GuestActResponse, LabError, LabResult,
};
use lab_rfb::{RfbSessionPool, encode_act_png, execute_guest_act_steps};

pub(crate) use vnc_xml::resolve_loopback_vnc_required_blocking;
pub use vnc_xml::{LoopbackVncTarget, extract_loopback_vnc_target};

/// Timeout for establishing a local loopback RFB handshake to QEMU's VNC server.
pub const RFB_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Default key hold dwell for [`lab_core::KeyAction::Press`] steps over loopback RFB.
pub const DEFAULT_KEY_HOLD: Duration = Duration::from_millis(12);

/// Resolve [`DisplayGeometry`] using `pool`'s per-VM cache first, then a fast loopback RFB
/// handshake, falling back to `provider.screenshot` PNG IHDR parsing if no VNC target is available.
pub async fn display_geometry_with_rfb<P: CuaProvider + ?Sized>(
    provider: &P,
    backend_ref: &str,
    vnc_target: Option<LoopbackVncTarget>,
    pool: &RfbSessionPool,
) -> LabResult<DisplayGeometry> {
    if let Some(cached) = pool.cached_geometry(backend_ref) {
        return Ok(cached);
    }
    if let Some(target) = vnc_target {
        match pool
            .display_geometry(backend_ref, target.addr, target.password.as_deref())
            .await
        {
            Ok(geom) => return Ok(geom),
            Err(err) => {
                tracing::debug!(
                    domain = %backend_ref,
                    error = %err,
                    "loopback RFB geometry probe failed; falling back to screenshot header"
                );
            }
        }
    }
    let png = provider.screenshot(backend_ref).await?;
    let (w, h) = lab_core::mouse::png_dimensions(&png).ok_or_else(|| {
        LabError::backend(
            "Couldn't determine display geometry from screenshot PNG header",
            None,
        )
    })?;
    pool.cache_physical_geometry(backend_ref, w, h);
    Ok(DisplayGeometry::from_physical(w, h))
}

/// Execute a batched [`GuestActRequest`] using `provider` and `pool` for loopback RFB
/// visual-settle polling and lossless PNG capture, falling back cleanly when VNC is unavailable.
pub async fn execute_guest_act_with_rfb<P: CuaProvider + ?Sized>(
    provider: &P,
    backend_ref: &str,
    req: &GuestActRequest,
    vnc_target: Option<LoopbackVncTarget>,
    pool: &RfbSessionPool,
) -> LabResult<GuestActResponse> {
    if let Some(target) = vnc_target {
        return pool
            .execute_guest_act(
                provider,
                backend_ref,
                target.addr,
                target.password.as_deref(),
                req,
            )
            .await;
    }
    let mut cached_geom = match (req.screen_width, req.screen_height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some(DisplayGeometry::from_physical(w, h)),
        _ => None,
    };
    let outcome =
        execute_guest_act_steps(provider, backend_ref, &req.steps, &mut cached_geom).await?;
    let (screenshot_base64, screenshot_meta) = if req.include_screenshot {
        let png_res = provider.screenshot(backend_ref).await;
        encode_act_png(
            png_res,
            cached_geom,
            outcome.failed_step.is_none(),
            |w, h| pool.cache_physical_geometry(backend_ref, w, h),
        )?
    } else {
        (None, None)
    };
    Ok(GuestActResponse {
        steps_executed: outcome.steps_executed,
        failed_step: outcome.failed_step,
        error: outcome.error,
        settle: None,
        screenshot_base64,
        screenshot_meta,
    })
}
