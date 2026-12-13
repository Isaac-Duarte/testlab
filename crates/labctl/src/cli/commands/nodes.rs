//! Read-only distributed compute node inspection subcommands (`labctl node list|inspect|metrics`).

use super::Context;
use crate::cli::args::NodeCommand;
use crate::client::ClientError;
use crate::render;

pub(crate) async fn run(ctx: &mut Context<'_>, command: NodeCommand) -> Result<(), ClientError> {
    match command {
        NodeCommand::List => {
            let ns = ctx.client.api().nodes().await?;
            ctx.emit(&ns, render::nodes(&ns));
        }
        NodeCommand::Inspect { id } => {
            let (n, raw) = ctx.client.node(&id).await?;
            ctx.emit(&raw, render::node_detail(&n));
        }
        NodeCommand::Metrics { id, limit } => {
            let (history, raw) = ctx.client.node_metrics(&id, limit).await?;
            ctx.emit(&raw, render::node_metrics(&history));
        }
    }
    Ok(())
}
