//! Physical USB Wi-Fi passthrough commands for `labctl wifi`.

use lab_core::AttachWifiRequest;

use super::Context;
use crate::cli::args::WifiCommand;
use crate::client::ClientError;
use crate::render;

pub(crate) async fn run(ctx: &mut Context<'_>, cmd: WifiCommand) -> Result<(), ClientError> {
    match cmd {
        WifiCommand::Adapters => {
            let opts = ctx.client.api().wifi_adapters().await?;
            ctx.emit(&opts, render::wifi_options(&opts));
        }
        WifiCommand::Get { machine } => {
            let m = ctx.client.api().resolve(&machine).await?;
            let state = ctx.client.api().get_wifi(m.id).await?;
            ctx.emit(&state, render::wifi_state(&m.name, &state));
        }
        WifiCommand::Attach { machine, adapter } => {
            let m = ctx.client.api().resolve(&machine).await?;
            let req = AttachWifiRequest {
                adapter_id: adapter
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            };
            let state = ctx.client.api().attach_wifi(m.id, &req).await?;
            ctx.emit(&state, render::wifi_state(&m.name, &state));
        }
        WifiCommand::Detach { machine } => {
            let m = ctx.client.api().resolve(&machine).await?;
            let state = ctx.client.api().detach_wifi(m.id).await?;
            ctx.emit(&state, render::wifi_state(&m.name, &state));
        }
    }
    Ok(())
}
