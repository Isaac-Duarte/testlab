//! Direct guest-interaction commands (`labctl exec`, `labctl screenshot`, `labctl cp`).
//!
//! These wrap `labd`'s `/api/machines/{id}/exec`, `/screenshot`, `/files/push`, and `/files/pull`
//! endpoints for humans and scripts.

use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use lab_core::{
    ClipboardAction, ClipboardRequest, ExecShell, ExecShellOption, GuestExecRequest,
    GuestPullFileRequest, GuestPushFileRequest, MouseAction, MouseRequest, ScreenshotFormat,
    SendKeysRequest, UiTreeFormat, UiTreeRequest, UnicodeMode, WaitGuestRequest,
};
use serde_json::json;

use super::Context;
use crate::cli::args::{CliExecShell, ClipboardCommand};
use crate::client::ClientError;

/// Maximum decoded file size accepted by `labd` for guest file push and pull (16 MiB).
pub const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;

/// Maximum decoded file size as `u32` (for `clap` range validation on `--max-bytes`).
pub const MAX_FILE_BYTES_U32: u32 = 16 * 1024 * 1024;

/// One side of a `labctl cp` transfer: either a local filesystem path (or `-`) or `<machine>:<path>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CpEndpoint {
    /// A local path on this machine, or `-` for stdin/stdout.
    Local(PathBuf),
    /// A file inside a guest machine.
    Remote {
        /// Machine name, UUID, or unique ID prefix.
        machine: String,
        /// Absolute path inside the guest (Linux `/...` or Windows `C:\...`).
        path: String,
    },
}

/// Direction and endpoints for a validated `labctl cp` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CpPlan {
    /// Push a local file (or stdin) into a guest machine.
    Push {
        local: PathBuf,
        machine: String,
        guest_path: String,
    },
    /// Pull a file from a guest machine to a local file (or stdout).
    Pull {
        machine: String,
        guest_path: String,
        local: PathBuf,
    },
}

/// Map a guest process exit code onto a POSIX process exit status (`0..=255`).
///
/// Zero stays `0`, `1..=255` passes through unchanged, values above `255` clamp to `255`,
/// and negative exit codes (such as Windows NTSTATUS codes represented as signed `i32`)
/// map to `1` so scripts never mistake a failure for success.
pub fn map_guest_exit_code(code: i32) -> i32 {
    if code < 0 {
        1
    } else if code > 255 {
        255
    } else {
        code
    }
}

/// Parse one endpoint of `labctl cp` into either a local path or `<machine>:<guest_path>`.
///
/// Rules:
/// - `-` is always local (stdin/stdout).
/// - Strings without `:` are local paths.
/// - Strings whose prefix before the first `:` contains `/` or `\` (for example `./a:b`)
///   are local paths.
/// - Strings matching a single ASCII drive letter followed by `:\` or `:/` (for example
///   `C:\Temp\file.txt`) are local Windows paths.
/// - Everything else with `:` is parsed as `<machine>:<guest_path>`, preserving any
///   subsequent colons in `<guest_path>` (so `myvm:C:\Temp\file.ps1` parses cleanly).
pub fn parse_cp_endpoint(raw: &str) -> Result<CpEndpoint, ClientError> {
    if raw == "-" {
        return Ok(CpEndpoint::Local(PathBuf::from("-")));
    }
    let Some((head, tail)) = raw.split_once(':') else {
        return Ok(CpEndpoint::Local(PathBuf::from(raw)));
    };
    if head.contains('/') || head.contains('\\') {
        return Ok(CpEndpoint::Local(PathBuf::from(raw)));
    }
    if head.len() == 1
        && head.as_bytes()[0].is_ascii_alphabetic()
        && (tail.starts_with('\\') || tail.starts_with('/'))
    {
        return Ok(CpEndpoint::Local(PathBuf::from(raw)));
    }
    if head.trim().is_empty() {
        return Err(ClientError::local(
            format!("missing machine name before ':' in \"{raw}\""),
            Some("Use <machine>:<path>, or prefix local files containing ':' with './'."),
        ));
    }
    if tail.trim().is_empty() {
        return Err(ClientError::local(
            format!("missing guest path after ':' in \"{raw}\""),
            Some(
                "Provide a full file path inside the guest, e.g. myvm:/tmp/file.txt or myvm:C:\\Temp\\file.txt.",
            ),
        ));
    }
    Ok(CpEndpoint::Remote {
        machine: head.to_owned(),
        path: tail.to_owned(),
    })
}

/// Validate `src` and `dst` for `labctl cp`, allowing only local->guest or guest->local.
pub fn plan_cp(src: &str, dst: &str) -> Result<CpPlan, ClientError> {
    match (parse_cp_endpoint(src)?, parse_cp_endpoint(dst)?) {
        (CpEndpoint::Local(local), CpEndpoint::Remote { machine, path }) => Ok(CpPlan::Push {
            local,
            machine,
            guest_path: path,
        }),
        (CpEndpoint::Remote { machine, path }, CpEndpoint::Local(local)) => Ok(CpPlan::Pull {
            machine,
            guest_path: path,
            local,
        }),
        (CpEndpoint::Local(_), CpEndpoint::Local(_)) => Err(ClientError::local(
            "both source and destination are local paths",
            Some(
                "Specify one guest side as <machine>:<path>, e.g. `labctl cp ./script.sh myvm:/tmp/script.sh` or `labctl cp myvm:C:\\Temp\\out.txt ./out.txt`.",
            ),
        )),
        (CpEndpoint::Remote { .. }, CpEndpoint::Remote { .. }) => Err(ClientError::local(
            "copying directly between two machines is not supported",
            Some(
                "Pull to a local file first, then push to the second machine (e.g. `labctl cp vm1:/tmp/a ./a && labctl cp ./a vm2:/tmp/b`).",
            ),
        )),
    }
}

