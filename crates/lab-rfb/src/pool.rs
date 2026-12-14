//! Per-VM cached loopback RFB session pool shared by `lab-libvirt` and `lab-tart`.
//!
//! Centralizes connection reuse, endpoint-change eviction, single idempotent reconnect retry on
//! stale sockets, display geometry caching, HID input injection, and `execute_guest_act` settle
//! execution without duplicating session management across hypervisor crates.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use lab_core::{
    CuaProvider, DisplayGeometry, GuestActRequest, GuestActResponse, KeyChordStep, LabError,
    LabResult, MouseStep, SettleOptions, SettleReport,
};

use crate::RfbError;
use crate::act::{RfbActSession, execute_guest_act_with_rfb_session};
use crate::client::{DEFAULT_RFB_IO_TIMEOUT, RfbClient};
use crate::diff::{wait_for_visual_settle, wait_for_visual_settle_from};
use crate::frame::RgbFrame;
use crate::keysym::chord_to_keysyms;

struct CachedRfbSession {
    endpoint: SocketAddr,
    client: RfbClient,
}

type RfbSlot = Arc<tokio::sync::Mutex<Option<CachedRfbSession>>>;

enum PoolCmd<'a> {
    Geometry,
    CaptureRgb,
    CapturePng,
    KeyChord {
        keycodes: &'a [u32],
        hold: Duration,
    },
    KeyChordSteps {
        steps: &'a [KeyChordStep],
        default_hold: Duration,
        default_delay: Duration,
    },
    MouseSteps(&'a [MouseStep]),
    WaitSettle {
        baseline: Option<&'a RgbFrame>,
        opts: &'a SettleOptions,
    },
}

enum PoolOut {
    Geometry((u32, u32)),
    Rgb(RgbFrame),
    Png(Vec<u8>),
    Settled(RgbFrame, SettleReport),
    Unit,
}

impl PoolCmd<'_> {
    const fn is_idempotent(&self) -> bool {
        matches!(
            self,
            Self::Geometry | Self::CaptureRgb | Self::CapturePng | Self::WaitSettle { .. }
        )
    }

    async fn execute(&self, client: &mut RfbClient) -> Result<PoolOut, RfbError> {
        match *self {
            Self::Geometry => Ok(PoolOut::Geometry(client.framebuffer_dimensions())),
            Self::CaptureRgb => client.capture_rgb_frame().await.map(PoolOut::Rgb),
            Self::CapturePng => client.capture_png().await.map(PoolOut::Png),
            Self::KeyChord { keycodes, hold } => client
                .send_key_chord(keycodes, hold)
                .await
                .map(|()| PoolOut::Unit),
            Self::KeyChordSteps {
                steps,
                default_hold,
                default_delay,
            } => client
                .send_key_chord_steps(steps, default_hold, default_delay)
                .await
                .map(|()| PoolOut::Unit),
            Self::MouseSteps(steps) => client.send_mouse_steps(steps).await.map(|()| PoolOut::Unit),
            Self::WaitSettle { baseline, opts } => {
                let (frame, report) = if let Some(base) = baseline {
                    wait_for_visual_settle_from(client, Some(base), opts).await?
                } else {
                    wait_for_visual_settle(client, opts).await?
                };
                Ok(PoolOut::Settled(frame, report))
            }
        }
    }
}

/// Per-VM cached loopback [`RfbClient`] pool and display geometry cache.
///
/// Callers MUST enforce ADR-0003 instance ownership and resolve an authoritative loopback VNC
/// `(addr, password)` from their hypervisor state before invoking pool methods.
#[derive(Default)]
pub struct RfbSessionPool {
    sessions: Mutex<HashMap<String, RfbSlot>>,
    geometry: Mutex<HashMap<String, DisplayGeometry>>,
    connect_timeout: Duration,
}

