//! Hypervisor-agnostic batched `execute_guest_act` pipeline with RFB visual-settle gating and
//! lossless RGB8 screenshot encoding shared by `lab-libvirt` and `lab-tart`.

use std::future::Future;
use std::time::Duration;

use lab_core::cua::act_exec::encode_base64;
use lab_core::png::{downscale_rgb8_area, encode_rgb8_png, scaled_dimensions};
use lab_core::{
    CuaProvider, DisplayGeometry, GuestActRequest, GuestActResponse, GuestActStep, LabError,
    LabResult, ScreenshotFormat, ScreenshotMeta, SettleOptions, SettleReport,
    execute_guest_act_default,
};

use crate::{RfbClient, RfbError, RgbFrame, wait_for_visual_settle_from};

/// Outcome of sequentially executing a batch of [`GuestActStep`] entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActStepsOutcome {
    /// Number of steps that completed without error.
    pub steps_executed: u32,
    /// Zero-based index of the first step that failed, if any.
    pub failed_step: Option<u32>,
    /// Error message describing why `failed_step` failed, if any.
    pub error: Option<String>,
}

/// Default inter-step pause (ms) between consecutive keyboard steps (`Key`, `HoldKey`, `Type`)
/// so single-key chords like `Return` settle before a subsequent shifted `Type` step.
const DEFAULT_INTER_STEP_KEY_DELAY_MS: u32 = 40;

const fn is_keyboard_step(step: &GuestActStep) -> bool {
    matches!(
        step,
        GuestActStep::Key { .. } | GuestActStep::HoldKey { .. } | GuestActStep::Type { .. }
    )
}

const fn post_keyboard_step_delay_ms(step: &GuestActStep) -> u32 {
    match step {
        GuestActStep::Key { delay_ms, .. } | GuestActStep::Type { delay_ms, .. } => match *delay_ms
        {
            Some(ms) => ms,
            None => DEFAULT_INTER_STEP_KEY_DELAY_MS,
        },
        GuestActStep::HoldKey { .. } => DEFAULT_INTER_STEP_KEY_DELAY_MS,
        _ => 0,
    }
}

/// Returns `true` when `step` requires physical display geometry to scale pixel coordinates.
pub const fn step_needs_geometry(step: &GuestActStep) -> bool {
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

/// Hypervisor-agnostic loopback RFB session adapter for [`execute_guest_act_with_rfb_session`].
///
/// Implemented directly for [`RfbClient`] (used by `lab-libvirt` with an already-connected
/// loopback client) and by thin per-VM session wrappers (used by `lab-tart`'s cached RFB slot).
pub trait RfbActSession {
    /// Framebuffer dimensions already known before any frame capture, if available.
    fn initial_dimensions(&self) -> Option<(u32, u32)> {
        None
    }

    /// Optional hook invoked whenever a non-zero physical framebuffer size is observed.
    fn on_observed_dimensions(&mut self, _width: u32, _height: u32) {}

    /// Capture a single raw 8-bit RGB framebuffer over loopback RFB.
    fn capture_rgb_frame(&mut self) -> impl Future<Output = LabResult<RgbFrame>> + Send;

    /// Wait for the framebuffer to visually settle against `baseline` using `opts`.
    fn wait_settle(
        &mut self,
        baseline: Option<&RgbFrame>,
        opts: &SettleOptions,
    ) -> impl Future<Output = LabResult<(RgbFrame, SettleReport)>> + Send;
}

impl RfbActSession for RfbClient {
    fn initial_dimensions(&self) -> Option<(u32, u32)> {
        let (w, h) = self.framebuffer_dimensions();
        (w > 0 && h > 0).then_some((w, h))
    }

    async fn capture_rgb_frame(&mut self) -> LabResult<RgbFrame> {
        Self::capture_rgb_frame(self)
            .await
            .map_err(RfbError::into_lab_error)
    }

    async fn wait_settle(
        &mut self,
        baseline: Option<&RgbFrame>,
        opts: &SettleOptions,
    ) -> LabResult<(RgbFrame, SettleReport)> {
        wait_for_visual_settle_from(self, baseline, opts)
            .await
            .map_err(RfbError::into_lab_error)
    }
}

/// Execute `steps` sequentially via `provider`, honoring `GuestActStep::Sleep`, lazily resolving
/// `cached_geom` only when a pointer step needs it, failing fast on the first error, and invoking
/// [`CuaProvider::release_all_inputs`] on failure.
pub async fn execute_guest_act_steps<P: CuaProvider + ?Sized>(
    provider: &P,
    backend_ref: &str,
    steps: &[GuestActStep],
    cached_geom: &mut Option<DisplayGeometry>,
) -> LabResult<ActStepsOutcome> {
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
        let res = match execute_guest_act_default(provider, backend_ref, &single).await {
            Ok(res) => res,
            Err(err) => {
                let _ = provider.release_all_inputs(backend_ref).await;
                return Err(err);
            }
        };
        if res.failed_step.is_some() {
            let _ = provider.release_all_inputs(backend_ref).await;
            failed_step = Some(u32::try_from(idx).unwrap_or(u32::MAX));
            failure_error = res.error;
            break;
        }
        steps_executed = steps_executed.saturating_add(1);
        if let Some(next) = steps.get(idx + 1)
            && is_keyboard_step(step)
            && is_keyboard_step(next)
        {
            let gap_ms = post_keyboard_step_delay_ms(step);
            if gap_ms > 0 {
                tokio::time::sleep(Duration::from_millis(u64::from(gap_ms))).await;
            }
        }
    }

    Ok(ActStepsOutcome {
        steps_executed,
        failed_step,
        error: failure_error,
    })
}

