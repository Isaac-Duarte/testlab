//! Batched `execute_guest_act` macro execution with loopback RFB visual-settle gating for
//! [`LocalTartProvider`].

use std::time::Duration;

use base64::Engine as _;
use lab_core::{
    CuaProvider, DisplayGeometry, GuestActRequest, GuestActResponse, GuestActStep, LabError,
    LabResult, ScreenshotFormat, ScreenshotMeta, execute_guest_act_default,
};
use lab_rfb::RfbError;

use super::LocalTartProvider;
use super::rfb_session::{RfbCommand, RfbCommandOutput};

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

impl LocalTartProvider {
    pub(super) async fn execute_guest_act_impl(
        &self,
        backend_ref: &str,
        req: &GuestActRequest,
    ) -> LabResult<GuestActResponse> {
        self.verify_instance_ownership(backend_ref).await?;
        if req.max_long_edge == Some(0) {
            return Err(LabError::invalid(
                "max_long_edge must be greater than 0",
                None,
            ));
        }

        let pre_frame = if req.settle.is_some() {
            match self.capture_rgb_frame(backend_ref).await {
                Ok(frame) => Some(frame),
                Err(err @ LabError::Invalid { .. }) => return Err(err),
                Err(_) => None,
            }
        } else {
            None
        };

        let mut cached_geom = match (req.screen_width, req.screen_height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => Some(DisplayGeometry::from_physical(w, h)),
            _ => pre_frame
                .as_ref()
                .map(|f| DisplayGeometry::from_physical(f.width, f.height)),
        };

        let mut steps_executed = 0u32;
        let mut failed_step = None;
        let mut failure_error = None;

        for (idx, step) in req.steps.iter().enumerate() {
            if let GuestActStep::Sleep { ms } = step {
                if *ms > 0 {
                    tokio::time::sleep(Duration::from_millis(u64::from(*ms))).await;
                }
                steps_executed = steps_executed.saturating_add(1);
                continue;
            }

            if step_needs_geometry(step) && cached_geom.is_none() {
                match self.display_geometry(backend_ref).await {
                    Ok(geom) => cached_geom = Some(geom),
                    Err(err) => {
                        let _ = self.release_all_inputs(backend_ref).await;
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
                max_long_edge: req.max_long_edge,
                format: req.format,
                intent: None,
                screen_width: cached_geom.map(|g| g.width),
                screen_height: cached_geom.map(|g| g.height),
            };
            let res = match execute_guest_act_default(self, backend_ref, &single).await {
                Ok(res) => res,
                Err(err) => {
                    let _ = self.release_all_inputs(backend_ref).await;
                    return Err(err);
                }
            };
            if res.failed_step.is_some() {
                let _ = self.release_all_inputs(backend_ref).await;
                failed_step = Some(u32::try_from(idx).unwrap_or(u32::MAX));
                failure_error = res.error;
                break;
            }
            steps_executed = steps_executed.saturating_add(1);
        }

        let (settled_frame, settle_report) = if failed_step.is_none()
            && let Some(ref settle_opts) = req.settle
        {
            match self
                .run_rfb(
                    backend_ref,
                    RfbCommand::WaitSettle {
                        baseline: pre_frame.as_ref(),
                        opts: settle_opts,
                    },
                )
                .await
            {
                Ok(RfbCommandOutput::Settled(frame, report)) => (Some(frame), Some(report)),
                Ok(_) => (None, None),
                Err(err) => {
                    let _ = self.release_all_inputs(backend_ref).await;
                    return Err(err);
                }
            }
        } else {
            (None, None)
        };

        let (screenshot_base64, screenshot_meta) = if req.include_screenshot {
            let requested_format = req.format.unwrap_or(ScreenshotFormat::Png);
            // If `max_long_edge` is requested without a settled RGB frame, prefer capturing an RGB
            // frame directly over loopback RFB so we can downscale before PNG encoding.
            let rgb_frame = if let Some(frame) = settled_frame {
                Some(frame)
            } else if req.max_long_edge.is_some() {
                self.capture_rgb_frame(backend_ref).await.ok()
            } else {
                None
            };

            let encoded_res = if let Some(frame) = rgb_frame {
                let full_w = frame.width;
                let full_h = frame.height;
                let (out_w, out_h, png) = if let Some(cap) = req.max_long_edge
                    && full_w.max(full_h) > cap
                {
                    let (dw, dh) = scaled_dimensions(full_w, full_h, cap);
                    let scaled = downscale_rgb8_area(&frame.rgb, full_w, full_h, dw, dh);
                    let png = lab_core::png::encode_rgb8_png(dw, dh, &scaled)?;
                    (dw, dh, png)
                } else {
                    let png = frame.to_png().map_err(RfbError::into_lab_error)?;
                    (full_w, full_h, png)
                };
                Ok((png, out_w, out_h, full_w, full_h))
            } else {
                self.screenshot(backend_ref).await.map(|png| {
                    let (w, h) = lab_core::mouse::png_dimensions(&png).unwrap_or((0, 0));
                    (png, w, h, w, h)
                })
            };

            match encoded_res {
                Ok((png, out_w, out_h, full_w, full_h)) => {
                    if requested_format != ScreenshotFormat::Png {
                        tracing::debug!(
                            vm = %backend_ref,
                            ?requested_format,
                            "returning lossless PNG from Tart worker for controller transcoding"
                        );
                    }
                    let geom = cached_geom
                        .filter(|g| g.width == full_w && g.height == full_h)
                        .unwrap_or_else(|| DisplayGeometry::from_physical(full_w, full_h));
                    let meta = ScreenshotMeta {
                        width: out_w,
                        height: out_h,
                        full_width: full_w,
                        full_height: full_h,
                        logical_width: geom.logical_width,
                        logical_height: geom.logical_height,
                        scale_factor: geom.scale_factor,
                        crop_x: 0,
                        crop_y: 0,
                        format: ScreenshotFormat::Png,
                    };
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
                    (Some(b64), Some(meta))
                }
                Err(err) if failed_step.is_none() => return Err(err),
                Err(_) => (None, None),
            }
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
}

fn scaled_dimensions(src_w: u32, src_h: u32, max_long_edge: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 || src_w.max(src_h) <= max_long_edge {
        return (src_w, src_h);
    }
    if src_w >= src_h {
        let dst_w = max_long_edge.max(1);
        let dst_h = ((u64::from(src_h) * u64::from(dst_w) + u64::from(src_w) / 2)
            / u64::from(src_w))
        .max(1) as u32;
        (dst_w, dst_h)
    } else {
        let dst_h = max_long_edge.max(1);
        let dst_w = ((u64::from(src_w) * u64::from(dst_h) + u64::from(src_h) / 2)
            / u64::from(src_h))
        .max(1) as u32;
        (dst_w, dst_h)
    }
}

fn downscale_rgb8_area(src: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let mut dst = vec![0u8; (dst_w as usize) * (dst_h as usize) * 3];
    for dy in 0..dst_h {
        let y0 = (u64::from(dy) * u64::from(src_h) / u64::from(dst_h)) as u32;
        let y1 = ((u64::from(dy + 1) * u64::from(src_h) / u64::from(dst_h)) as u32)
            .max(y0 + 1)
            .min(src_h);
        for dx in 0..dst_w {
            let x0 = (u64::from(dx) * u64::from(src_w) / u64::from(dst_w)) as u32;
            let x1 = ((u64::from(dx + 1) * u64::from(src_w) / u64::from(dst_w)) as u32)
                .max(x0 + 1)
                .min(src_w);
            let mut r = 0u64;
            let mut g = 0u64;
            let mut b = 0u64;
            let mut count = 0u64;
            for sy in y0..y1 {
                let row = (sy as usize) * (src_w as usize) * 3;
                for sx in x0..x1 {
                    let off = row + (sx as usize) * 3;
                    r += u64::from(src[off]);
                    g += u64::from(src[off + 1]);
                    b += u64::from(src[off + 2]);
                    count += 1;
                }
            }
            let out_off = ((dy as usize) * (dst_w as usize) + (dx as usize)) * 3;
            dst[out_off] = (r / count) as u8;
            dst[out_off + 1] = (g / count) as u8;
            dst[out_off + 2] = (b / count) as u8;
        }
    }
    dst
}