/// Sanitize a machine name into a safe single filename `<machine>-screenshot.png`.
pub fn default_screenshot_filename(machine_name: &str) -> String {
    let cleaned: String = machine_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_start_matches('.');
    let stem = if trimmed.is_empty() {
        "machine"
    } else {
        trimmed
    };
    format!("{stem}-screenshot.png")
}

/// Extract the final path component from a Linux or Windows guest file path.
fn guest_basename(path: &str) -> Option<&str> {
    let trimmed = path.trim_end_matches(['/', '\\']);
    let name = trimmed.rsplit(['/', '\\']).next()?;
    if name.is_empty() || name == "." || name == ".." || name.ends_with(':') {
        None
    } else {
        Some(name)
    }
}

/// Write `bytes` to `path` cleanly via a sibling temp file + atomic rename when possible.
fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), ClientError> {
    // Non-regular existing targets (like `/dev/null` or a FIFO) cannot be replaced via rename.
    if let Ok(meta) = std::fs::metadata(path)
        && !meta.is_file()
    {
        return std::fs::write(path, bytes)
            .map_err(|e| ClientError::local(format!("can't write {}: {e}", path.display()), None));
    }

    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let stem = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    let tmp_name = format!(
        ".{stem}.labctl-{}-{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    );
    let tmp_path = parent.join(tmp_name);

    let write_res = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        f.write_all(bytes)?;
        f.flush()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ClientError::local(
            format!("can't write {}: {e}", path.display()),
            None,
        ));
    }

    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ClientError::local(
            format!("can't write {}: {e}", path.display()),
            None,
        ));
    }
    Ok(())
}

/// Run a command inside a running guest (`labctl exec`).
pub(crate) async fn exec(
    ctx: &mut Context<'_>,
    machine: &str,
    shell: Option<CliExecShell>,
    interactive: bool,
    timeout: Option<u32>,
    command: Vec<String>,
) -> Result<i32, ClientError> {
    let shell_opt = match shell {
        None => ExecShellOption::Bool(false),
        Some(CliExecShell::Default) => ExecShellOption::Bool(true),
        Some(CliExecShell::Powershell) => ExecShellOption::Shell(ExecShell::PowerShell),
        Some(CliExecShell::Cmd) => ExecShellOption::Shell(ExecShell::Cmd),
        Some(CliExecShell::Sh) => ExecShellOption::Shell(ExecShell::Sh),
    };
    let (cmd, args) = if shell_opt.is_shell() {
        (command.join(" "), Vec::new())
    } else {
        let mut iter = command.into_iter();
        let Some(program) = iter.next() else {
            return Err(ClientError::local(
                "command must not be empty",
                Some("Pass a command after `--`, e.g. `labctl exec myvm -- uname -a`."),
            ));
        };
        (program, iter.collect())
    };
    if cmd.trim().is_empty() {
        return Err(ClientError::local(
            "command must not be empty",
            Some("Pass a command after `--`, e.g. `labctl exec myvm -- uname -a`."),
        ));
    }

    let m = ctx.client.resolve(machine).await?;
    let req = GuestExecRequest {
        command: cmd,
        args,
        shell: shell_opt,
        interactive,
        timeout_secs: timeout,
    };
    let resp = ctx.client.guest_exec(m.id, &req).await?;
    let exit_code = map_guest_exit_code(resp.exit_code);

    if ctx.json {
        let raw = serde_json::to_value(&resp).unwrap_or(serde_json::Value::Null);
        ctx.emit(&raw, String::new());
    } else {
        ctx.out
            .write_all(resp.stdout.as_bytes())
            .map_err(|e| ClientError::local(format!("couldn't write stdout: {e}"), None))?;
        ctx.err
            .write_all(resp.stderr.as_bytes())
            .map_err(|e| ClientError::local(format!("couldn't write stderr: {e}"), None))?;
        if resp.truncated {
            if !resp.stderr.is_empty() && !resp.stderr.ends_with('\n') {
                let _ = ctx.err.write_all(b"\n");
            }
            let _ = ctx
                .err
                .write_all(b"warning: command output was truncated by labd or the guest agent\n");
        }
    }

    Ok(exit_code)
}

/// Wait until a running guest's QEMU guest agent answers `guest-ping` (`labctl wait-guest`).
pub(crate) async fn wait_guest(
    ctx: &mut Context<'_>,
    machine: &str,
    timeout: Option<u32>,
    wait_for_reboot: bool,
) -> Result<i32, ClientError> {
    let m = ctx.client.resolve(machine).await?;
    let req = WaitGuestRequest {
        timeout_secs: timeout,
        wait_for_reboot,
    };
    let resp = ctx.client.wait_guest(m.id, &req).await?;
    let raw = serde_json::to_value(&resp).unwrap_or(serde_json::Value::Null);
    let secs = resp.elapsed_ms as f64 / 1000.0;
    let text = if resp.ready {
        format!("Guest agent on {} is ready ({secs:.1}s).\n", m.name)
    } else {
        format!(
            "Guest agent on {} did not respond within {secs:.1}s.\n",
            m.name
        )
    };
    ctx.emit(&raw, text);
    Ok(i32::from(!resp.ready))
}

