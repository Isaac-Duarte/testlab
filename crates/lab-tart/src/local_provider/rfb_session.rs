//! Per-VM cached loopback RFB session management, zero-TCC screenshot capture, display geometry,
//! keyboard/mouse input injection, and batched `execute_guest_act` for [`LocalTartProvider`].

use std::net::SocketAddr;
use std::time::Duration;

use lab_core::{
    DisplayGeometry, GuestActRequest, GuestActResponse, KeyChordStep, LabError, LabResult,
    MouseStep, ScreenshotFormat,
};

use super::LocalTartProvider;
use crate::RpcError;

#[cfg(not(test))]
const DEFAULT_KEY_HOLD: Duration = Duration::from_millis(25);
#[cfg(test)]
const DEFAULT_KEY_HOLD: Duration = Duration::ZERO;

impl LocalTartProvider {
    pub(super) async fn invalidate_rfb_session(&self, backend_ref: &str) {
        self.rfb_pool.invalidate(backend_ref).await;
    }

    fn resolve_loopback_vnc_after_ownership(
        &self,
        backend_ref: &str,
    ) -> LabResult<(SocketAddr, Option<String>)> {
        let (addr, password) = self
            .runner
            .active_vnc(backend_ref)
            .map_err(RpcError::into_lab_error)?
            .ok_or_else(|| {
                LabError::conflict(
                    format!("{backend_ref} has no active VNC listener"),
                    Some("Restart the macOS machine so lab-node can supervise its VNC server."),
                )
            })?;
        if !addr.ip().is_loopback() {
            return Err(LabError::invalid(
                format!(
                    "Refusing to dial non-loopback Tart VNC address {} for '{backend_ref}'",
                    addr.ip()
                ),
                None,
            ));
        }
        Ok((addr, Some(password)))
    }

    async fn resolve_owned_vnc(
        &self,
        backend_ref: &str,
    ) -> LabResult<(SocketAddr, Option<String>)> {
        self.verify_instance_ownership(backend_ref).await?;
        self.resolve_loopback_vnc_after_ownership(backend_ref)
    }

    pub(super) async fn rfb_screenshot(&self, backend_ref: &str) -> LabResult<Vec<u8>> {
        self.verify_instance_ownership(backend_ref).await?;
        match self.resolve_loopback_vnc_after_ownership(backend_ref) {
            Ok((addr, pw)) => {
                match self
                    .rfb_pool
                    .capture_png(backend_ref, addr, pw.as_deref())
                    .await
                {
                    Ok(png) => return Ok(png),
                    Err(err) => tracing::debug!(
                        vm = %backend_ref,
                        error = %err,
                        "loopback RFB screenshot failed; falling back to guest screencapture"
                    ),
                }
            }
            Err(err @ LabError::Invalid { .. }) => return Err(err),
            Err(err) => tracing::debug!(
                vm = %backend_ref,
                error = %err,
                "loopback VNC unavailable for screenshot; falling back to guest screencapture"
            ),
        }
        self.runner
            .screenshot(backend_ref)
            .await
            .map_err(RpcError::into_lab_error)
    }

    pub(super) async fn rfb_send_key(&self, backend_ref: &str, keycodes: &[u32]) -> LabResult<()> {
        if keycodes.is_empty() {
            return self.verify_instance_ownership(backend_ref).await;
        }
        let (addr, pw) = self.resolve_owned_vnc(backend_ref).await?;
        self.rfb_pool
            .send_key_chord(backend_ref, addr, pw.as_deref(), keycodes, DEFAULT_KEY_HOLD)
            .await
    }

    pub(super) async fn rfb_send_key_sequence(
        &self,
        backend_ref: &str,
        steps: &[KeyChordStep],
        default_delay_ms: u32,
    ) -> LabResult<()> {
        if steps.is_empty() {
            return self.verify_instance_ownership(backend_ref).await;
        }
        let (addr, pw) = self.resolve_owned_vnc(backend_ref).await?;
        self.rfb_pool
            .send_key_sequence(
                backend_ref,
                addr,
                pw.as_deref(),
                steps,
                DEFAULT_KEY_HOLD,
                Duration::from_millis(u64::from(default_delay_ms)),
            )
            .await
    }

    pub(super) async fn rfb_send_mouse_sequence(
        &self,
        backend_ref: &str,
        steps: &[MouseStep],
    ) -> LabResult<()> {
        if steps.is_empty() {
            return self.verify_instance_ownership(backend_ref).await;
        }
        let (addr, pw) = self.resolve_owned_vnc(backend_ref).await?;
        self.rfb_pool
            .send_mouse_sequence(backend_ref, addr, pw.as_deref(), steps)
            .await
    }

    pub(super) async fn rfb_display_geometry(
        &self,
        backend_ref: &str,
    ) -> LabResult<DisplayGeometry> {
        self.verify_instance_ownership(backend_ref).await?;
        match self.resolve_loopback_vnc_after_ownership(backend_ref) {
            Ok((addr, pw)) => {
                match self
                    .rfb_pool
                    .display_geometry(backend_ref, addr, pw.as_deref())
                    .await
                {
                    Ok(geom) => return Ok(geom),
                    Err(err) => tracing::debug!(
                        vm = %backend_ref,
                        error = %err,
                        "loopback RFB geometry failed; falling back to PNG screenshot IHDR"
                    ),
                }
            }
            Err(err @ LabError::Invalid { .. }) => return Err(err),
            Err(_) => {}
        }
        let png = self
            .runner
            .screenshot(backend_ref)
            .await
            .map_err(RpcError::into_lab_error)?;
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
        self.rfb_pool.release_all_inputs(backend_ref).await
    }

    pub(super) async fn execute_guest_act_impl(
        &self,
        backend_ref: &str,
        req: &GuestActRequest,
    ) -> LabResult<GuestActResponse> {
        let (addr, pw) = self.resolve_owned_vnc(backend_ref).await?;
        let resp = self
            .rfb_pool
            .execute_guest_act(self, backend_ref, addr, pw.as_deref(), req)
            .await?;
        if resp.screenshot_base64.is_some()
            && let Some(requested_format) = req.format
            && requested_format != ScreenshotFormat::Png
        {
            tracing::debug!(
                vm = %backend_ref,
                ?requested_format,
                "returning lossless PNG from Tart worker for controller transcoding"
            );
        }
        Ok(resp)
    }
}
