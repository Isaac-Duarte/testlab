//! Guest-interaction domain services backing `/api/machines/{id}/{exec,screenshot,files,unlock,keys,mouse,wait-guest,ui-tree,clipboard}`.

pub(crate) mod clipboard;
pub(crate) mod exec;
pub(crate) mod files;
pub(crate) mod input;
pub(crate) mod session;
pub(crate) mod ui_tree;
pub(crate) mod unlock;

use std::time::Duration;

use lab_core::{LabError, LabResult, Machine, MachineState};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::screenshot::{CropRegion, ProcessedScreenshot};
use crate::services::machines::{load_usable, node_for_machine};
use crate::state::AppState;

pub(crate) use clipboard::clipboard;
#[cfg(test)]
pub(crate) use clipboard::{CLIPBOARD_B64_PREFIX, MAX_CLIPBOARD_BYTES};
#[cfg(test)]
pub(crate) use exec::MAX_EXEC_OUTPUT_BYTES;
pub(crate) use exec::{exec_command, wait_guest};
#[cfg(test)]
pub(crate) use files::MAX_FILE_BYTES;
pub(crate) use files::{PUSH_BODY_LIMIT_BYTES, pull_file, push_file};
pub(crate) use input::{mouse, send_keys};
#[cfg(test)]
pub(crate) use ui_tree::UITREE_JSON_PREFIX;
pub(crate) use ui_tree::ui_tree;
pub(crate) use unlock::unlock;

/// Load a Testlab-created running machine that `user` may use (owner, admin, or shared).
pub(super) async fn load_running_guest(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
) -> LabResult<Machine> {
    let m = load_usable(st, user, id).await?;
    if m.imported {
        return Err(LabError::forbidden(
            format!(
                "{} is an imported machine, so guest operations are not allowed",
                m.name
            ),
            Some(
                "Only machines created by Testlab allow guest commands, screenshots, and file transfers.",
            ),
        ));
    }
    if m.state != MachineState::Running {
        return Err(LabError::conflict(
            format!("Machine must be running ({} is not running)", m.name),
            Some("Start the machine first."),
        ));
    }
    Ok(m)
}

/// Truncate `s` to at most `max_bytes` UTF-8 bytes on a valid char boundary.
/// Returns `(truncated_string, was_truncated)`.
pub(super) fn truncate_utf8(mut s: String, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    (s, true)
}

pub(super) async fn pause_ms(ms: u64) {
    if ms > 0 {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
}

/// Capture and optionally crop / grid-overlay a live PNG screenshot of a running guest.
pub(crate) async fn capture_screenshot(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    crop: Option<CropRegion>,
    grid: bool,
) -> LabResult<ProcessedScreenshot> {
    let m = load_running_guest(st, user, id).await?;
    let provider = node_for_machine(st, &m).await?.provider();
    let raw_png = provider.screenshot(&m.backend_ref).await?;
    crate::screenshot::process_screenshot(&raw_png, crop, grid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_utf8_respects_char_boundaries() {
        let s = "héllo".to_owned(); // 'é' is 2 bytes: bytes 1..3
        let (out, trunc) = truncate_utf8(s, 2);
        assert!(trunc);
        assert_eq!(out, "h");
    }
}