/// Parse a `--region X,Y,W,H` string into `(x, y, width, height)`.
pub fn parse_region(raw: &str) -> Result<(u32, u32, u32, u32), ClientError> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    if parts.len() != 4 {
        return Err(ClientError::local(
            format!("invalid --region '{raw}' (expected X,Y,W,H)"),
            Some("Pass four comma-separated non-negative integers, e.g. --region 100,100,400,300."),
        ));
    }
    let parse_u32 = |s: &str, name: &str| {
        s.parse::<u32>().map_err(|_| {
            ClientError::local(
                format!("invalid {name} in --region '{raw}': '{s}'"),
                Some("Use non-negative integers, e.g. --region 100,100,400,300."),
            )
        })
    };
    let x = parse_u32(parts[0], "X")?;
    let y = parse_u32(parts[1], "Y")?;
    let w = parse_u32(parts[2], "W")?;
    let h = parse_u32(parts[3], "H")?;
    if w == 0 || h == 0 {
        return Err(ClientError::local(
            format!("invalid --region '{raw}': width and height must be > 0"),
            None,
        ));
    }
    Ok((x, y, w, h))
}

/// Capture a PNG or WebP screenshot of a running guest (`labctl screenshot`).
pub(crate) async fn screenshot(
    ctx: &mut Context<'_>,
    machine: &str,
    output: Option<PathBuf>,
    grid: bool,
    region: Option<String>,
    max_long_edge: Option<u32>,
    format: Option<String>,
) -> Result<(), ClientError> {
    let parsed_region = region.as_deref().map(parse_region).transpose()?;
    let parsed_format =
        match format.as_deref() {
            Some(f) => Some(f.parse::<ScreenshotFormat>().map_err(|msg| {
                ClientError::local(msg, Some("Pass --format png or --format webp."))
            })?),
            None => None,
        };
    let m = ctx.client.resolve(machine).await?;
    let img = ctx
        .client
        .guest_screenshot_with_cua_options(m.id, grid, parsed_region, max_long_edge, parsed_format)
        .await?;

    if output.as_deref() == Some(Path::new("-")) {
        ctx.out.write_all(&img).map_err(|e| {
            ClientError::local(format!("couldn't write image to stdout: {e}"), None)
        })?;
        return Ok(());
    }

    let mut default_name = default_screenshot_filename(&m.name);
    if parsed_format == Some(ScreenshotFormat::Webp)
        && let Some(stem) = default_name.strip_suffix(".png")
    {
        default_name = format!("{stem}.webp");
    }
    let path = match output {
        Some(dir) if dir.is_dir() => dir.join(default_name),
        Some(file) => file,
        None => PathBuf::from(default_name),
    };
    write_file_atomic(&path, &img)?;
    ctx.emit(
        &json!({ "path": path.to_string_lossy(), "bytes": img.len() }),
        format!("Saved {} ({} bytes)\n", path.display(), img.len()),
    );
    Ok(())
}

/// Inspect visible windows and interactive UI elements (`labctl ui-tree`).
pub(crate) async fn ui_tree(
    ctx: &mut Context<'_>,
    machine: &str,
    format: Option<String>,
    window: Option<String>,
    max_depth: Option<u32>,
    max_elements: Option<u32>,
) -> Result<(), ClientError> {
    let parsed_format = match format.as_deref() {
        None => None,
        Some("json") => Some(UiTreeFormat::Json),
        Some("yaml") => Some(UiTreeFormat::Yaml),
        Some(other) => {
            return Err(ClientError::local(
                format!("unknown ui-tree format \"{other}\""),
                Some("Pass --format json or --format yaml."),
            ));
        }
    };
    let m = ctx.client.resolve(machine).await?;
    let req = UiTreeRequest {
        format: parsed_format,
        window,
        max_depth,
        max_elements,
    };
    let resp = ctx.client.guest_ui_tree(m.id, &req).await?;
    let raw = serde_json::to_value(&resp).unwrap_or(serde_json::Value::Null);
    if parsed_format == Some(UiTreeFormat::Yaml)
        && let Some(yaml) = &resp.yaml
    {
        ctx.emit(&raw, yaml.clone());
        return Ok(());
    }
    let mut text = format!("Windows ({}) on {}:\n", resp.windows.len(), m.name);
    for w in &resp.windows {
        let active = if w.active { " [active]" } else { "" };
        let proc = w
            .process_name
            .as_deref()
            .map(|p| format!(" ({p})"))
            .unwrap_or_default();
        let _ = writeln!(
            text,
            "  - \"{}\"{proc}{active} @ ({}, {}) {}x{} center=({}, {})",
            w.title, w.x, w.y, w.width, w.height, w.center_x, w.center_y
        );
    }
    let _ = writeln!(
        text,
        "Elements ({}{}):",
        resp.elements.len(),
        if resp.truncated { ", truncated" } else { "" }
    );
    for el in &resp.elements {
        let state = if el.enabled { "" } else { " [disabled]" };
        let _ = writeln!(
            text,
            "  - [{}] \"{}\"{state} center=({}, {}) ({}x{})",
            el.control_type, el.name, el.center_x, el.center_y, el.width, el.height
        );
    }
    ctx.emit(&raw, text);
    Ok(())
}

