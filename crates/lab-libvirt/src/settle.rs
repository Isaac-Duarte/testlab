//! Authoritative loopback VNC/RFB resolution, cached display geometry queries, and worker-side
//! `execute_guest_act` with zero-stall [`lab_rfb::wait_for_visual_settle_from`] gating.
//!
//! Security invariants:
//! - Every domain lookup enforces ADR-0003 [`DomainClass::Ours`] before reading graphics XML.
//! - Zero-SSRF: only loopback (`127.0.0.1` / `::1`) VNC listeners extracted directly from
//!   libvirt's live domain XML are ever dialed via [`RfbClient::connect_loopback`].
//! - VNC passwords are read from `VIR_DOMAIN_XML_SECURE` and redacted from `Debug` output.

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use base64::Engine as _;
use lab_core::{
    ConsoleProtocol, DisplayGeometry, GuestActRequest, GuestActResponse, GuestActStep, LabError,
    LabResult, Provider, ScreenshotFormat, ScreenshotMeta, execute_guest_act_default,
};
use lab_rfb::{RfbClient, RfbError, wait_for_visual_settle_from};
use virt::connect::Connect;
use virt::sys;

use crate::connection::{Inner, class_of, facts, is_active, lookup_for, not_running};
use crate::guard::{Access, DomainClass};
use crate::input::DisplayGeometryCache;
use crate::inspect::{self, DomainFacts};

/// Timeout for establishing a local loopback RFB handshake to QEMU's VNC server.
pub const RFB_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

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
    let ep = inspect::graphics_endpoints(domain_facts)
        .into_iter()
        .find(|e| e.protocol == ConsoleProtocol::Vnc)
        .ok_or_else(|| {
            LabError::conflict(
                format!("'{backend_ref}' has no active VNC graphics listener"),
                Some("Ensure the machine is running with a local VNC graphics device."),
            )
        })?;
    let ip: IpAddr = ep.host.parse().map_err(|_| {
        LabError::invalid(
            format!("libvirt reported non-IP VNC host {:?}", ep.host),
            None,
        )
    })?;
    if !ip.is_loopback() {
        return Err(LabError::invalid(
            format!(
                "refusing non-loopback VNC graphics address {} for '{backend_ref}'",
                ep.host
            ),
            Some("Configure the VM graphics device to listen on 127.0.0.1 or ::1."),
        ));
    }
    Ok(LoopbackVncTarget {
        addr: SocketAddr::new(ip, ep.port),
        password: ep.password,
    })
}

