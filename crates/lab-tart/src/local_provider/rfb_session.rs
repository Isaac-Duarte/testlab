//! Per-VM cached loopback RFB session management, zero-TCC screenshot capture, display geometry,
//! and keyboard/mouse input injection for [`LocalTartProvider`].

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use lab_core::{
    DisplayGeometry, KeyChordStep, LabError, LabResult, MouseInputEvent, MouseStep, SettleOptions,
    SettleReport,
};
use lab_rfb::{
    DEFAULT_RFB_IO_TIMEOUT, RfbClient, RfbError, RfbMouseAction, RgbFrame, chord_to_keysyms,
    wait_for_visual_settle, wait_for_visual_settle_from,
};

use super::{LocalTartProvider, tart_err_to_lab};
use crate::lock_unpoison;

#[cfg(not(test))]
const DEFAULT_KEY_HOLD: Duration = Duration::from_millis(25);
#[cfg(test)]
const DEFAULT_KEY_HOLD: Duration = Duration::ZERO;

pub(super) struct CachedRfbSession {
    endpoint: SocketAddr,
    client: RfbClient,
}

pub(super) type RfbSlot = Arc<tokio::sync::Mutex<Option<CachedRfbSession>>>;

pub(super) enum RfbCommand<'a> {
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
    MouseEvents(&'a [MouseInputEvent]),
    MouseSteps(&'a [MouseStep]),
    MouseAction(&'a RfbMouseAction),
    WaitSettle {
        baseline: Option<&'a RgbFrame>,
        opts: &'a SettleOptions,
    },
}

pub(super) enum RfbCommandOutput {
    Geometry((u32, u32)),
    Rgb(RgbFrame),
    Png(Vec<u8>),
    Settled(RgbFrame, SettleReport),
    Unit,
}

impl RfbCommand<'_> {
    async fn execute(&self, client: &mut RfbClient) -> Result<RfbCommandOutput, RfbError> {
        match *self {
            Self::Geometry => Ok(RfbCommandOutput::Geometry(client.framebuffer_dimensions())),
            Self::CaptureRgb => client.capture_rgb_frame().await.map(RfbCommandOutput::Rgb),
            Self::CapturePng => client.capture_png().await.map(RfbCommandOutput::Png),
            Self::KeyChord { keycodes, hold } => client
                .send_key_chord(keycodes, hold)
                .await
                .map(|()| RfbCommandOutput::Unit),
            Self::KeyChordSteps {
                steps,
                default_hold,
                default_delay,
            } => client
                .send_key_chord_steps(steps, default_hold, default_delay)
                .await
                .map(|()| RfbCommandOutput::Unit),
            Self::MouseEvents(events) => client
                .send_mouse_events(events)
                .await
                .map(|()| RfbCommandOutput::Unit),
            Self::MouseSteps(steps) => client
                .send_mouse_steps(steps)
                .await
                .map(|()| RfbCommandOutput::Unit),
            Self::MouseAction(action) => client
                .send_mouse_action(action)
                .await
                .map(|()| RfbCommandOutput::Unit),
            Self::WaitSettle { baseline, opts } => {
                let (frame, report) = if let Some(base) = baseline {
                    wait_for_visual_settle_from(client, Some(base), opts).await?
                } else {
                    wait_for_visual_settle(client, opts).await?
                };
                Ok(RfbCommandOutput::Settled(frame, report))
            }
        }
    }
}

impl LocalTartProvider {
    fn rfb_slot(&self, backend_ref: &str) -> RfbSlot {
        let mut map = lock_unpoison(&self.rfb_sessions);
        map.entry(backend_ref.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None)))
            .clone()
    }

    pub(super) async fn invalidate_rfb_session(&self, backend_ref: &str) {
        let slot = lock_unpoison(&self.rfb_sessions).remove(backend_ref);
        if let Some(slot) = slot {
            let mut guard = slot.lock().await;
            *guard = None;
        }
    }

    async fn resolve_loopback_vnc_after_ownership(
        &self,
        backend_ref: &str,
    ) -> LabResult<(SocketAddr, Option<String>)> {
        let addr = self
            .runner
            .vnc_endpoint(backend_ref)
            .await
            .map_err(tart_err_to_lab)?;
        if !addr.ip().is_loopback() {
            return Err(LabError::invalid(
                format!(
                    "Refusing to dial non-loopback Tart VNC address {} for '{backend_ref}'",
                    addr.ip()
                ),
                None,
            ));
        }
        let info = self
            .runner
            .console_info(backend_ref)
            .await
            .map_err(tart_err_to_lab)?;
        Ok((addr, info.password))
    }

    pub(super) async fn run_rfb(
        &self,
        backend_ref: &str,
        cmd: RfbCommand<'_>,
    ) -> LabResult<RfbCommandOutput> {
        self.verify_instance_ownership(backend_ref).await?;
        let (addr, password) = self
            .resolve_loopback_vnc_after_ownership(backend_ref)
            .await?;
        self.run_rfb_at(backend_ref, addr, password.as_deref(), &cmd)
            .await
    }

    async fn run_rfb_at(
        &self,
        backend_ref: &str,
        addr: SocketAddr,
        password: Option<&str>,
        cmd: &RfbCommand<'_>,
    ) -> LabResult<RfbCommandOutput> {
        let slot = self.rfb_slot(backend_ref);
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
            let client = RfbClient::connect_loopback(addr, password, DEFAULT_RFB_IO_TIMEOUT)
                .await
                .map_err(RfbError::into_lab_error)?;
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
            Err(err) if reused && err.is_transport_error() => {
                tracing::debug!(
                    vm = %backend_ref,
                    error = %err,
                    "stale loopback RFB session failed; reconnecting once"
                );
                *guard = None;
                let mut client =
                    RfbClient::connect_loopback(addr, password, DEFAULT_RFB_IO_TIMEOUT)
                        .await
                        .map_err(RfbError::into_lab_error)?;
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

    /// Capture the running VM's raw 8-bit RGB framebuffer over loopback RFB (for visual-settle
    /// diffing and lossless encoding).
    pub async fn capture_rgb_frame(&self, backend_ref: &str) -> LabResult<RgbFrame> {
        match self.run_rfb(backend_ref, RfbCommand::CaptureRgb).await? {
            RfbCommandOutput::Rgb(frame) => Ok(frame),
            _ => Err(LabError::backend("unexpected RFB frame result", None)),
        }
    }

    /// Execute a high-level pixel-space [`RfbMouseAction`] (`Click`, `DoubleClick`, `Drag`,
    /// `Scroll`, etc.) over loopback RFB.
    pub async fn send_mouse_action(
        &self,
        backend_ref: &str,
        action: &RfbMouseAction,
    ) -> LabResult<()> {
        let _ = self
            .run_rfb(backend_ref, RfbCommand::MouseAction(action))
            .await?;
        Ok(())
    }

    pub(super) async fn rfb_screenshot(&self, backend_ref: &str) -> LabResult<Vec<u8>> {
        self.verify_instance_ownership(backend_ref).await?;

        // Primary zero-TCC path: capture directly from the VM's authoritative loopback RFB server.
        match self.resolve_loopback_vnc_after_ownership(backend_ref).await {
            Ok((addr, password)) => {
                match self
                    .run_rfb_at(
                        backend_ref,
                        addr,
                        password.as_deref(),
                        &RfbCommand::CapturePng,
                    )
                    .await
                {
                    Ok(RfbCommandOutput::Png(png)) => return Ok(png),
                    Ok(_) => {}
                    Err(rfb_err) => {
                        tracing::debug!(
                            vm = %backend_ref,
                            error = %rfb_err,
                            "loopback RFB screenshot failed; falling back to guest screencapture"
                        );
                    }
                }
            }
            Err(vnc_err) => {
                // Never silently fall back on an explicit SSRF / non-loopback rejection.
                if matches!(vnc_err, LabError::Invalid { .. }) {
                    return Err(vnc_err);
                }
                tracing::debug!(
                    vm = %backend_ref,
                    error = %vnc_err,
                    "loopback VNC unavailable for screenshot; falling back to guest screencapture"
                );
            }
        }

        self.runner
            .screenshot(backend_ref)
            .await
            .map_err(tart_err_to_lab)
    }

    pub(super) async fn rfb_send_key(&self, backend_ref: &str, keycodes: &[u32]) -> LabResult<()> {
        if keycodes.is_empty() {
            self.verify_instance_ownership(backend_ref).await?;
            return Ok(());
        }
        chord_to_keysyms(keycodes).map_err(RfbError::into_lab_error)?;
        let _ = self
            .run_rfb(
                backend_ref,
                RfbCommand::KeyChord {
                    keycodes,
                    hold: DEFAULT_KEY_HOLD,
                },
            )
            .await?;
        Ok(())
    }

    pub(super) async fn rfb_send_mouse(
        &self,
        backend_ref: &str,
        events: &[MouseInputEvent],
    ) -> LabResult<()> {
        if events.is_empty() {
            self.verify_instance_ownership(backend_ref).await?;
            return Ok(());
        }
        let _ = self
            .run_rfb(backend_ref, RfbCommand::MouseEvents(events))
            .await?;
        Ok(())
    }

    pub(super) async fn rfb_send_key_sequence(
        &self,
        backend_ref: &str,
        steps: &[KeyChordStep],
        default_delay_ms: u32,
    ) -> LabResult<()> {
        if steps.is_empty() {
            self.verify_instance_ownership(backend_ref).await?;
            return Ok(());
        }
        for step in steps {
            if !step.keycodes.is_empty() {
                chord_to_keysyms(&step.keycodes).map_err(RfbError::into_lab_error)?;
            }
        }
        let _ = self
            .run_rfb(
                backend_ref,
                RfbCommand::KeyChordSteps {
                    steps,
                    default_hold: DEFAULT_KEY_HOLD,
                    default_delay: Duration::from_millis(u64::from(default_delay_ms)),
                },
            )
            .await?;
        Ok(())
    }

    pub(super) async fn rfb_send_mouse_sequence(
        &self,
        backend_ref: &str,
        steps: &[MouseStep],
    ) -> LabResult<()> {
        if steps.is_empty() {
            self.verify_instance_ownership(backend_ref).await?;
            return Ok(());
        }
        let _ = self
            .run_rfb(backend_ref, RfbCommand::MouseSteps(steps))
            .await?;
        Ok(())
    }

    pub(super) async fn rfb_display_geometry(
        &self,
        backend_ref: &str,
    ) -> LabResult<DisplayGeometry> {
        self.verify_instance_ownership(backend_ref).await?;
        match self.resolve_loopback_vnc_after_ownership(backend_ref).await {
            Ok((addr, password)) => {
                match self
                    .run_rfb_at(
                        backend_ref,
                        addr,
                        password.as_deref(),
                        &RfbCommand::Geometry,
                    )
                    .await
                {
                    Ok(RfbCommandOutput::Geometry((w, h))) => {
                        return Ok(DisplayGeometry::from_physical(w, h));
                    }
                    Ok(_) => {}
                    Err(rfb_err) => {
                        tracing::debug!(
                            vm = %backend_ref,
                            error = %rfb_err,
                            "loopback RFB geometry failed; falling back to PNG screenshot IHDR"
                        );
                    }
                }
            }
            Err(vnc_err) => {
                if matches!(vnc_err, LabError::Invalid { .. }) {
                    return Err(vnc_err);
                }
            }
        }

        let png = self
            .runner
            .screenshot(backend_ref)
            .await
            .map_err(tart_err_to_lab)?;
        let (w, h) = lab_core::mouse::png_dimensions(&png).ok_or_else(|| {
            LabError::backend(
                "Couldn't determine display geometry from screenshot PNG header",
                None,
            )
        })?;
        Ok(DisplayGeometry::from_physical(w, h))
    }

    pub(super) async fn rfb_release_all_inputs(&self, backend_ref: &str) -> LabResult<()> {
        self.verify_instance_ownership(backend_ref).await?;
        let slot = {
            let map = lock_unpoison(&self.rfb_sessions);
            map.get(backend_ref).cloned()
        };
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
}