/// Read or write the active guest desktop clipboard (`labctl clipboard`).
pub(crate) async fn clipboard(
    ctx: &mut Context<'_>,
    machine: &str,
    action: ClipboardCommand,
) -> Result<(), ClientError> {
    let m = ctx.client.resolve(machine).await?;
    match action {
        ClipboardCommand::Get => {
            let req = ClipboardRequest {
                action: ClipboardAction::Get,
                text: None,
                paste: None,
            };
            let resp = ctx.client.guest_clipboard(m.id, &req).await?;
            let raw = serde_json::to_value(&resp).unwrap_or(serde_json::Value::Null);
            let text = resp.text.unwrap_or_default();
            ctx.emit(&raw, text);
            Ok(())
        }
        ClipboardCommand::Set { text, stdin, paste } => {
            let content = match (text, stdin) {
                (Some(_), true) => {
                    return Err(ClientError::local(
                        "pass either positional text or --stdin, not both",
                        None,
                    ));
                }
                (None, false) => {
                    return Err(ClientError::local(
                        "provide clipboard text or pass --stdin",
                        Some(
                            "Example: `labctl clipboard myvm set \"hello\"` or `echo hi | labctl clipboard myvm set --stdin`.",
                        ),
                    ));
                }
                (Some(t), false) => t,
                (None, true) => {
                    let mut buf = Vec::new();
                    std::io::stdin()
                        .take(65_537)
                        .read_to_end(&mut buf)
                        .map_err(|e| {
                            ClientError::local(format!("couldn't read stdin: {e}"), None)
                        })?;
                    if buf.len() > 65_536 {
                        return Err(ClientError::local(
                            "clipboard input exceeds the 65536-byte (64 KiB) limit",
                            None,
                        ));
                    }
                    String::from_utf8(buf).map_err(|_| {
                        ClientError::local("clipboard stdin must be valid UTF-8 text", None)
                    })?
                }
            };
            if content.len() > 65_536 {
                return Err(ClientError::local(
                    "clipboard text exceeds the 65536-byte (64 KiB) limit",
                    None,
                ));
            }
            let len = content.len();
            let req = ClipboardRequest {
                action: ClipboardAction::Set,
                text: Some(content),
                paste: Some(paste),
            };
            let resp = ctx.client.guest_clipboard(m.id, &req).await?;
            let raw = serde_json::to_value(&resp).unwrap_or(serde_json::Value::Null);
            let msg = if resp.pasted {
                format!(
                    "Wrote {len} bytes to {} clipboard and sent Ctrl+V.\n",
                    m.name
                )
            } else {
                format!("Wrote {len} bytes to {} clipboard.\n", m.name)
            };
            ctx.emit(&raw, msg);
            Ok(())
        }
    }
}

/// Unlock or sign into a running guest's console desktop (`labctl unlock`).
pub(crate) async fn unlock(ctx: &mut Context<'_>, machine: &str) -> Result<(), ClientError> {
    let m = ctx.client.resolve(machine).await?;
    let resp = ctx.client.guest_unlock(m.id).await?;
    let raw = serde_json::to_value(&resp).unwrap_or(serde_json::Value::Null);
    let status = if resp.unlocked {
        "Unlocked"
    } else {
        "Unlock attempted (still locked)"
    };
    ctx.emit(
        &raw,
        format!("{status} {} ({}): {}\n", m.name, resp.method, resp.detail),
    );
    Ok(())
}

/// Send named keyboard chords and/or text to a running guest (`labctl send-keys`).
pub(crate) async fn send_keys(
    ctx: &mut Context<'_>,
    machine: &str,
    keys: Vec<String>,
    text: Option<String>,
    delay_ms: Option<u32>,
    unicode_mode: Option<String>,
    release_all: bool,
) -> Result<(), ClientError> {
    if !release_all && keys.is_empty() && text.as_deref().is_none_or(str::is_empty) {
        return Err(ClientError::local(
            "provide at least one key chord, --text, or --release-all",
            Some(
                "Example: `labctl send-keys myvm Enter` or `labctl send-keys myvm --text \"hello\"`.",
            ),
        ));
    }
    let parsed_unicode_mode = match unicode_mode.as_deref() {
        None => None,
        Some("ascii") => Some(UnicodeMode::Ascii),
        Some("clipboard") => Some(UnicodeMode::Clipboard),
        Some("auto") => Some(UnicodeMode::Auto),
        Some(other) => {
            return Err(ClientError::local(
                format!("unknown unicode mode \"{other}\""),
                Some("Pass --unicode-mode ascii, clipboard, or auto."),
            ));
        }
    };
    let m = ctx.client.resolve(machine).await?;
    let req = SendKeysRequest {
        keys,
        text,
        delay_ms,
        unicode_mode: parsed_unicode_mode,
        release_all: release_all.then_some(true),
        ..Default::default()
    };
    let resp = ctx.client.guest_send_keys(m.id, &req).await?;
    let raw = serde_json::to_value(&resp).unwrap_or(serde_json::Value::Null);
    ctx.emit(
        &raw,
        format!("Sent {} key event(s) to {}\n", resp.events_sent, m.name),
    );
    Ok(())
}

