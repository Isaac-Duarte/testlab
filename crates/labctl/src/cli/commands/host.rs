//! Host-level and operator commands: `doctor`, `migrate-storage`, `me`, `capacity`, `nodes`,
//! `catalog`, and `jobs`.

use std::io::{IsTerminal, Write};
use std::path::PathBuf;

use super::Context;
use crate::client::ClientError;
use crate::doctor::{self, probe};
use crate::render;

/// Locate `labd` next to the running `labctl` executable, falling back to `$PATH`.
fn labd_binary() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("labd")))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("labd"))
}

/// Explain why `migrate-storage` cannot run as the current user, if applicable.
///
/// Storage migration copies files owned by `labd` and `qemu`, edits `labd.toml`, and redefines
/// libvirt domains, so it requires root unless the caller only asked for `--help`.
pub fn migrate_root_problem(euid_is_root: bool, args: &[String]) -> Option<String> {
    let help = args.iter().any(|a| a == "--help" || a == "-h");
    if euid_is_root || help {
        return None;
    }
    Some(
        "Error: labctl migrate-storage must run as root (it copies files owned by labd and qemu, and changes labd.toml)\n\
         Hint: stop labd (`sudo systemctl stop labd`), then run it with sudo: `sudo labctl migrate-storage ...`. Add --dry-run to see the plan first.\n"
            .to_owned(),
    )
}

/// Replace this process with `labd migrate-storage <args>`.
pub(crate) fn exec_migrate(args: &[String], err: &mut dyn Write) -> i32 {
    use std::os::unix::process::CommandExt;
    if let Some(msg) = migrate_root_problem(rustix::process::geteuid().is_root(), args) {
        let _ = err.write_all(msg.as_bytes());
        return 1;
    }
    let bin = labd_binary();
    let has_config = args
        .iter()
        .any(|a| a == "--config" || a == "-c" || a.starts_with("--config="));
    let mut cmd = std::process::Command::new(&bin);
    cmd.arg("migrate-storage").args(args);
    if !has_config {
        cmd.args(["--config", "/etc/labd/labd.toml"]);
    }
    let e = cmd.exec();
    let _ = writeln!(
        err,
        "Error: can't run {}: {e}\nHint: install labd (deploy/install.sh) or put it on PATH.",
        bin.display()
    );
    1
}

/// Run host readiness checks and write either the JSON array or human report to `out`.
pub(crate) async fn run_doctor(opts: &probe::Options, json: bool, out: &mut dyn Write) -> i32 {
    let results = doctor::run(opts).await;
    let text = if json {
        serde_json::to_string_pretty(&results).unwrap_or_default() + "\n"
    } else {
        let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
        format!(
            "Testlab doctor: checking that this host is ready for test machines\n\n{}",
            doctor::render_text(&results, color)
        )
    };
    let _ = out.write_all(text.as_bytes());
    doctor::exit_code(&results)
}

pub(crate) async fn me(ctx: &mut Context<'_>) -> Result<(), ClientError> {
    let (u, raw) = ctx.client.me().await?;
    ctx.emit(&raw, render::user(&u));
    Ok(())
}

pub(crate) async fn capacity(ctx: &mut Context<'_>) -> Result<(), ClientError> {
    let (c, raw) = ctx.client.capacity().await?;
    ctx.emit(&raw, render::capacity(&c));
    Ok(())
}

pub(crate) async fn nodes(ctx: &mut Context<'_>) -> Result<(), ClientError> {
    let (ns, raw) = ctx.client.nodes().await?;
    ctx.emit(&raw, render::nodes(&ns));
    Ok(())
}

pub(crate) async fn catalog(ctx: &mut Context<'_>) -> Result<(), ClientError> {
    let (c, raw) = ctx.client.catalog().await?;
    ctx.emit(&raw, render::catalog(&c));
    Ok(())
}

pub(crate) async fn jobs(
    ctx: &mut Context<'_>,
    machine: Option<String>,
) -> Result<(), ClientError> {
    let id = match machine {
        Some(q) => Some(ctx.client.resolve(&q).await?.id),
        None => None,
    };
    let (js, raw) = ctx.client.jobs(id).await?;
    ctx.emit(&raw, render::jobs(&js));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(std::string::ToString::to_string).collect()
    }

    #[test]
    fn migrate_storage_refuses_non_root_with_the_fix() {
        let msg = migrate_root_problem(false, &args(&["--data-dir", "/mnt/fast", "--dry-run"]))
            .expect("refused without root");
        assert!(
            msg.starts_with("Error: labctl migrate-storage must run as root"),
            "{msg}"
        );
        assert!(
            msg.contains("Hint: stop labd") && msg.contains("sudo labctl migrate-storage"),
            "{msg}"
        );
        assert_eq!(
            migrate_root_problem(true, &args(&["--data-dir", "/mnt/fast"])),
            None
        );
        // Reading the help needs no root.
        assert_eq!(migrate_root_problem(false, &args(&["--help"])), None);
    }
}
