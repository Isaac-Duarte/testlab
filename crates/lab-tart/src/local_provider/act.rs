//! Batched `execute_guest_act` macro execution with loopback RFB visual-settle gating for
//! [`LocalTartProvider`].

use lab_core::{
    GuestActRequest, GuestActResponse, LabError, LabResult, ScreenshotFormat, SettleOptions,
    SettleReport,
};
use lab_rfb::{RfbActSession, RgbFrame, execute_guest_act_with_rfb_session};

use super::LocalTartProvider;
use super::rfb_session::{RfbCommand, RfbCommandOutput};

struct TartRfbSession<'a> {
    provider: &'a LocalTartProvider,
    backend_ref: &'a str,
}

impl RfbActSession for TartRfbSession<'_> {
    async fn capture_rgb_frame(&mut self) -> LabResult<RgbFrame> {
        self.provider.capture_rgb_frame(self.backend_ref).await
    }

    async fn wait_settle(
        &mut self,
        baseline: Option<&RgbFrame>,
        opts: &SettleOptions,
    ) -> LabResult<(RgbFrame, SettleReport)> {
        match self
            .provider
            .run_rfb(self.backend_ref, RfbCommand::WaitSettle { baseline, opts })
            .await?
        {
            RfbCommandOutput::Settled(frame, report) => Ok((frame, report)),
            _ => Err(LabError::backend("unexpected RFB settle result", None)),
        }
    }
}

impl LocalTartProvider {
    pub(super) async fn execute_guest_act_impl(
        &self,
        backend_ref: &str,
        req: &GuestActRequest,
    ) -> LabResult<GuestActResponse> {
        self.verify_instance_ownership(backend_ref).await?;

        let mut session = TartRfbSession {
            provider: self,
            backend_ref,
        };
        let resp = execute_guest_act_with_rfb_session(self, backend_ref, req, &mut session).await?;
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