/// Encode an [`RgbFrame`] (with optional `max_long_edge` area downscaling) into a base64 PNG and
/// matching [`ScreenshotMeta`].
pub fn encode_act_rgb_frame(
    frame: &RgbFrame,
    max_long_edge: Option<u32>,
    cached_geom: Option<DisplayGeometry>,
) -> LabResult<(String, ScreenshotMeta)> {
    let full_w = frame.width;
    let full_h = frame.height;
    let (out_w, out_h, png) = if let Some(cap) = max_long_edge
        && full_w.max(full_h) > cap
    {
        let (dw, dh) = scaled_dimensions(full_w, full_h, cap);
        let scaled = downscale_rgb8_area(&frame.rgb, full_w, full_h, dw, dh);
        let png = encode_rgb8_png(dw, dh, &scaled)?;
        (dw, dh, png)
    } else {
        let png = frame.to_png().map_err(RfbError::into_lab_error)?;
        (full_w, full_h, png)
    };
    let meta = build_screenshot_meta(out_w, out_h, full_w, full_h, cached_geom);
    Ok((encode_base64(&png), meta))
}

/// Encode a pre-encoded PNG result into `(Option<String>, Option<ScreenshotMeta>)`, invoking
/// `on_dimensions` when valid dimensions are decoded and propagating `Err` only when
/// `propagate_error` is `true`.
pub fn encode_act_png(
    png_res: LabResult<Vec<u8>>,
    cached_geom: Option<DisplayGeometry>,
    propagate_error: bool,
    mut on_dimensions: impl FnMut(u32, u32),
) -> LabResult<(Option<String>, Option<ScreenshotMeta>)> {
    match png_res {
        Ok(png) => {
            let (w, h) = lab_core::mouse::png_dimensions(&png).unwrap_or((0, 0));
            if w > 0 && h > 0 {
                on_dimensions(w, h);
            }
            let meta = build_screenshot_meta(w, h, w, h, cached_geom);
            Ok((Some(encode_base64(&png)), Some(meta)))
        }
        Err(err) if propagate_error => Err(err),
        Err(_) => Ok((None, None)),
    }
}