/// Parameters for `labctl mouse`.
pub(crate) struct MouseArgs {
    pub machine: String,
    pub action: String,
    pub x: Option<u32>,
    pub y: Option<u32>,
    pub to_x: Option<u32>,
    pub to_y: Option<u32>,
    pub scroll_delta: Option<i32>,
    pub scroll_dx: Option<i32>,
    pub modifiers: Vec<String>,
    pub target_ref: Option<String>,
    pub epoch: Option<u64>,
    pub screen_width: Option<u32>,
    pub screen_height: Option<u32>,
}

/// Send pointer actions in framebuffer pixel coordinates (or by `--target-ref`) to a running guest (`labctl mouse`).
pub(crate) async fn mouse(ctx: &mut Context<'_>, args: MouseArgs) -> Result<(), ClientError> {
    let action = match args.action.as_str() {
        "click" => MouseAction::Click,
        "double_click" => MouseAction::DoubleClick,
        "triple_click" => MouseAction::TripleClick,
        "right_click" => MouseAction::RightClick,
        "middle_click" => MouseAction::MiddleClick,
        "move" => MouseAction::Move,
        "mouse_down" => MouseAction::MouseDown,
        "mouse_up" => MouseAction::MouseUp,
        "drag" => MouseAction::Drag,
        "scroll" => MouseAction::Scroll,
        other => {
            return Err(ClientError::local(
                format!("unknown mouse action \"{other}\""),
                Some(
                    "Use click, double_click, triple_click, right_click, middle_click, move, mouse_down, mouse_up, drag, or scroll.",
                ),
            ));
        }
    };
    let has_ref = args
        .target_ref
        .as_deref()
        .is_some_and(|r| !r.trim().is_empty());
    let (x, y) = match (args.x, args.y, has_ref) {
        (Some(x), Some(y), _) => (x, y),
        (None, None, true) => (0, 0),
        _ => {
            return Err(ClientError::local(
                "provide both X and Y coordinates or --target-ref",
                Some(
                    "Example: `labctl mouse myvm click 640 400` or `labctl mouse myvm click --target-ref e5 --epoch 1`.",
                ),
            ));
        }
    };
    let m = ctx.client.resolve(&args.machine).await?;
    let req = MouseRequest {
        action,
        x,
        y,
        to_x: args.to_x,
        to_y: args.to_y,
        scroll_delta: args.scroll_delta,
        scroll_dx: args.scroll_dx,
        modifiers: args.modifiers,
        target_ref: args.target_ref,
        epoch: args.epoch,
        screen_width: args.screen_width,
        screen_height: args.screen_height,
        ..Default::default()
    };
    let resp = ctx.client.guest_mouse(m.id, &req).await?;
    let raw = serde_json::to_value(&resp).unwrap_or(serde_json::Value::Null);
    ctx.emit(
        &raw,
        format!(
            "Sent {} at ({}, {}) on {} ({}x{})\n",
            args.action, resp.x, resp.y, m.name, resp.screen_width, resp.screen_height
        ),
    );
    Ok(())
}

/// Copy a file to or from a running guest (`labctl cp`).
pub(crate) async fn cp(
    ctx: &mut Context<'_>,
    src: &str,
    dst: &str,
    max_bytes: Option<u32>,
) -> Result<(), ClientError> {
    match plan_cp(src, dst)? {
        CpPlan::Push {
            local,
            machine,
            guest_path,
        } => {
            if max_bytes.is_some() {
                return Err(ClientError::local(
                    "--max-bytes only applies when pulling a file from a machine",
                    Some("Remove --max-bytes when pushing a local file into a guest."),
                ));
            }
            let (bytes, src_label) = read_local_for_push(&local)?;
            let m = ctx.client.resolve(&machine).await?;
            let content_base64 = B64.encode(&bytes);
            ctx.client
                .guest_push_file(
                    m.id,
                    &GuestPushFileRequest {
                        path: guest_path.clone(),
                        content_base64,
                    },
                )
                .await?;
            ctx.emit(
                &json!({
                    "direction": "push",
                    "machine": m.name,
                    "machine_id": m.id,
                    "src": src_label,
                    "dst": guest_path,
                    "bytes": bytes.len(),
                }),
                format!(
                    "Copied {src_label} -> {}:{guest_path} ({} bytes)\n",
                    m.name,
                    bytes.len()
                ),
            );
            Ok(())
        }
        CpPlan::Pull {
            machine,
            guest_path,
            local,
        } => {
            let m = ctx.client.resolve(&machine).await?;
            let resp = ctx
                .client
                .guest_pull_file(
                    m.id,
                    &GuestPullFileRequest {
                        path: guest_path.clone(),
                        max_bytes,
                    },
                )
                .await?;
            let bytes = B64.decode(&resp.content_base64).map_err(|e| {
                ClientError::local(
                    format!("labd returned invalid base64 for {guest_path}: {e}"),
                    Some("labctl and labd may be different versions."),
                )
            })?;

            if local == Path::new("-") {
                ctx.out.write_all(&bytes).map_err(|e| {
                    ClientError::local(format!("couldn't write file to stdout: {e}"), None)
                })?;
                if resp.truncated {
                    let _ = writeln!(
                        ctx.err,
                        "warning: {}:{guest_path} was truncated ({} of {} bytes transferred; pass --max-bytes up to {MAX_FILE_BYTES} to pull more)",
                        m.name,
                        bytes.len(),
                        resp.size_bytes
                    );
                }
                return Ok(());
            }

            let dest = if local.is_dir() {
                let Some(name) = guest_basename(&guest_path) else {
                    return Err(ClientError::local(
                        format!(
                            "can't infer a filename from guest path \"{guest_path}\" for directory {}",
                            local.display()
                        ),
                        Some("Provide an explicit destination file path."),
                    ));
                };
                local.join(name)
            } else {
                local
            };
            write_file_atomic(&dest, &bytes)?;
            if resp.truncated && !ctx.json {
                let _ = writeln!(
                    ctx.err,
                    "warning: {}:{guest_path} was truncated ({} of {} bytes transferred; pass --max-bytes up to {MAX_FILE_BYTES} to pull more)",
                    m.name,
                    bytes.len(),
                    resp.size_bytes
                );
            }
            ctx.emit(
                &json!({
                    "direction": "pull",
                    "machine": m.name,
                    "machine_id": m.id,
                    "src": guest_path,
                    "dst": dest.to_string_lossy(),
                    "bytes": bytes.len(),
                    "size_bytes": resp.size_bytes,
                    "truncated": resp.truncated,
                }),
                format!(
                    "Copied {}:{guest_path} -> {} ({} bytes)\n",
                    m.name,
                    dest.display(),
                    bytes.len()
                ),
            );
            Ok(())
        }
    }
}