impl RfbSessionPool {
    /// Construct a new [`RfbSessionPool`] using [`DEFAULT_RFB_IO_TIMEOUT`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_timeout(DEFAULT_RFB_IO_TIMEOUT)
    }

    /// Construct a new [`RfbSessionPool`] with a custom loopback connect timeout.
    #[must_use]
    pub fn with_timeout(connect_timeout: Duration) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            geometry: Mutex::new(HashMap::new()),
            connect_timeout,
        }
    }

    fn slot(&self, vm: &str) -> RfbSlot {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(vm.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None)))
            .clone()
    }

    /// Look up cached display geometry for `vm`.
    pub fn cached_geometry(&self, vm: &str) -> Option<DisplayGeometry> {
        self.geometry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(vm)
            .copied()
    }

    /// Cache physical display dimensions `(width, height)` for `vm` (ignores zero dimensions).
    pub fn cache_physical_geometry(&self, vm: &str, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.geometry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(vm.to_owned(), DisplayGeometry::from_physical(width, height));
    }

    /// Synchronously evict any cached session handle and display geometry for `vm`.
    pub fn invalidate_sync(&self, vm: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(vm);
        self.geometry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(vm);
    }

    /// Evict and immediately close any cached RFB session and display geometry for `vm`.
    pub async fn invalidate(&self, vm: &str) {
        let slot = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(vm);
        self.geometry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(vm);
        if let Some(slot) = slot {
            let mut guard = slot.lock().await;
            *guard = None;
        }
    }

    async fn run_at(
        &self,
        vm: &str,
        addr: SocketAddr,
        password: Option<&str>,
        cmd: &PoolCmd<'_>,
    ) -> LabResult<PoolOut> {
        let slot = self.slot(vm);
        let mut guard = slot.lock().await;

        let mut reused = false;
        let needs_connect = match guard.as_ref() {
            Some(sess) if sess.endpoint == addr => {
                reused = true;
                false
            }
            _ => true,
        };
        if needs_connect {
            *guard = None;
            let client = RfbClient::connect_loopback(addr, password, self.connect_timeout)
                .await
                .map_err(RfbError::into_lab_error)?;
            let (w, h) = client.framebuffer_dimensions();
            self.cache_physical_geometry(vm, w, h);
            *guard = Some(CachedRfbSession {
                endpoint: addr,
                client,
            });
        }

        let Some(sess) = guard.as_mut() else {
            return Err(LabError::backend("RFB session unexpectedly missing", None));
        };
        match cmd.execute(&mut sess.client).await {
            Ok(val) => Ok(val),
            Err(err) if reused && err.is_transport_error() && cmd.is_idempotent() => {
                *guard = None;
                let mut client = RfbClient::connect_loopback(addr, password, self.connect_timeout)
                    .await
                    .map_err(RfbError::into_lab_error)?;
                let (w, h) = client.framebuffer_dimensions();
                self.cache_physical_geometry(vm, w, h);
                match cmd.execute(&mut client).await {
                    Ok(val) => {
                        *guard = Some(CachedRfbSession {
                            endpoint: addr,
                            client,
                        });
                        Ok(val)
                    }
                    Err(retry_err) => Err(retry_err.into_lab_error()),
                }
            }
            Err(err) => {
                if err.is_transport_error() {
                    *guard = None;
                }
                Err(err.into_lab_error())
            }
        }
    }

    /// Query display geometry for `vm`, using the per-VM cache first or probing via RFB handshake.
    pub async fn display_geometry(
        &self,
        vm: &str,
        addr: SocketAddr,
        password: Option<&str>,
    ) -> LabResult<DisplayGeometry> {
        if let Some(cached) = self.cached_geometry(vm) {
            return Ok(cached);
        }
        match self.run_at(vm, addr, password, &PoolCmd::Geometry).await? {
            PoolOut::Geometry((w, h)) if w > 0 && h > 0 => {
                let geom = DisplayGeometry::from_physical(w, h);
                self.cache_physical_geometry(vm, w, h);
                Ok(geom)
            }
            _ => Err(LabError::backend(
                "RFB server reported zero display dimensions",
                None,
            )),
        }
    }

    /// Capture a raw 8-bit RGB framebuffer over loopback RFB.
    pub async fn capture_rgb(
        &self,
        vm: &str,
        addr: SocketAddr,
        password: Option<&str>,
    ) -> LabResult<RgbFrame> {
        match self
            .run_at(vm, addr, password, &PoolCmd::CaptureRgb)
            .await?
        {
            PoolOut::Rgb(frame) => {
                self.cache_physical_geometry(vm, frame.width, frame.height);
                Ok(frame)
            }
            _ => Err(LabError::backend("unexpected RFB frame result", None)),
        }
    }

    /// Capture a lossless PNG screenshot over loopback RFB.
    pub async fn capture_png(
        &self,
        vm: &str,
        addr: SocketAddr,
        password: Option<&str>,
    ) -> LabResult<Vec<u8>> {
        match self
            .run_at(vm, addr, password, &PoolCmd::CapturePng)
            .await?
        {
            PoolOut::Png(png) => {
                if let Some((w, h)) = lab_core::mouse::png_dimensions(&png) {
                    self.cache_physical_geometry(vm, w, h);
                }
                Ok(png)
            }
            _ => Err(LabError::backend("unexpected RFB PNG result", None)),
        }
    }

    /// Press and release one Linux evdev key chord over loopback RFB.
    pub async fn send_key_chord(
        &self,
        vm: &str,
        addr: SocketAddr,
        password: Option<&str>,
        keycodes: &[u32],
        hold: Duration,
    ) -> LabResult<()> {
        if keycodes.is_empty() {
            return Ok(());
        }
        chord_to_keysyms(keycodes).map_err(RfbError::into_lab_error)?;
        let _ = self
            .run_at(vm, addr, password, &PoolCmd::KeyChord { keycodes, hold })
            .await?;
        Ok(())
    }

    /// Execute a sequence of [`KeyChordStep`]s over loopback RFB.
    pub async fn send_key_sequence(
        &self,
        vm: &str,
        addr: SocketAddr,
        password: Option<&str>,
        steps: &[KeyChordStep],
        default_hold: Duration,
        default_delay: Duration,
    ) -> LabResult<()> {
        if steps.is_empty() {
            return Ok(());
        }
        for step in steps {
            if !step.keycodes.is_empty() {
                chord_to_keysyms(&step.keycodes).map_err(RfbError::into_lab_error)?;
            }
        }
        let _ = self
            .run_at(
                vm,
                addr,
                password,
                &PoolCmd::KeyChordSteps {
                    steps,
                    default_hold,
                    default_delay,
                },
            )
            .await?;
        Ok(())
    }

    /// Execute a sequence of [`MouseStep`]s over loopback RFB.
    pub async fn send_mouse_sequence(
        &self,
        vm: &str,
        addr: SocketAddr,
        password: Option<&str>,
        steps: &[MouseStep],
    ) -> LabResult<()> {
        if steps.is_empty() {
            return Ok(());
        }
        let _ = self
            .run_at(vm, addr, password, &PoolCmd::MouseSteps(steps))
            .await?;
        Ok(())
    }

    /// Release all held keys and pointer buttons on any cached RFB session for `vm`.
    pub async fn release_all_inputs(&self, vm: &str) -> LabResult<()> {
        let slot = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(vm)
            .cloned();
        if let Some(slot) = slot {
            let mut guard = slot.lock().await;
            if let Some(sess) = guard.as_mut()
                && let Err(err) = sess.client.release_all_inputs().await
            {
                if err.is_transport_error() {
                    *guard = None;
                }
                return Err(err.into_lab_error());
            }
        }
        Ok(())
    }

    /// Wait for visual settle on `vm` over loopback RFB.
    pub async fn wait_settle(
        &self,
        vm: &str,
        addr: SocketAddr,
        password: Option<&str>,
        baseline: Option<&RgbFrame>,
        opts: &SettleOptions,
    ) -> LabResult<(RgbFrame, SettleReport)> {
        match self
            .run_at(vm, addr, password, &PoolCmd::WaitSettle { baseline, opts })
            .await?
        {
            PoolOut::Settled(frame, report) => {
                self.cache_physical_geometry(vm, frame.width, frame.height);
                Ok((frame, report))
            }
            _ => Err(LabError::backend("unexpected RFB settle result", None)),
        }
    }

    /// Execute a batched [`GuestActRequest`] using `provider` for input steps and this pool for
    /// visual-settle polling and lossless PNG capture.
    pub async fn execute_guest_act<P: CuaProvider + ?Sized>(
        &self,
        provider: &P,
        vm: &str,
        addr: SocketAddr,
        password: Option<&str>,
        req: &GuestActRequest,
    ) -> LabResult<GuestActResponse> {
        let mut session = PooledRfbActSession {
            pool: self,
            vm,
            addr,
            password,
        };
        execute_guest_act_with_rfb_session(provider, vm, req, &mut session).await
    }
}

struct PooledRfbActSession<'a> {
    pool: &'a RfbSessionPool,
    vm: &'a str,
    addr: SocketAddr,
    password: Option<&'a str>,
}

impl RfbActSession for PooledRfbActSession<'_> {
    fn initial_dimensions(&self) -> Option<(u32, u32)> {
        self.pool
            .cached_geometry(self.vm)
            .map(|g| (g.width, g.height))
    }

    fn on_observed_dimensions(&mut self, width: u32, height: u32) {
        self.pool.cache_physical_geometry(self.vm, width, height);
    }

    async fn capture_rgb_frame(&mut self) -> LabResult<RgbFrame> {
        self.pool
            .capture_rgb(self.vm, self.addr, self.password)
            .await
    }

    async fn wait_settle(
        &mut self,
        baseline: Option<&RgbFrame>,
        opts: &SettleOptions,
    ) -> LabResult<(RgbFrame, SettleReport)> {
        self.pool
            .wait_settle(self.vm, self.addr, self.password, baseline, opts)
            .await
    }
}
