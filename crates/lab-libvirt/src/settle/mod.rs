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

use base64::Engine as _;
use lab_core::{
    CuaProvider, DisplayGeometry, GuestActRequest, GuestActResponse, GuestActStep, LabError,
    LabResult, ScreenshotFormat, ScreenshotMeta, execute_guest_act_default,
};
use lab_rfb::{RfbClient, RfbError, wait_for_visual_settle_from};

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
/// zero-stall loopback RFB visual-settle polling ([`wait_for_visual_settle_from`]) and automatic
/// fallback to [`execute_guest_act_default`] when VNC is unavailable.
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

    let pre_frame = if req.settle.is_some() {
        match client.capture_rgb_frame().await {
            Ok(frame) => {
                if let Some(cache) = geometry_cache
                    && frame.width > 0
                    && frame.height > 0
                {
                    cache.insert_physical(backend_ref, frame.width, frame.height);
                }
                Some(frame)
            }
            Err(err) => {
                tracing::debug!(
                    domain = %backend_ref,
                    error = %err,
                    "failed to capture pre-action RFB baseline frame"
                );
                None
            }
        }
    } else {
        None
    };

    let (rfb_w, rfb_h) = client.framebuffer_dimensions();
    let mut cached_geom = match (req.screen_width, req.screen_height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some(DisplayGeometry::from_physical(w, h)),
        _ => pre_frame
            .as_ref()
            .filter(|f| f.width > 0 && f.height > 0)
            .map(|f| DisplayGeometry::from_physical(f.width, f.height))
            .or_else(|| {
                (rfb_w > 0 && rfb_h > 0).then(|| DisplayGeometry::from_physical(rfb_w, rfb_h))
            }),
    };

    let (steps_executed, failed_step, failure_error) =
        execute_steps_sequentially(provider, backend_ref, &req.steps, &mut cached_geom).await?;

    let (settled_frame, settle_report) = if failed_step.is_none()
        && let Some(ref settle_opts) = req.settle
    {
        let (frame, report) = wait_for_visual_settle_from(client, pre_frame.as_ref(), settle_opts)
            .await
            .map_err(RfbError::into_lab_error)?;
        if let Some(cache) = geometry_cache
            && frame.width > 0
            && frame.height > 0
        {
            cache.insert_physical(backend_ref, frame.width, frame.height);
        }
        (Some(frame), Some(report))
    } else {
        (None, None)
    };

    let (screenshot_base64, screenshot_meta) = if req.include_screenshot {
        let png_res = if let Some(frame) = settled_frame {
            frame.to_png().map_err(RfbError::into_lab_error)
        } else {
            match client.capture_rgb_frame().await {
                Ok(frame) => frame.to_png().map_err(RfbError::into_lab_error),
                Err(_) => provider.screenshot(backend_ref).await,
            }
        };
        encode_screenshot_response(
            png_res,
            backend_ref,
            cached_geom,
            geometry_cache,
            failed_step.is_none(),
        )?
    } else {
        (None, None)
    };

    Ok(GuestActResponse {
        steps_executed,
        failed_step,
        error: failure_error,
        settle: settle_report,
        screenshot_base64,
        screenshot_meta,
    })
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

    let (steps_executed, failed_step, failure_error) =
        execute_steps_sequentially(provider, backend_ref, &req.steps, &mut cached_geom).await?;

    let (screenshot_base64, screenshot_meta) = if req.include_screenshot {
        let png_res = provider.screenshot(backend_ref).await;
        encode_screenshot_response(
            png_res,
            backend_ref,
            cached_geom,
            geometry_cache,
            failed_step.is_none(),
        )?
    } else {
        (None, None)
    };

    Ok(GuestActResponse {
        steps_executed,
        failed_step,
        error: failure_error,
        settle: None,
        screenshot_base64,
        screenshot_meta,
    })
}

async fn execute_steps_sequentially<P: CuaProvider + ?Sized>(
    provider: &P,
    backend_ref: &str,
    steps: &[GuestActStep],
    cached_geom: &mut Option<DisplayGeometry>,
) -> LabResult<(u32, Option<u32>, Option<String>)> {
    let mut steps_executed = 0u32;
    let mut failed_step = None;
    let mut failure_error = None;

    for (idx, step) in steps.iter().enumerate() {
        if let GuestActStep::Sleep { ms } = step {
            if *ms > 0 {
                tokio::time::sleep(Duration::from_millis(u64::from(*ms))).await;
            }
            steps_executed = steps_executed.saturating_add(1);
            continue;
        }

        if step_needs_geometry(step) && cached_geom.is_none() {
            match provider.display_geometry(backend_ref).await {
                Ok(geom) => *cached_geom = Some(geom),
                Err(err) => {
                    let _ = provider.release_all_inputs(backend_ref).await;
                    failed_step = Some(u32::try_from(idx).unwrap_or(u32::MAX));
                    failure_error = Some(err.to_string());
                    break;
                }
            }
        }

        let single = GuestActRequest {
            steps: vec![step.clone()],
            settle: None,
            include_screenshot: false,
            max_long_edge: None,
            format: None,
            intent: None,
            screen_width: cached_geom.map(|g| g.width),
            screen_height: cached_geom.map(|g| g.height),
        };
        let res = execute_guest_act_default(provider, backend_ref, &single).await?;
        if res.failed_step.is_some() {
            let _ = provider.release_all_inputs(backend_ref).await;
            failed_step = Some(u32::try_from(idx).unwrap_or(u32::MAX));
            failure_error = res.error;
            break;
        }
        steps_executed = steps_executed.saturating_add(1);
    }

    Ok((steps_executed, failed_step, failure_error))
}

fn encode_screenshot_response(
    png_res: LabResult<Vec<u8>>,
    backend_ref: &str,
    cached_geom: Option<DisplayGeometry>,
    geometry_cache: Option<&DisplayGeometryCache>,
    propagate_error: bool,
) -> LabResult<(Option<String>, Option<ScreenshotMeta>)> {
    match png_res {
        Ok(png) => {
            let (w, h) = lab_core::mouse::png_dimensions(&png).unwrap_or((0, 0));
            if let Some(cache) = geometry_cache
                && w > 0
                && h > 0
            {
                cache.insert_physical(backend_ref, w, h);
            }
            let geom = cached_geom
                .filter(|g| g.width == w && g.height == h)
                .unwrap_or_else(|| DisplayGeometry::from_physical(w, h));
            let meta = ScreenshotMeta {
                width: w,
                height: h,
                full_width: w,
                full_height: h,
                logical_width: geom.logical_width,
                logical_height: geom.logical_height,
                scale_factor: geom.scale_factor,
                crop_x: 0,
                crop_y: 0,
                format: ScreenshotFormat::Png,
            };
            let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
            Ok((Some(b64), Some(meta)))
        }
        Err(err) if propagate_error => Err(err),
        Err(_) => Ok((None, None)),
    }
}

const fn step_needs_geometry(step: &GuestActStep) -> bool {
    matches!(
        step,
        GuestActStep::Click { .. }
            | GuestActStep::DoubleClick { .. }
            | GuestActStep::TripleClick { .. }
            | GuestActStep::RightClick { .. }
            | GuestActStep::MiddleClick { .. }
            | GuestActStep::Move { .. }
            | GuestActStep::MouseDown { .. }
            | GuestActStep::MouseUp { .. }
            | GuestActStep::Drag { .. }
            | GuestActStep::Scroll { .. }
    )
}