/// Read a local file (or stdin when `local == "-"`) while enforcing [`MAX_FILE_BYTES`].
fn read_local_for_push(local: &Path) -> Result<(Vec<u8>, String), ClientError> {
    if local == Path::new("-") {
        let mut buf = Vec::new();
        std::io::stdin()
            .take(MAX_FILE_BYTES as u64 + 1)
            .read_to_end(&mut buf)
            .map_err(|e| ClientError::local(format!("can't read stdin: {e}"), None))?;
        if buf.len() > MAX_FILE_BYTES {
            return Err(ClientError::local(
                format!(
                    "stdin exceeds the {} MiB guest file transfer limit",
                    MAX_FILE_BYTES >> 20
                ),
                Some("Guest file transfers are capped at 16 MiB."),
            ));
        }
        return Ok((buf, "-".to_owned()));
    }

    let meta = std::fs::metadata(local)
        .map_err(|e| ClientError::local(format!("can't read {}: {e}", local.display()), None))?;
    if meta.is_dir() {
        return Err(ClientError::local(
            format!("{} is a directory, not a file", local.display()),
            Some(
                "`labctl cp` transfers single files; archive a directory first (e.g. tar or zip).",
            ),
        ));
    }
    if meta.len() > MAX_FILE_BYTES as u64 {
        return Err(ClientError::local(
            format!(
                "{} is {} bytes, which exceeds the {} MiB limit",
                local.display(),
                meta.len(),
                MAX_FILE_BYTES >> 20
            ),
            Some("Guest file transfers are capped at 16 MiB."),
        ));
    }
    let bytes = std::fs::read(local)
        .map_err(|e| ClientError::local(format!("can't read {}: {e}", local.display()), None))?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(ClientError::local(
            format!(
                "{} is {} bytes, which exceeds the {} MiB limit",
                local.display(),
                bytes.len(),
                MAX_FILE_BYTES >> 20
            ),
            Some("Guest file transfers are capped at 16 MiB."),
        ));
    }
    Ok((bytes, local.display().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Command};
    use clap::Parser;

    #[test]
    fn cp_endpoint_parsing_linux_windows_and_edge_cases() {
        assert_eq!(
            parse_cp_endpoint("myvm:/tmp/script.sh").unwrap(),
            CpEndpoint::Remote {
                machine: "myvm".into(),
                path: "/tmp/script.sh".into(),
            }
        );
        assert_eq!(
            parse_cp_endpoint(r"myvm:C:\Temp\file.ps1").unwrap(),
            CpEndpoint::Remote {
                machine: "myvm".into(),
                path: r"C:\Temp\file.ps1".into(),
            }
        );
        assert_eq!(
            parse_cp_endpoint("myvm:C:/Temp/file.ps1").unwrap(),
            CpEndpoint::Remote {
                machine: "myvm".into(),
                path: "C:/Temp/file.ps1".into(),
            }
        );
        assert_eq!(
            parse_cp_endpoint("3f2a0000-0000-4000-8000-000000000001:/etc/hosts").unwrap(),
            CpEndpoint::Remote {
                machine: "3f2a0000-0000-4000-8000-000000000001".into(),
                path: "/etc/hosts".into(),
            }
        );
        assert_eq!(
            parse_cp_endpoint("./file.ps1").unwrap(),
            CpEndpoint::Local(PathBuf::from("./file.ps1"))
        );
        assert_eq!(
            parse_cp_endpoint("-").unwrap(),
            CpEndpoint::Local(PathBuf::from("-"))
        );
        // Local paths containing a colon after a path separator or Windows drive letter stay local.
        assert_eq!(
            parse_cp_endpoint("./dir:1/file.txt").unwrap(),
            CpEndpoint::Local(PathBuf::from("./dir:1/file.txt"))
        );
        assert_eq!(
            parse_cp_endpoint("/tmp/foo:bar").unwrap(),
            CpEndpoint::Local(PathBuf::from("/tmp/foo:bar"))
        );
        assert_eq!(
            parse_cp_endpoint(r"C:\Temp\local.txt").unwrap(),
            CpEndpoint::Local(PathBuf::from(r"C:\Temp\local.txt"))
        );
        assert_eq!(
            parse_cp_endpoint("D:/local/file.txt").unwrap(),
            CpEndpoint::Local(PathBuf::from("D:/local/file.txt"))
        );

        // Empty guest path or empty machine name is rejected with a hint.
        let err = parse_cp_endpoint("myvm:").unwrap_err();
        assert!(err.message().contains("missing guest path"), "{err}");
        assert!(err.hint().is_some());

        let err = parse_cp_endpoint("myvm:   ").unwrap_err();
        assert!(err.message().contains("missing guest path"), "{err}");

        let err = parse_cp_endpoint(":/tmp/foo").unwrap_err();
        assert!(err.message().contains("missing machine name"), "{err}");
        assert!(err.hint().is_some());
    }

    #[test]
    fn cp_plan_directions_and_invalid_combinations() {
        assert_eq!(
            plan_cp("./script.sh", "myvm:/tmp/script.sh").unwrap(),
            CpPlan::Push {
                local: PathBuf::from("./script.sh"),
                machine: "myvm".into(),
                guest_path: "/tmp/script.sh".into(),
            }
        );
        assert_eq!(
            plan_cp("./file.ps1", r"myvm:C:\Temp\file.ps1").unwrap(),
            CpPlan::Push {
                local: PathBuf::from("./file.ps1"),
                machine: "myvm".into(),
                guest_path: r"C:\Temp\file.ps1".into(),
            }
        );
        assert_eq!(
            plan_cp(r"myvm:C:\Temp\out.txt", "./out.txt").unwrap(),
            CpPlan::Pull {
                machine: "myvm".into(),
                guest_path: r"C:\Temp\out.txt".into(),
                local: PathBuf::from("./out.txt"),
            }
        );
        assert_eq!(
            plan_cp("-", "myvm:/tmp/in.txt").unwrap(),
            CpPlan::Push {
                local: PathBuf::from("-"),
                machine: "myvm".into(),
                guest_path: "/tmp/in.txt".into(),
            }
        );
        assert_eq!(
            plan_cp("myvm:/var/log/syslog", "-").unwrap(),
            CpPlan::Pull {
                machine: "myvm".into(),
                guest_path: "/var/log/syslog".into(),
                local: PathBuf::from("-"),
            }
        );

        let err = plan_cp("./a.txt", "./b.txt").unwrap_err();
        assert!(
            err.message()
                .contains("both source and destination are local")
        );
        assert!(err.hint().unwrap().contains("labctl cp"));

        let err = plan_cp("vm1:/tmp/a", "vm2:/tmp/b").unwrap_err();
        assert!(err.message().contains("between two machines"));
        assert!(err.hint().unwrap().contains("labctl cp"));
    }

    #[test]
    fn exit_code_mapping_clamps_and_keeps_errors_nonzero() {
        assert_eq!(map_guest_exit_code(0), 0);
        assert_eq!(map_guest_exit_code(1), 1);
        assert_eq!(map_guest_exit_code(42), 42);
        assert_eq!(map_guest_exit_code(137), 137);
        assert_eq!(map_guest_exit_code(255), 255);
        assert_eq!(map_guest_exit_code(256), 255);
        assert_eq!(map_guest_exit_code(1000), 255);
        assert_eq!(map_guest_exit_code(i32::MAX), 255);
        assert_eq!(map_guest_exit_code(-1), 1);
        assert_eq!(map_guest_exit_code(-1_073_741_510), 1);
        assert_eq!(map_guest_exit_code(i32::MIN), 1);
    }

    #[test]
    fn screenshot_filename_sanitization_and_guest_basename() {
        assert_eq!(default_screenshot_filename("web-1"), "web-1-screenshot.png");
        assert_eq!(
            default_screenshot_filename("win11_test.01"),
            "win11_test.01-screenshot.png"
        );
        assert_eq!(
            default_screenshot_filename("../weird/name:1"),
            "_weird_name_1-screenshot.png"
        );
        assert_eq!(default_screenshot_filename("..."), "machine-screenshot.png");

        assert_eq!(guest_basename("/var/log/syslog"), Some("syslog"));
        assert_eq!(guest_basename(r"C:\Temp\out.txt"), Some("out.txt"));
        assert_eq!(guest_basename("C:/Temp/out.txt"), Some("out.txt"));
        assert_eq!(guest_basename("C:\\"), None);
    }

    #[test]
    fn clap_parses_guest_commands_and_rejects_invalid_ranges() {
        let cli = Cli::try_parse_from([
            "labctl",
            "exec",
            "web-1",
            "-s",
            "--timeout",
            "120",
            "--",
            "ls",
            "-la",
        ])
        .unwrap();
        match cli.command {
            Command::Exec {
                machine,
                shell,
                interactive,
                timeout,
                command,
            } => {
                assert_eq!(machine, "web-1");
                assert_eq!(shell, Some(CliExecShell::Default));
                assert!(!interactive);
                assert_eq!(timeout, Some(120));
                assert_eq!(command, vec!["ls", "-la"]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Explicit --shell cmd and --interactive parse cleanly.
        let cli = Cli::try_parse_from([
            "labctl",
            "exec",
            "win11-1",
            "--shell",
            "cmd",
            "--interactive",
            "--",
            "quser",
        ])
        .unwrap();
        match cli.command {
            Command::Exec {
                machine,
                shell,
                interactive,
                command,
                ..
            } => {
                assert_eq!(machine, "win11-1");
                assert_eq!(shell, Some(CliExecShell::Cmd));
                assert!(interactive);
                assert_eq!(command, vec!["quser"]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // wait-guest parses timeout and wait-for-reboot flags cleanly.
        let cli = Cli::try_parse_from([
            "labctl",
            "wait-guest",
            "win11-1",
            "--timeout",
            "90",
            "--wait-for-reboot",
        ])
        .unwrap();
        match cli.command {
            Command::WaitGuest {
                machine,
                timeout,
                wait_for_reboot,
            } => {
                assert_eq!(machine, "win11-1");
                assert_eq!(timeout, Some(90));
                assert!(wait_for_reboot);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Trailing command flags (even `--json` or `-s`) belong to the guest command.
        let cli =
            Cli::try_parse_from(["labctl", "exec", "web-1", "ip", "--json", "-s", "addr"]).unwrap();
        assert!(!cli.json);
        match cli.command {
            Command::Exec {
                shell,
                interactive,
                command,
                ..
            } => {
                assert_eq!(shell, None);
                assert!(!interactive);
                assert_eq!(command, vec!["ip", "--json", "-s", "addr"]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Timeout bounds 1..=600 enforced by clap.
        assert!(
            Cli::try_parse_from(["labctl", "exec", "web-1", "--timeout", "0", "--", "id"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["labctl", "exec", "web-1", "--timeout", "601", "--", "id"])
                .is_err()
        );

        // Screenshot `-o - --grid --region 10,20,300,200` parses cleanly.
        let cli = Cli::try_parse_from([
            "labctl",
            "screenshot",
            "web-1",
            "-o",
            "-",
            "--grid",
            "--region",
            "10,20,300,200",
            "--max-long-edge",
            "1280",
            "--format",
            "webp",
        ])
        .unwrap();
        match cli.command {
            Command::Screenshot {
                machine,
                output,
                grid,
                region,
                max_long_edge,
                format,
            } => {
                assert_eq!(machine, "web-1");
                assert_eq!(output, Some(PathBuf::from("-")));
                assert!(grid);
                assert_eq!(region.as_deref(), Some("10,20,300,200"));
                assert_eq!(max_long_edge, Some(1280));
                assert_eq!(format.as_deref(), Some("webp"));
                assert_eq!(parse_region("10,20,300,200").unwrap(), (10, 20, 300, 200));
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(parse_region("10,20,0,200").is_err());
        assert!(parse_region("10,20,300").is_err());

        // `ui-tree` and `clipboard` parse cleanly.
        let cli = Cli::try_parse_from([
            "labctl",
            "ui-tree",
            "win11-1",
            "--format",
            "yaml",
            "--window",
            "Notepad",
            "--max-depth",
            "4",
            "--max-elements",
            "200",
        ])
        .unwrap();
        match cli.command {
            Command::UiTree {
                machine,
                format,
                window,
                max_depth,
                max_elements,
            } => {
                assert_eq!(machine, "win11-1");
                assert_eq!(format.as_deref(), Some("yaml"));
                assert_eq!(window.as_deref(), Some("Notepad"));
                assert_eq!(max_depth, Some(4));
                assert_eq!(max_elements, Some(200));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // `mcp --profile` parses cleanly and rejects invalid profile names.
        let cli =
            Cli::try_parse_from(["labctl", "mcp", "--prefix", "cua-", "--profile", "cua"]).unwrap();
        match cli.command {
            Command::Mcp { prefix, profile } => {
                assert_eq!(prefix.as_deref(), Some("cua-"));
                assert_eq!(profile, "cua");
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(Cli::try_parse_from(["labctl", "mcp", "--profile", "bogus"]).is_err());

        let cli =
            Cli::try_parse_from(["labctl", "clipboard", "win11-1", "set", "hello", "--paste"])
                .unwrap();
        match cli.command {
            Command::Clipboard {
                machine,
                action: ClipboardCommand::Set { text, stdin, paste },
            } => {
                assert_eq!(machine, "win11-1");
                assert_eq!(text.as_deref(), Some("hello"));
                assert!(!stdin);
                assert!(paste);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // `cp --max-bytes` bounds 1..=16 MiB enforced by clap.
        assert!(Cli::try_parse_from(["labctl", "cp", "vm:/a", "./a", "--max-bytes", "0"]).is_err());
        assert!(
            Cli::try_parse_from(["labctl", "cp", "vm:/a", "./a", "--max-bytes", "16777217"])
                .is_err()
        );
    }

    #[test]
    fn push_rejects_files_larger_than_16_mib_before_reading() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("too-big.bin");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(MAX_FILE_BYTES as u64 + 1).unwrap();
        drop(f);

        let err = read_local_for_push(&big).unwrap_err();
        assert!(err.message().contains("exceeds the 16 MiB limit"), "{err}");
    }
}
