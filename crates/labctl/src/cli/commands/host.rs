//! Host-level and operator commands: `me`, `capacity`, `nodes`, `groups`, `catalog`, `images`,
//! and `jobs`.

use super::Context;
use crate::client::ClientError;
use crate::render;

pub(crate) async fn me(ctx: &mut Context<'_>) -> Result<(), ClientError> {
    let u = ctx.client.api().me().await?;
    ctx.emit(&u, render::user(&u));
    Ok(())
}

pub(crate) async fn capacity(ctx: &mut Context<'_>) -> Result<(), ClientError> {
    let c = ctx.client.api().capacity().await?;
    ctx.emit(&c, render::capacity(&c));
    Ok(())
}

pub(crate) async fn nodes(ctx: &mut Context<'_>) -> Result<(), ClientError> {
    let ns = ctx.client.api().nodes().await?;
    ctx.emit(&ns, render::nodes(&ns));
    Ok(())
}

pub(crate) async fn groups(ctx: &mut Context<'_>) -> Result<(), ClientError> {
    let gs = ctx.client.api().groups().await?;
    ctx.emit(&gs, render::groups(&gs));
    Ok(())
}

pub(crate) async fn catalog(ctx: &mut Context<'_>) -> Result<(), ClientError> {
    let c = ctx.client.api().catalog().await?;
    ctx.emit(&c, render::catalog(&c));
    Ok(())
}

pub(crate) async fn images(ctx: &mut Context<'_>) -> Result<(), ClientError> {
    let is = ctx.client.api().images().await?;
    ctx.emit(&is, render::images(&is));
    Ok(())
}

pub(crate) async fn jobs(
    ctx: &mut Context<'_>,
    machine: Option<String>,
) -> Result<(), ClientError> {
    let id = match machine {
        Some(q) => Some(ctx.client.api().resolve(&q).await?.id),
        None => None,
    };
    let js = ctx.client.api().jobs(id).await?;
    ctx.emit(&js, render::jobs(&js));
    Ok(())
}
