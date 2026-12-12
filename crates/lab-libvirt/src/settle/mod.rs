//! Authoritative loopback VNC/RFB resolution, cached display geometry queries, and worker-side
//! `execute_guest_act` with zero-stall [`lab_rfb::wait_for_visual_settle_from`] gating.
//!
//! Security invariants:
//! - Every domain lookup enforces ADR-0003 [`crate::guard::DomainClass::Ours`] before reading
//!   graphics XML.
//! - Zero-SSRF: only loopback (`127.0.0.1` / `::1`) VNC listeners extracted directly from
//!   libvirt's live domain XML are ever dialed via [`RfbClient::connect_loopback`].
//! - VNC passwords are read from `VIR_DOMAIN_XML_SECURE` and redacted from `Debug` output.

mod vnc_xml;

#[cfg(test)]
mod tests;

use std::time::Duration;

use lab_core::{
    CuaProvider, DisplayGeometry, GuestActRequest, GuestActResponse, GuestActStep, LabError,
    LabResult, SettleOptions, SettleReport, execute_guest_act_default,
};
use lab_rfb::{
    RfbActSession, RfbClient, RgbFrame, encode_act_png, execute_guest_act_steps,
    execute_guest_act_with_rfb_session,
};

use crate::input::DisplayGeometryCache;

pub(crate) use vnc_xml::resolve_loopback_vnc_blocking;
pub use vnc_xml::{LoopbackVncTarget, extract_loopback_vnc_target};

/// Timeout for establishing a local loopback RFB handshake to QEMU's VNC server.
pub const RFB_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Resolve [`DisplayGeometry`] using the per-VM cache first, then a fast loopback RFB handshake,
/// and finally falling back to `provider.screenshot` (`virDomainScreenshot`) PNG IHDR parsing.
pub async fn display_geometry_with_rfb<P: CuaProvider + ?Sized>(
    provider: &P,
    backend_ref: &str,
    vnc_target: Option<LoopbackVncTarget>,
    geometry_cache: &DisplayGeometryCache,
) -> LabResult<DisplayGeometry> {
    if let Some(cached) = geometry_cache.get(backend_ref) {
        return Ok(cached);
    }

    if let Some(target) = vnc_target {
        match RfbClient::connect_loopback(
            target.addr,
            target.password.as_deref(),
            RFB_CONNECT_TIMEOUT,
        )
        .await
        {
            Ok(client) => {
                let (w, h) = client.framebuffer_dimensions();
                if w > 0 && h > 0 {
                    let geom = DisplayGeometry::from_physical(w, h);
                    geometry_cache.insert(backend_ref, geom);
                    return Ok(geom);
                }
            }
            Err(err) => {
                tracing::debug!(
                    domain = %backend_ref,
                    error = %err,
                    "loopback RFB geometry probe failed; falling back to virDomainScreenshot"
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
    let geom = DisplayGeometry::from_physical(w, h);
    geometry_cache.insert(backend_ref, geom);
    Ok(geom)
}

/// Execute a batched [`GuestActRequest`] sequentially via `provider` (QMP on KVM), with
/// zero-stall loopback RFB visual-settle polling ([`lab_rfb::wait_for_visual_settle_from`]) and
/// automatic fallback to [`execute_guest_act_default`] when VNC is unavailable.
pub async fn execute_guest_act_with_rfb<P: CuaProvider + ?Sized>(
    provider: &P,
    backend_ref: &str,
    req: &GuestActRequest,
    vnc_target: Option<LoopbackVncTarget>,
    geometry_cache: Option<&DisplayGeometryCache>,
) -> LabResult<GuestActResponse> {
    let mut rfb_client = match vnc_target {
        Some(target) => {
            match RfbClient::connect_loopback(
                target.addr,
                target.password.as_deref(),
                RFB_CONNECT_TIMEOUT,
            )
            .await
            {
                Ok(client) => {
                    let (w, h) = client.framebuffer_dimensions();
                    if let Some(cache) = geometry_cache
                        && w > 0
                        && h > 0
                    {
                        cache.insert_physical(backend_ref, w, h);
                    }
                    Some(client)
                }
                Err(err) => {
                    tracing::debug!(
                        domain = %backend_ref,
                        error = %err,
                        "loopback RFB connect failed for execute_guest_act; falling back"
                    );
                    None
                }
            }
        }
        None => None,
    };

    // Clean fallback when VNC is unavailable.
    let Some(ref mut client) = rfb_client else {
        return execute_guest_act_fallback(provider, backend_ref, req, geometry_cache).await;
    };

    let mut session = LibvirtRfbSession {
        client,
        backend_ref,
        geometry_cache,
    };
    execute_guest_act_with_rfb_session(provider, backend_ref, req, &mut session).await
}

struct LibvirtRfbSession<'a> {
    client: &'a mut RfbClient,
    backend_ref: &'a str,
    geometry_cache: Option<&'a DisplayGeometryCache>,
}

impl RfbActSession for LibvirtRfbSession<'_> {
    fn initial_dimensions(&self) -> Option<(u32, u32)> {
        self.client.initial_dimensions()
    }

    fn on_observed_dimensions(&mut self, width: u32, height: u32) {
        if let Some(cache) = self.geometry_cache
            && width > 0
            && height > 0
        {
            cache.insert_physical(self.backend_ref, width, height);
        }
    }

    async fn capture_rgb_frame(&mut self) -> LabResult<RgbFrame> {
        RfbActSession::capture_rgb_frame(self.client)
            .await
            .inspect_err(|err| {
                tracing::debug!(
                    domain = %self.backend_ref,
                    error = %err,
                    "failed to capture RFB frame for execute_guest_act"
                );
            })
    }

    async fn wait_settle(
        &mut self,
        baseline: Option<&RgbFrame>,
        opts: &SettleOptions,
    ) -> LabResult<(RgbFrame, SettleReport)> {
        RfbActSession::wait_settle(self.client, baseline, opts).await
    }
}

async fn execute_guest_act_fallback<P: CuaProvider + ?Sized>(
    provider: &P,
    backend_ref: &str,
    req: &GuestActRequest,
    geometry_cache: Option<&DisplayGeometryCache>,
) -> LabResult<GuestActResponse> {
    if !req
        .steps
        .iter()
        .any(|step| matches!(step, GuestActStep::Sleep { .. }))
    {
        let resp = execute_guest_act_default(provider, backend_ref, req).await?;
        if let Some(cache) = geometry_cache
            && let Some(meta) = &resp.screenshot_meta
            && meta.full_width > 0
            && meta.full_height > 0
        {
            cache.insert_physical(backend_ref, meta.full_width, meta.full_height);
        }
        return Ok(resp);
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
            |w, h| {
                if let Some(cache) = geometry_cache {
                    cache.insert_physical(backend_ref, w, h);
                }
            },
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