/// Verify `DomainClass::Ours` + active state and resolve the domain's loopback VNC target (if
/// configured) directly from libvirt.
///
/// Ownership and not-running errors propagate immediately; an absent or non-loopback VNC device
/// returns `Ok(None)` so callers can fall back cleanly to `virDomainScreenshot` /
/// `execute_guest_act_default`.
pub(crate) fn resolve_loopback_vnc_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
    access: Access,
) -> LabResult<Option<LoopbackVncTarget>> {
    let dom = lookup_for(inner, conn, name, access)?;
    if class_of(inner, &dom, name)? != DomainClass::Ours {
        return Err(LabError::forbidden(
            format!("'{name}' wasn't created by this Testlab, so its display can't be accessed"),
            None,
        ));
    }
    if !is_active(&dom, name)? {
        return Err(not_running(name));
    }
    let f = facts(&dom, sys::VIR_DOMAIN_XML_SECURE, name)?;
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

/// Resolve [`DisplayGeometry`] using the per-VM cache first, then a fast loopback RFB handshake,
/// and finally falling back to `provider.screenshot` (`virDomainScreenshot`) PNG IHDR parsing.
pub async fn display_geometry_with_rfb<P: Provider + ?Sized>(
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
pub async fn execute_guest_act_with_rfb<P: Provider + ?Sized>(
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

async fn execute_guest_act_fallback<P: Provider + ?Sized>(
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

async fn execute_steps_sequentially<P: Provider + ?Sized>(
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

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use lab_core::{
        CloneSpec, ConsoleEndpoint, CreateSpec, CropRegion, DiscoveredMachine, ExecOutput,
        KeyChordStep, MachineState, MouseInputEvent, MouseStep, ProviderKind, SettleOptions,
        Snapshot,
    };
    use lab_rfb::{PixelFormat, RFB_VERSION_3_8, RgbFrame, vnc_des_encrypt_challenge};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::*;
    use crate::inspect::GraphicsFacts;

    fn solid_frame(w: u32, h: u32, rgb: [u8; 3]) -> RgbFrame {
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

    fn paint_rect(frame: &mut RgbFrame, x0: u32, y0: u32, w: u32, h: u32, rgb: [u8; 3]) {
        for y in y0..(y0 + h) {
            for x in x0..(x0 + w) {
                let idx = ((y as usize) * (frame.width as usize) + (x as usize)) * 3;
                frame.rgb[idx..idx + 3].copy_from_slice(&rgb);
            }
        }
    }

    /// Spawn a mock loopback RFB 3.8 server (with optional VNC DES password auth) serving
    /// sequential frames from `frames`.
    async fn spawn_mock_rfb(
        frames: Vec<RgbFrame>,
        password: Option<&str>,
    ) -> (SocketAddr, Arc<AtomicUsize>) {
        assert!(!frames.is_empty());
        let width = frames[0].width as u16;
        let height = frames[0].height as u16;
        let password = password.map(str::to_owned);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captures = Arc::new(AtomicUsize::new(0));
        let captures_srv = Arc::clone(&captures);

        tokio::spawn(async move {
            let Ok((mut s, _)) = listener.accept().await else {
                return;
            };
            s.write_all(RFB_VERSION_3_8).await.unwrap();
            let mut cver = [0u8; 12];
            s.read_exact(&mut cver).await.unwrap();

            if let Some(pw) = password {
                // Security type 2 (VncAuth)
                s.write_all(&[1, 2]).await.unwrap();
                assert_eq!(s.read_u8().await.unwrap(), 2);
                let challenge = *b"0123456789abcdef";
                s.write_all(&challenge).await.unwrap();
                let mut resp = [0u8; 16];
                s.read_exact(&mut resp).await.unwrap();
                let expected = vnc_des_encrypt_challenge(pw.as_bytes(), &challenge);
                if resp != expected {
                    s.write_all(&1u32.to_be_bytes()).await.unwrap();
                    return;
                }
                s.write_all(&0u32.to_be_bytes()).await.unwrap();
            } else {
                // Security type 1 (None)
                s.write_all(&[1, 1]).await.unwrap();
                assert_eq!(s.read_u8().await.unwrap(), 1);
                s.write_all(&0u32.to_be_bytes()).await.unwrap();
            }

            let _shared = s.read_u8().await.unwrap();

            let mut init = Vec::new();
            init.extend_from_slice(&width.to_be_bytes());
            init.extend_from_slice(&height.to_be_bytes());
            init.extend_from_slice(&PixelFormat::bgra32_le().to_wire());
            init.extend_from_slice(&7u32.to_be_bytes());
            init.extend_from_slice(b"kvm-vnc");
            s.write_all(&init).await.unwrap();

            while let Ok(msg) = s.read_u8().await {
                match msg {
                    0 => {
                        let mut b = [0u8; 19];
                        if s.read_exact(&mut b).await.is_err() {
                            break;
                        }
                    }
                    2 => {
                        let _ = s.read_u8().await;
                        let Ok(n) = s.read_u16().await else {
                            break;
                        };
                        let mut b = vec![0u8; usize::from(n) * 4];
                        if s.read_exact(&mut b).await.is_err() {
                            break;
                        }
                    }
                    3 => {
                        let mut req = [0u8; 9];
                        if s.read_exact(&mut req).await.is_err() {
                            break;
                        }
                        let idx = captures_srv.fetch_add(1, Ordering::Relaxed);
                        let frame = &frames[idx.min(frames.len() - 1)];
                        let mut out =
                            Vec::with_capacity(16 + (frame.width * frame.height * 4) as usize);
                        out.push(0);
                        out.push(0);
                        out.extend_from_slice(&1u16.to_be_bytes());
                        out.extend_from_slice(&0u16.to_be_bytes());
                        out.extend_from_slice(&0u16.to_be_bytes());
                        out.extend_from_slice(&(frame.width as u16).to_be_bytes());
                        out.extend_from_slice(&(frame.height as u16).to_be_bytes());
                        out.extend_from_slice(&0i32.to_be_bytes());
                        for px in frame.rgb.as_chunks::<3>().0 {
                            out.extend_from_slice(&[px[2], px[1], px[0], 0xff]);
                        }
                        if s.write_all(&out).await.is_err() {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        });

        (addr, captures)
    }

    struct MockProvider {
        key_seqs: Mutex<Vec<Vec<KeyChordStep>>>,
        mouse_seqs: Mutex<Vec<Vec<MouseStep>>>,
        release_calls: AtomicUsize,
        screenshot_calls: AtomicUsize,
        fallback_png: Vec<u8>,
        fail_mouse_call: Option<usize>,
        mouse_call_count: AtomicUsize,
    }

    impl MockProvider {
        fn new(w: u32, h: u32) -> Self {
            let rgb = vec![42u8; (w * h * 3) as usize];
            let png = lab_core::png::encode_rgb8_png(w, h, &rgb).unwrap();
            Self {
                key_seqs: Mutex::new(Vec::new()),
                mouse_seqs: Mutex::new(Vec::new()),
                release_calls: AtomicUsize::new(0),
                screenshot_calls: AtomicUsize::new(0),
                fallback_png: png,
                fail_mouse_call: None,
                mouse_call_count: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl Provider for MockProvider {
        fn kind(&self) -> ProviderKind {
            ProviderKind::Libvirt
        }
        async fn list(&self) -> LabResult<Vec<DiscoveredMachine>> {
            Ok(Vec::new())
        }
        async fn state(&self, _: &str) -> LabResult<MachineState> {
            Ok(MachineState::Running)
        }
        async fn create(&self, _: &CreateSpec) -> LabResult<String> {
            Ok(String::new())
        }
        async fn start(&self, _: &str) -> LabResult<()> {
            Ok(())
        }
        async fn stop(&self, _: &str, _: bool) -> LabResult<()> {
            Ok(())
        }
        async fn reboot(&self, _: &str) -> LabResult<()> {
            Ok(())
        }
        async fn delete(&self, _: &str) -> LabResult<()> {
            Ok(())
        }
        async fn snapshots(&self, _: &str) -> LabResult<Vec<Snapshot>> {
            Ok(Vec::new())
        }
        async fn snapshot(&self, _: &str, _: &str, _: &str) -> LabResult<()> {
            Ok(())
        }
        async fn revert(&self, _: &str, _: &str) -> LabResult<()> {
            Ok(())
        }
        async fn delete_snapshot(&self, _: &str, _: &str) -> LabResult<()> {
            Ok(())
        }
        async fn consoles(&self, _: &str) -> LabResult<Vec<ConsoleEndpoint>> {
            Ok(Vec::new())
        }
        async fn ip_address(&self, _: &str) -> LabResult<Option<String>> {
            Ok(None)
        }
        async fn exec(
            &self,
            _: &str,
            _: &str,
            _: &[String],
            _: Option<Duration>,
        ) -> LabResult<ExecOutput> {
            Ok(ExecOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
        async fn push_file(&self, _: &str, _: &Path, _: &str) -> LabResult<u64> {
            Ok(0)
        }
        async fn pull_file(&self, _: &str, _: &str, _: &Path) -> LabResult<u64> {
            Ok(0)
        }
        async fn screenshot(&self, _: &str) -> LabResult<Vec<u8>> {
            self.screenshot_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.fallback_png.clone())
        }
        async fn send_key(&self, _: &str, _: &[u32]) -> LabResult<()> {
            Ok(())
        }
        async fn send_mouse(&self, _: &str, _: &[MouseInputEvent]) -> LabResult<()> {
            Ok(())
        }
        async fn send_key_sequence(
            &self,
            _: &str,
            steps: &[KeyChordStep],
            _: u32,
        ) -> LabResult<()> {
            self.key_seqs.lock().unwrap().push(steps.to_vec());
            Ok(())
        }
        async fn send_mouse_sequence(&self, _: &str, steps: &[MouseStep]) -> LabResult<()> {
            let n = self.mouse_call_count.fetch_add(1, Ordering::SeqCst);
            if self.fail_mouse_call == Some(n) {
                return Err(LabError::backend("simulated QMP mouse failure", None));
            }
            self.mouse_seqs.lock().unwrap().push(steps.to_vec());
            Ok(())
        }
        async fn release_all_inputs(&self, _: &str) -> LabResult<()> {
            self.release_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn clone_machine(
            &self,
            _: &CloneSpec,
            _: lab_core::ProgressFn<'_>,
        ) -> LabResult<String> {
            Ok(String::new())
        }
    }

    #[test]
    fn extract_loopback_vnc_target_enforces_loopback_and_redacts_password_debug() {
        let ok_facts = DomainFacts {
            graphics: vec![GraphicsFacts {
                kind: "vnc".into(),
                port: Some(5901),
                listen: Some("127.0.0.1".into()),
                password: Some("s3cr3t!".into()),
            }],
            ..Default::default()
        };
        let target = extract_loopback_vnc_target("tl-vm1", &ok_facts).unwrap();
        assert_eq!(target.addr, "127.0.0.1:5901".parse().unwrap());
        assert_eq!(target.password.as_deref(), Some("s3cr3t!"));
        let dbg = format!("{target:?}");
        assert!(!dbg.contains("s3cr3t!"), "password leaked in Debug: {dbg}");
        assert!(dbg.contains("<redacted>"), "{dbg}");

        // Non-loopback listen address MUST be rejected (zero-SSRF).
        let remote_facts = DomainFacts {
            graphics: vec![GraphicsFacts {
                kind: "vnc".into(),
                port: Some(5901),
                listen: Some("192.168.122.10".into()),
                password: None,
            }],
            ..Default::default()
        };
        let err = extract_loopback_vnc_target("tl-vm1", &remote_facts).unwrap_err();
        assert_eq!(err.code(), "invalid");
        assert!(err.to_string().contains("non-loopback"));
    }

    #[tokio::test]
    async fn display_geometry_uses_cache_then_loopback_rfb_then_screenshot_fallback() {
        let provider = MockProvider::new(64, 48);
        let cache = DisplayGeometryCache::new();

        // 1. Cache miss with live loopback RFB populates cache without calling screenshot().
        let frame = solid_frame(80, 60, [10, 20, 30]);
        let (addr, _) = spawn_mock_rfb(vec![frame], Some("pass1234")).await;
        let geom = display_geometry_with_rfb(
            &provider,
            "tl-vm1",
            Some(LoopbackVncTarget {
                addr,
                password: Some("pass1234".into()),
            }),
            &cache,
        )
        .await
        .unwrap();
        assert_eq!(geom, DisplayGeometry::from_physical(80, 60));
        assert_eq!(provider.screenshot_calls.load(Ordering::SeqCst), 0);

        // 2. Cache hit returns immediately with zero RFB/screenshot calls.
        let cached = display_geometry_with_rfb(&provider, "tl-vm1", None, &cache)
            .await
            .unwrap();
        assert_eq!(cached, DisplayGeometry::from_physical(80, 60));
        assert_eq!(provider.screenshot_calls.load(Ordering::SeqCst), 0);

        // 3. After invalidation with no VNC, falls back to provider.screenshot() and re-caches.
        cache.invalidate("tl-vm1");
        let fallback = display_geometry_with_rfb(&provider, "tl-vm1", None, &cache)
            .await
            .unwrap();
        assert_eq!(fallback, DisplayGeometry::from_physical(64, 48));
        assert_eq!(provider.screenshot_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            cache.get("tl-vm1"),
            Some(DisplayGeometry::from_physical(64, 48))
        );
    }

    #[tokio::test]
    async fn execute_guest_act_with_rfb_settles_and_returns_screenshot_without_vir_screenshot() {
        let baseline = solid_frame(40, 20, [10, 10, 10]);
        let mut mid = baseline.clone();
        paint_rect(&mut mid, 5, 4, 10, 8, [200, 200, 200]);
        let mut final_settled = mid.clone();
        paint_rect(&mut final_settled, 7, 6, 6, 4, [50, 140, 250]);

        let (addr, captures) = spawn_mock_rfb(
            vec![
                baseline,
                mid,
                final_settled.clone(),
                final_settled.clone(),
                final_settled,
            ],
            Some("vncpass1"),
        )
        .await;

        let provider = MockProvider::new(40, 20);
        let cache = DisplayGeometryCache::new();
        let req = GuestActRequest {
            steps: vec![
                GuestActStep::Click {
                    x: Some(10),
                    y: Some(8),
                    target_ref: None,
                    epoch: None,
                    modifiers: vec!["Shift".into()],
                },
                GuestActStep::Type {
                    text: "ok".into(),
                    delay_ms: Some(0),
                    unicode_mode: None,
                },
                GuestActStep::Sleep { ms: 10 },
            ],
            settle: Some(SettleOptions {
                grace_ms: Some(10),
                poll_ms: Some(10),
                stable_ms: Some(25),
                timeout_ms: Some(1_000),
                threshold: Some(0.002),
            }),
            include_screenshot: true,
            ..Default::default()
        };

        let resp = execute_guest_act_with_rfb(
            &provider,
            "tl-vm1",
            &req,
            Some(LoopbackVncTarget {
                addr,
                password: Some("vncpass1".into()),
            }),
            Some(&cache),
        )
        .await
        .unwrap();

        assert_eq!(resp.steps_executed, 3);
        assert_eq!(resp.failed_step, None);
        assert!(resp.error.is_none());
        // Zero virDomainScreenshot fallback calls: settled RFB frame was reused directly.
        assert_eq!(provider.screenshot_calls.load(Ordering::SeqCst), 0);
        assert!(captures.load(Ordering::Relaxed) >= 3);

        let settle = resp.settle.expect("settle report");
        assert!(settle.settled, "{settle:?}");
        assert!((settle.changed_ratio - 0.1).abs() < 0.005, "{settle:?}");
        assert_eq!(
            settle.changed_bbox,
            Some(CropRegion {
                x: 5,
                y: 4,
                w: 10,
                h: 8,
            })
        );

        let meta = resp.screenshot_meta.expect("screenshot meta");
        assert_eq!((meta.width, meta.height), (40, 20));
        assert_eq!(meta.format, ScreenshotFormat::Png);
        let raw_png = base64::engine::general_purpose::STANDARD
            .decode(resp.screenshot_base64.as_deref().unwrap())
            .unwrap();
        assert_eq!(lab_core::mouse::png_dimensions(&raw_png), Some((40, 20)));
        assert_eq!(
            cache.get("tl-vm1"),
            Some(DisplayGeometry::from_physical(40, 20))
        );
    }

    #[tokio::test]
    async fn execute_guest_act_fails_fast_releases_inputs_and_attaches_failure_screenshot() {
        let frame = solid_frame(32, 24, [30, 30, 30]);
        let (addr, _) = spawn_mock_rfb(vec![frame], None).await;

        let mut provider = MockProvider::new(32, 24);
        provider.fail_mouse_call = Some(0);

        let req = GuestActRequest {
            steps: vec![
                GuestActStep::Key {
                    keys: vec!["Enter".into()],
                    delay_ms: Some(0),
                },
                GuestActStep::Click {
                    x: Some(10),
                    y: Some(10),
                    target_ref: None,
                    epoch: None,
                    modifiers: vec![],
                },
                GuestActStep::Type {
                    text: "never".into(),
                    delay_ms: Some(0),
                    unicode_mode: None,
                },
            ],
            settle: Some(SettleOptions::default()),
            include_screenshot: true,
            ..Default::default()
        };

        let resp = execute_guest_act_with_rfb(
            &provider,
            "tl-vm1",
            &req,
            Some(LoopbackVncTarget {
                addr,
                password: None,
            }),
            None,
        )
        .await
        .unwrap();

        assert_eq!(resp.steps_executed, 1);
        assert_eq!(resp.failed_step, Some(1));
        assert!(
            resp.error
                .as_deref()
                .unwrap()
                .contains("simulated QMP mouse failure")
        );
        // Step 2 ("never") was not executed.
        assert_eq!(provider.key_seqs.lock().unwrap().len(), 1);
        // release_all_inputs was invoked on failure.
        assert!(provider.release_calls.load(Ordering::SeqCst) >= 1);
        // Failure screenshot was still captured over RFB.
        assert!(resp.screenshot_base64.is_some());
        assert_eq!(provider.screenshot_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn execute_guest_act_falls_back_cleanly_when_vnc_is_unavailable() {
        let provider = MockProvider::new(64, 48);
        let cache = DisplayGeometryCache::new();
        let req = GuestActRequest {
            steps: vec![
                GuestActStep::Key {
                    keys: vec!["Enter".into()],
                    delay_ms: Some(0),
                },
                GuestActStep::Sleep { ms: 5 },
            ],
            settle: Some(SettleOptions::default()),
            include_screenshot: true,
            ..Default::default()
        };

        let resp = execute_guest_act_with_rfb(&provider, "tl-vm1", &req, None, Some(&cache))
            .await
            .unwrap();

        assert_eq!(resp.steps_executed, 2);
        assert_eq!(resp.failed_step, None);
        assert!(resp.settle.is_none());
        assert!(resp.screenshot_base64.is_some());
        assert_eq!(provider.screenshot_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            cache.get("tl-vm1"),
            Some(DisplayGeometry::from_physical(64, 48))
        );
    }
}