/// Execute a batched [`GuestActRequest`] sequentially via `provider`, with loopback RFB baseline
/// capture, visual-settle polling, optional RGB8 downscaling, and screenshot encoding via
/// `session`.
pub async fn execute_guest_act_with_rfb_session<P, S>(
    provider: &P,
    backend_ref: &str,
    req: &GuestActRequest,
    session: &mut S,
) -> LabResult<GuestActResponse>
where
    P: CuaProvider + ?Sized,
    S: RfbActSession,
{
    if req.max_long_edge == Some(0) {
        return Err(LabError::invalid(
            "max_long_edge must be greater than 0",
            None,
        ));
    }

    let pre_frame = if req.settle.is_some() {
        match session.capture_rgb_frame().await {
            Ok(frame) => {
                if frame.width > 0 && frame.height > 0 {
                    session.on_observed_dimensions(frame.width, frame.height);
                }
                Some(frame)
            }
            // Never silently swallow explicit SSRF / non-loopback rejections.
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
            .filter(|f| f.width > 0 && f.height > 0)
            .map(|f| DisplayGeometry::from_physical(f.width, f.height))
            .or_else(|| {
                session
                    .initial_dimensions()
                    .filter(|&(w, h)| w > 0 && h > 0)
                    .map(|(w, h)| DisplayGeometry::from_physical(w, h))
            }),
    };

    let outcome =
        execute_guest_act_steps(provider, backend_ref, &req.steps, &mut cached_geom).await?;

    let (settled_frame, settle_report) = if outcome.failed_step.is_none()
        && let Some(ref settle_opts) = req.settle
    {
        match session.wait_settle(pre_frame.as_ref(), settle_opts).await {
            Ok((frame, report)) => {
                if frame.width > 0 && frame.height > 0 {
                    session.on_observed_dimensions(frame.width, frame.height);
                }
                (Some(frame), Some(report))
            }
            Err(err) => {
                let _ = provider.release_all_inputs(backend_ref).await;
                return Err(err);
            }
        }
    } else {
        (None, None)
    };

    let (screenshot_base64, screenshot_meta) = if req.include_screenshot {
        let propagate_error = outcome.failed_step.is_none();
        let rgb_frame = if let Some(frame) = settled_frame {
            Some(frame)
        } else {
            match session.capture_rgb_frame().await {
                Ok(frame) => Some(frame),
                Err(err @ LabError::Invalid { .. }) if propagate_error => return Err(err),
                Err(_) => None,
            }
        };

        if let Some(frame) = rgb_frame {
            if frame.width > 0 && frame.height > 0 {
                session.on_observed_dimensions(frame.width, frame.height);
            }
            match encode_act_rgb_frame(&frame, req.max_long_edge, cached_geom) {
                Ok((b64, meta)) => (Some(b64), Some(meta)),
                Err(err) if propagate_error => return Err(err),
                Err(_) => (None, None),
            }
        } else {
            let png_res = provider.screenshot(backend_ref).await;
            encode_act_png(png_res, cached_geom, propagate_error, |w, h| {
                session.on_observed_dimensions(w, h);
            })?
        }
    } else {
        (None, None)
    };

    Ok(GuestActResponse {
        steps_executed: outcome.steps_executed,
        failed_step: outcome.failed_step,
        error: outcome.error,
        settle: settle_report,
        screenshot_base64,
        screenshot_meta,
    })
}

fn build_screenshot_meta(
    out_w: u32,
    out_h: u32,
    full_w: u32,
    full_h: u32,
    cached_geom: Option<DisplayGeometry>,
) -> ScreenshotMeta {
    let geom = cached_geom
        .filter(|g| g.width == full_w && g.height == full_h)
        .unwrap_or_else(|| DisplayGeometry::from_physical(full_w, full_h));
    ScreenshotMeta {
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
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use lab_core::{KeyChordStep, MouseButton, MouseStep};

    use super::*;

    fn solid_rgb(w: u32, h: u32, rgb: [u8; 3]) -> RgbFrame {
        let mut buf = Vec::with_capacity((w as usize) * (h as usize) * 3);
        for _ in 0..(w as usize * h as usize) {
            buf.extend_from_slice(&rgb);
        }
        RgbFrame {
            width: w,
            height: h,
            rgb: buf,
        }
    }

    struct StubCuaProvider {
        fail_mouse: bool,
        release_calls: AtomicUsize,
        screenshot_calls: AtomicUsize,
        mouse_calls: AtomicUsize,
        fallback_png: Vec<u8>,
    }

    impl StubCuaProvider {
        fn new(w: u32, h: u32) -> Self {
            let png = encode_rgb8_png(w, h, &vec![20u8; (w * h * 3) as usize]).unwrap();
            Self {
                fail_mouse: false,
                release_calls: AtomicUsize::new(0),
                screenshot_calls: AtomicUsize::new(0),
                mouse_calls: AtomicUsize::new(0),
                fallback_png: png,
            }
        }
    }

    impl CuaProvider for StubCuaProvider {
        fn screenshot<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _: &'life1 str,
        ) -> std::pin::Pin<Box<dyn Future<Output = LabResult<Vec<u8>>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move {
                self.screenshot_calls.fetch_add(1, Ordering::SeqCst);
                Ok(self.fallback_png.clone())
            })
        }

        fn send_key<'life0, 'life1, 'life2, 'async_trait>(
            &'life0 self,
            _: &'life1 str,
            _: &'life2 [u32],
        ) -> std::pin::Pin<Box<dyn Future<Output = LabResult<()>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            'life2: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(()) })
        }

        fn send_key_sequence<'life0, 'life1, 'life2, 'async_trait>(
            &'life0 self,
            _: &'life1 str,
            _: &'life2 [KeyChordStep],
            _: u32,
        ) -> std::pin::Pin<Box<dyn Future<Output = LabResult<()>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            'life2: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(()) })
        }

        fn send_mouse_sequence<'life0, 'life1, 'life2, 'async_trait>(
            &'life0 self,
            _: &'life1 str,
            _: &'life2 [MouseStep],
        ) -> std::pin::Pin<Box<dyn Future<Output = LabResult<()>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            'life2: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move {
                self.mouse_calls.fetch_add(1, Ordering::SeqCst);
                if self.fail_mouse {
                    return Err(LabError::backend("mouse failed", None));
                }
                Ok(())
            })
        }

        fn release_all_inputs<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _: &'life1 str,
        ) -> std::pin::Pin<Box<dyn Future<Output = LabResult<()>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move {
                self.release_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    struct MockSession {
        initial: Option<(u32, u32)>,
        captures: VecDeque<LabResult<RgbFrame>>,
        settle_result: Option<LabResult<(RgbFrame, SettleReport)>>,
        observed: Mutex<Vec<(u32, u32)>>,
    }

    impl RfbActSession for MockSession {
        fn initial_dimensions(&self) -> Option<(u32, u32)> {
            self.initial
        }

        fn on_observed_dimensions(&mut self, width: u32, height: u32) {
            self.observed.lock().unwrap().push((width, height));
        }

        fn capture_rgb_frame(&mut self) -> impl Future<Output = LabResult<RgbFrame>> + Send {
            std::future::ready(
                self.captures
                    .pop_front()
                    .unwrap_or_else(|| Err(LabError::backend("no capture queued", None))),
            )
        }

        fn wait_settle(
            &mut self,
            _baseline: Option<&RgbFrame>,
            _opts: &SettleOptions,
        ) -> impl Future<Output = LabResult<(RgbFrame, SettleReport)>> + Send {
            std::future::ready(
                self.settle_result
                    .take()
                    .unwrap_or_else(|| Err(LabError::backend("no settle queued", None))),
            )
        }
    }

    #[test]
    fn step_needs_geometry_matches_pointer_steps_only() {
        let pointer_steps = [
            GuestActStep::Click {
                x: Some(1),
                y: Some(1),
                target_ref: None,
                epoch: None,
                modifiers: vec![],
            },
            GuestActStep::DoubleClick {
                x: Some(1),
                y: Some(1),
                target_ref: None,
                epoch: None,
                modifiers: vec![],
            },
            GuestActStep::TripleClick {
                x: Some(1),
                y: Some(1),
                target_ref: None,
                epoch: None,
                modifiers: vec![],
            },
            GuestActStep::RightClick {
                x: Some(1),
                y: Some(1),
                target_ref: None,
                epoch: None,
                modifiers: vec![],
            },
            GuestActStep::MiddleClick {
                x: Some(1),
                y: Some(1),
                target_ref: None,
                epoch: None,
                modifiers: vec![],
            },
            GuestActStep::Move {
                x: Some(1),
                y: Some(1),
                target_ref: None,
                epoch: None,
            },
            GuestActStep::MouseDown {
                x: Some(1),
                y: Some(1),
                target_ref: None,
                epoch: None,
                button: Some(MouseButton::Left),
                modifiers: vec![],
            },
            GuestActStep::MouseUp {
                x: Some(1),
                y: Some(1),
                target_ref: None,
                epoch: None,
                button: Some(MouseButton::Left),
                modifiers: vec![],
            },
            GuestActStep::Drag {
                x: 1,
                y: 1,
                to_x: 2,
                to_y: 2,
                modifiers: vec![],
            },
            GuestActStep::Scroll {
                x: Some(1),
                y: Some(1),
                target_ref: None,
                epoch: None,
                delta_y: Some(1),
                delta_x: None,
                modifiers: vec![],
            },
        ];
        for step in &pointer_steps {
            assert!(step_needs_geometry(step), "expected geometry for {step:?}");
        }

        let non_pointer_steps = [
            GuestActStep::Type {
                text: "hi".into(),
                delay_ms: None,
                unicode_mode: None,
            },
            GuestActStep::Key {
                keys: vec!["Enter".into()],
                delay_ms: None,
            },
            GuestActStep::HoldKey {
                keys: vec!["Shift".into()],
                hold_ms: 50,
            },
            GuestActStep::Sleep { ms: 10 },
        ];
        for step in &non_pointer_steps {
            assert!(
                !step_needs_geometry(step),
                "unexpected geometry requirement for {step:?}"
            );
        }
    }

    #[tokio::test]
    async fn execute_guest_act_with_rfb_session_downscales_settled_frame_and_tracks_dimensions() {
        let provider = StubCuaProvider::new(80, 40);
        let mut session = MockSession {
            initial: Some((80, 40)),
            captures: VecDeque::from([Ok(solid_rgb(80, 40, [10, 20, 30]))]),
            settle_result: Some(Ok((
                solid_rgb(80, 40, [100, 150, 200]),
                SettleReport {
                    settled: true,
                    elapsed_ms: 15,
                    changed_ratio: 0.5,
                    changed_bbox: None,
                },
            ))),
            observed: Mutex::new(Vec::new()),
        };

        let req = GuestActRequest {
            steps: vec![
                GuestActStep::Click {
                    x: Some(10),
                    y: Some(10),
                    target_ref: None,
                    epoch: None,
                    modifiers: vec![],
                },
                GuestActStep::Sleep { ms: 0 },
            ],
            settle: Some(SettleOptions::default()),
            include_screenshot: true,
            max_long_edge: Some(40),
            ..Default::default()
        };

        let resp = execute_guest_act_with_rfb_session(&provider, "vm-1", &req, &mut session)
            .await
            .unwrap();
        assert_eq!(resp.steps_executed, 2);
        assert_eq!(resp.failed_step, None);
        assert!(resp.settle.unwrap().settled);
        let meta = resp.screenshot_meta.unwrap();
        assert_eq!((meta.width, meta.height), (40, 20));
        assert_eq!((meta.full_width, meta.full_height), (80, 40));
        assert_eq!(provider.screenshot_calls.load(Ordering::SeqCst), 0);
        assert!(!session.observed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn execute_guest_act_with_rfb_session_rejects_zero_max_long_edge_and_propagates_invalid()
    {
        let provider = StubCuaProvider::new(40, 20);
        let mut session = MockSession {
            initial: None,
            captures: VecDeque::from([Err(LabError::invalid("non-loopback VNC", None))]),
            settle_result: None,
            observed: Mutex::new(Vec::new()),
        };

        let bad_edge = GuestActRequest {
            max_long_edge: Some(0),
            ..Default::default()
        };
        let err = execute_guest_act_with_rfb_session(&provider, "vm-1", &bad_edge, &mut session)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "invalid");

        // Non-loopback SSRF rejection during baseline capture must propagate rather than falling back.
        let settle_req = GuestActRequest {
            settle: Some(SettleOptions::default()),
            ..Default::default()
        };
        let err = execute_guest_act_with_rfb_session(&provider, "vm-1", &settle_req, &mut session)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "invalid");
    }

    #[tokio::test]
    async fn execute_guest_act_with_rfb_session_releases_inputs_on_failure_and_attaches_screenshot()
    {
        let mut provider = StubCuaProvider::new(32, 24);
        provider.fail_mouse = true;
        let mut session = MockSession {
            initial: Some((32, 24)),
            captures: VecDeque::from([Ok(solid_rgb(32, 24, [40, 40, 40]))]),
            settle_result: None,
            observed: Mutex::new(Vec::new()),
        };

        let req = GuestActRequest {
            steps: vec![
                GuestActStep::Key {
                    keys: vec!["Enter".into()],
                    delay_ms: Some(0),
                },
                GuestActStep::Click {
                    x: Some(5),
                    y: Some(5),
                    target_ref: None,
                    epoch: None,
                    modifiers: vec![],
                },
            ],
            include_screenshot: true,
            ..Default::default()
        };

        let resp = execute_guest_act_with_rfb_session(&provider, "vm-1", &req, &mut session)
            .await
            .unwrap();
        assert_eq!(resp.steps_executed, 1);
        assert_eq!(resp.failed_step, Some(1));
        assert!(resp.error.as_deref().unwrap().contains("mouse failed"));
        assert!(provider.release_calls.load(Ordering::SeqCst) >= 1);
        assert!(resp.screenshot_base64.is_some());
        assert_eq!(provider.screenshot_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn execute_guest_act_steps_paces_consecutive_keyboard_steps_only() {
        let provider = StubCuaProvider::new(64, 48);

        // Key(Return, delay_ms: None) -> Type("Line 2") pauses 40ms between steps so Shift isn't
        // dropped immediately after Return.
        let mut geom = None;
        let start = tokio::time::Instant::now();
        let out = execute_guest_act_steps(
            &provider,
            "vm-1",
            &[
                GuestActStep::Key {
                    keys: vec!["Return".into()],
                    delay_ms: None,
                },
                GuestActStep::Type {
                    text: "Line 2".into(),
                    delay_ms: Some(0),
                    unicode_mode: None,
                },
            ],
            &mut geom,
        )
        .await
        .unwrap();
        assert_eq!(out.steps_executed, 2);
        assert_eq!(out.failed_step, None);
        assert!(
            start.elapsed() >= Duration::from_millis(u64::from(DEFAULT_INTER_STEP_KEY_DELAY_MS)),
            "expected inter-step pause >= {DEFAULT_INTER_STEP_KEY_DELAY_MS}ms, got {:?}",
            start.elapsed()
        );

        // Explicit `delay_ms: Some(0)` or a following `Sleep` step skips the extra 40ms pause.
        let start2 = tokio::time::Instant::now();
        let out2 = execute_guest_act_steps(
            &provider,
            "vm-1",
            &[
                GuestActStep::Key {
                    keys: vec!["Return".into()],
                    delay_ms: Some(0),
                },
                GuestActStep::Type {
                    text: "Line 2".into(),
                    delay_ms: None,
                    unicode_mode: None,
                },
                GuestActStep::Sleep { ms: 5 },
            ],
            &mut geom,
        )
        .await
        .unwrap();
        assert_eq!(out2.steps_executed, 3);
        assert!(
            start2.elapsed() >= Duration::from_millis(5)
                && start2.elapsed()
                    < Duration::from_millis(u64::from(DEFAULT_INTER_STEP_KEY_DELAY_MS)),
            "expected only 5ms explicit Sleep (no extra 40ms pause), got {:?}",
            start2.elapsed()
        );
    }
}
