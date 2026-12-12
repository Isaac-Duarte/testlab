//! Batched `execute_guest_act` macro execution with loopback RFB visual-settle gating for
//! [`LocalTartProvider`].

use std::time::Duration;

use base64::Engine as _;
use lab_core::{
    DisplayGeometry, GuestActRequest, GuestActResponse, GuestActStep, LabError, LabResult,
    Provider, ScreenshotFormat, ScreenshotMeta, execute_guest_act_default,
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
                max_long_edge: None,
                format: None,
                intent: None,
                screen_width: cached_geom.map(|g| g.width),
                screen_height: cached_geom.map(|g| g.height),
            };
            let res = execute_guest_act_default(self, backend_ref, &single).await?;
            if res.failed_step.is_some() {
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
                Err(err) => return Err(err),
            }
        } else {
            (None, None)
        };

        let (screenshot_base64, screenshot_meta) = if req.include_screenshot {
            let png_res = if let Some(frame) = settled_frame {
                frame.to_png().map_err(RfbError::into_lab_error)
            } else {
                self.screenshot(backend_ref).await
            };
            match png_res {
                Ok(png) => {
                    let (w, h) = lab_core::mouse::png_dimensions(&png).unwrap_or((0, 0));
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
