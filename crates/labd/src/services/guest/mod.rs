//! Guest-interaction domain services backing `/api/machines/{id}/{exec,screenshot,files,unlock,keys,mouse,release-inputs,wait-guest,ui-tree,focus-window,act,wait-for,clipboard}`.

pub(crate) mod act;
pub(crate) mod clipboard;
pub(crate) mod exec;
pub(crate) mod files;
pub(crate) mod input;
pub mod session;
pub mod ui_tree;
pub(crate) mod unlock;
pub(crate) mod wait_for;

use std::time::Duration;

use lab_core::{DisplayGeometry, LabError, LabResult, Machine, MachineState};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::screenshot::{ProcessedScreenshot, ScreenshotOptions};
use crate::services::machines::{load_usable, node_for_machine};
use crate::services::trajectory::{NewTrajectoryEvent, actor_label, append_event};
use crate::state::AppState;

pub(crate) use act::act;
pub(crate) use clipboard::clipboard;
pub use clipboard::{CLIPBOARD_B64_PREFIX, MAX_CLIPBOARD_BYTES};
pub use exec::MAX_EXEC_OUTPUT_BYTES;
pub(crate) use exec::{exec_command, wait_guest};
pub use files::MAX_FILE_BYTES;
pub(crate) use files::{PUSH_BODY_LIMIT_BYTES, pull_file, push_file};
pub(crate) use input::{mouse, release_inputs, send_keys};
pub use ui_tree::UITREE_JSON_PREFIX;
pub(crate) use ui_tree::{FocusWindowResponse, focus_window, ui_tree};
pub(crate) use unlock::unlock;
pub(crate) use wait_for::wait_for;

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
        // Self-healing live check: if DB state lagged behind the hypervisor (e.g. transient
        // `Paused` during snapshot or stale `Stopped` right after boot) while no job owns the
        // machine, probe the online node once before refusing guest ops.
        if matches!(
            m.state,
            MachineState::Paused
                | MachineState::Stopped
                | MachineState::Starting
                | MachineState::Unknown
        ) && !st.jobs.machine_busy(m.id)
            && let Ok(node) = node_for_machine(st, &m).await
        {
            let provider = node.provider();
            if provider.state(&m.backend_ref).await.ok() == Some(MachineState::Running) {
                let ip = provider.ip_address(&m.backend_ref).await.ok().flatten();
                if let Ok(refreshed) = crate::services::machines::set_state(
                    st,
                    m.id,
                    MachineState::Running,
                    ip.as_deref(),
                )
                .await
                {
                    return Ok(refreshed);
                }
                let mut live = m;
                live.state = MachineState::Running;
                if ip.is_some() {
                    live.ip_address = ip;
                }
                return Ok(live);
            }
        }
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

/// Ensure agent input on `machine_id` is not paused by a pending `HITL` gate or active
/// out-of-band verifier Runbook (with restart-safe PostgreSQL fallback on cache miss).
pub(super) async fn require_hitl_unpaused(st: &AppState, machine_id: Uuid) -> LabResult<()> {
    if st
        .hitl
        .is_paused_checked(&st.db, machine_id)
        .await?
        .is_some()
    {
        st.hitl.require_unpaused(machine_id)?;
    }
    Ok(())
}

/// Best-effort non-fatal trajectory event emission for guest CUA endpoints.
#[expect(
    clippy::too_many_arguments,
    reason = "concise helper forwarding structured trajectory fields without boilerplate"
)]
pub(super) async fn emit_trajectory(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    tool: &str,
    intent: Option<String>,
    args_redacted: serde_json::Value,
    settled: Option<bool>,
    changed_ratio: Option<f32>,
    error: Option<String>,
) {
    if let Err(e) = append_event(
        st,
        NewTrajectoryEvent {
            machine_id,
            actor: actor_label(user),
            tool: tool.to_owned(),
            intent,
            args_redacted,
            settled,
            changed_ratio,
            pre_hash: None,
            post_hash: None,
            error,
        },
    )
    .await
    {
        tracing::warn!(error = %e, machine_id = %machine_id, tool, "trajectory append failed");
    }
}

/// Capture and optionally crop, grid-overlay, downscale, and PNG/WebP-encode a live screenshot
/// of a running guest, refreshing the per-machine [`input::DisplayGeometryCache`].
///
/// Set `record_trajectory` to `false` for background UI previews (`?preview=true`) so thumbnail
/// polling does not emit `guest_screenshot` trajectory events.
pub(crate) async fn capture_screenshot(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    mut opts: ScreenshotOptions,
    record_trajectory: bool,
) -> LabResult<ProcessedScreenshot> {
    let m = load_running_guest(st, user, id).await?;
    let provider = node_for_machine(st, &m).await?.provider();
    let grid = opts.grid;
    let has_crop = opts.crop.is_some();
    let max_long_edge = opts.max_long_edge;
    let requested_format = opts.format;

    let screenshot_res = match provider.require_cua() {
        Ok(cua) => cua.screenshot(&m.backend_ref).await,
        Err(err) => Err(err),
    };
    let raw_png = match screenshot_res {
        Ok(bytes) => bytes,
        Err(err) => {
            if record_trajectory {
                emit_trajectory(
                    st,
                    user,
                    m.id,
                    "guest_screenshot",
                    None,
                    serde_json::json!({
                        "format": requested_format,
                        "grid": grid,
                        "has_crop": has_crop,
                        "max_long_edge": max_long_edge,
                    }),
                    None,
                    None,
                    Some(err.to_string()),
                )
                .await;
            }
            return Err(err);
        }
    };

    // Use cached geometry for logical/scale metadata when available, avoiding an extra RPC.
    if opts.geometry.is_none() {
        opts.geometry = st.display_geometry_cache.get(m.id);
    }

    let processed_res = tokio::task::spawn_blocking(move || {
        crate::screenshot::process_screenshot_with_options(&raw_png, opts)
    })
    .await
    .map_err(crate::error::internal)?;

    let processed = match processed_res {
        Ok(p) => p,
        Err(err) => {
            if record_trajectory {
                emit_trajectory(
                    st,
                    user,
                    m.id,
                    "guest_screenshot",
                    None,
                    serde_json::json!({
                        "format": requested_format,
                        "grid": grid,
                        "has_crop": has_crop,
                        "max_long_edge": max_long_edge,
                    }),
                    None,
                    None,
                    Some(err.to_string()),
                )
                .await;
            }
            return Err(err);
        }
    };

    if processed.full_width > 0 && processed.full_height > 0 {
        st.display_geometry_cache.put(
            m.id,
            DisplayGeometry::from_physical_with_scale(
                processed.full_width,
                processed.full_height,
                processed.scale_factor,
            ),
        );
    }

    if record_trajectory {
        emit_trajectory(
            st,
            user,
            m.id,
            "guest_screenshot",
            None,
            serde_json::json!({
                "format": processed.format,
                "width": processed.width,
                "height": processed.height,
                "full_width": processed.full_width,
                "full_height": processed.full_height,
                "grid": grid,
                "has_crop": has_crop,
                "max_long_edge": max_long_edge,
            }),
            None,
            None,
            None,
        )
        .await;
    }

    Ok(processed)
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
