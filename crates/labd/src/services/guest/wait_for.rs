//! Bounded condition-waiting service (`POST /api/machines/{id}/wait-for`).
//!
//! Supports visual (`ScreenChange`, `ScreenSettle`), accessibility (`UiElement`, `Window`),
//! and in-guest runtime (`Port`, `Process`) wait conditions with bounded timeouts.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use lab_core::{
    CropRegion, ExecShell, GuestActRequest, GuestWaitCondition, GuestWaitForRequest,
    GuestWaitForResponse, LabError, LabResult, Machine, OsFamily, Provider, SettleOptions,
    SettleReport, UiElement, UiTreeFormat,
};
use uuid::Uuid;

use super::{emit_trajectory, load_running_guest, session, ui_tree};
use crate::auth::CurrentUser;
use crate::screenshot::decode_png_to_rgb8;
use crate::services::machines::{audit, node_for_machine};
use crate::state::AppState;

const DEFAULT_TIMEOUT_MS: u32 = 15_000;
const MIN_TIMEOUT_MS: u32 = 100;
const MAX_TIMEOUT_MS: u32 = 120_000;

const DEFAULT_POLL_MS: u32 = 250;
#[cfg(not(any(test, feature = "test-support")))]
const MIN_POLL_MS: u32 = 50;
#[cfg(any(test, feature = "test-support"))]
const MIN_POLL_MS: u32 = 5;
const MAX_POLL_MS: u32 = 5_000;

const DEFAULT_SCREEN_CHANGE_THRESHOLD: f32 = 0.005;
const PIXEL_DELTA_THRESHOLD: u8 = 8;

/// Wait until a visual, UI accessibility, TCP port, or process condition holds on a running guest.
pub(crate) async fn wait_for(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &GuestWaitForRequest,
) -> LabResult<GuestWaitForResponse> {
    validate_wait_condition(&req.condition)?;

    let timeout_ms = req
        .timeout_ms
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
    let poll_ms = req
        .poll_ms
        .unwrap_or(DEFAULT_POLL_MS)
        .clamp(MIN_POLL_MS, MAX_POLL_MS);

    let m = load_running_guest(st, user, id).await?;
    let provider = node_for_machine(st, &m).await?.provider();

    let kind_label = condition_kind_label(&req.condition);
    let wait_res = match &req.condition {
        GuestWaitCondition::ScreenChange { threshold } => {
            wait_screen_change(
                provider.as_ref(),
                &m.backend_ref,
                threshold.unwrap_or(DEFAULT_SCREEN_CHANGE_THRESHOLD),
                timeout_ms,
                poll_ms,
            )
            .await
        }
        GuestWaitCondition::ScreenSettle { settle } => {
            wait_screen_settle(
                provider.as_ref(),
                &m.backend_ref,
                settle.unwrap_or_default(),
                timeout_ms,
            )
            .await
        }
        GuestWaitCondition::UiElement {
            name,
            control_type,
            window,
        } => {
            wait_ui_element(
                st,
                &m,
                provider.as_ref(),
                name.as_deref(),
                control_type.as_deref(),
                window.as_deref(),
                timeout_ms,
                poll_ms,
            )
            .await
        }
        GuestWaitCondition::Window { title } => {
            wait_window(st, &m, provider.as_ref(), title, timeout_ms, poll_ms).await
        }
        GuestWaitCondition::Port { port, host } => {
            wait_port(
                st,
                &m,
                provider.as_ref(),
                *port,
                host.as_deref().unwrap_or("127.0.0.1"),
                timeout_ms,
                poll_ms,
            )
            .await
        }
        GuestWaitCondition::Process { name } => {
            wait_process(st, &m, provider.as_ref(), name, timeout_ms, poll_ms).await
        }
    };

    let resp = match wait_res {
        Ok(resp) => resp,
        Err(err) => {
            emit_trajectory(
                st,
                user,
                m.id,
                "guest_wait_for",
                req.intent.clone(),
                serde_json::json!({
                    "kind": kind_label,
                    "timeout_ms": timeout_ms,
                }),
                None,
                None,
                Some(err.to_string()),
            )
            .await;
            return Err(err);
        }
    };

    audit(
        st,
        user,
        "machine.wait_for",
        &m,
        serde_json::json!({
            "kind": kind_label,
            "matched": resp.matched,
            "elapsed_ms": resp.elapsed_ms,
        }),
    )
    .await?;

    emit_trajectory(
        st,
        user,
        m.id,
        "guest_wait_for",
        req.intent.clone(),
        serde_json::json!({
            "kind": kind_label,
            "matched": resp.matched,
            "elapsed_ms": resp.elapsed_ms,
            "timeout_ms": timeout_ms,
        }),
        resp.settle.as_ref().map(|s| s.settled),
        resp.settle.as_ref().map(|s| s.changed_ratio),
        None,
    )
    .await;

    Ok(resp)
}

const fn condition_kind_label(c: &GuestWaitCondition) -> &'static str {
    match c {
        GuestWaitCondition::ScreenChange { .. } => "screen_change",
        GuestWaitCondition::ScreenSettle { .. } => "screen_settle",
        GuestWaitCondition::UiElement { .. } => "ui_element",
        GuestWaitCondition::Window { .. } => "window",
        GuestWaitCondition::Port { .. } => "port",
        GuestWaitCondition::Process { .. } => "process",
    }
}

fn validate_wait_condition(cond: &GuestWaitCondition) -> LabResult<()> {
    match cond {
        GuestWaitCondition::ScreenChange { threshold } => {
            if let Some(t) = threshold
                && (!t.is_finite() || !(0.0..=1.0).contains(t))
            {
                return Err(LabError::invalid(
                    "threshold must be a finite number between 0.0 and 1.0",
                    None,
                )
                .on_field("condition.threshold"));
            }
        }
        GuestWaitCondition::ScreenSettle { .. } => {}
        GuestWaitCondition::UiElement {
            name, control_type, ..
        } => {
            let has_name = name.as_deref().is_some_and(|s| !s.trim().is_empty());
            let has_type = control_type
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
            if !has_name && !has_type {
                return Err(LabError::invalid(
                    "ui_element wait condition requires `name` and/or `control_type`",
                    None,
                )
                .on_field("condition"));
            }
        }
        GuestWaitCondition::Window { title } => {
            if title.trim().is_empty() {
                return Err(LabError::invalid("window `title` must not be empty", None)
                    .on_field("condition.title"));
            }
        }
        GuestWaitCondition::Port { port, host } => {
            if *port == 0 {
                return Err(LabError::invalid("port must be between 1 and 65535", None)
                    .on_field("condition.port"));
            }
            if let Some(h) = host {
                let trimmed = h.trim();
                if trimmed.is_empty()
                    || trimmed.len() > 253
                    || !trimmed
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'-'))
                {
                    return Err(LabError::invalid(
                        "Invalid host name or IP address in port wait condition",
                        Some("Use a hostname or IP such as \"127.0.0.1\" or \"localhost\"."),
                    )
                    .on_field("condition.host"));
                }
            }
        }
        GuestWaitCondition::Process { name } => {
            let trimmed = name.trim();
            if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
                return Err(LabError::invalid(
                    "process `name` must be 1..=128 printable characters",
                    None,
                )
                .on_field("condition.name"));
            }
        }
    }
    Ok(())
}

/// Pixel-level diff result between two RGB8 frames.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RgbDiff {
    pub changed_ratio: f32,
    pub changed_bbox: Option<CropRegion>,
}

/// Compute changed pixel fraction and bounding box between two RGB8 frames.
pub(crate) fn diff_rgb8_frames(
    w1: u32,
    h1: u32,
    rgb1: &[u8],
    w2: u32,
    h2: u32,
    rgb2: &[u8],
) -> RgbDiff {
    let expected_len = (w1 as usize)
        .checked_mul(h1 as usize)
        .and_then(|n| n.checked_mul(3));
    if w1 != w2
        || h1 != h2
        || rgb1.len() != rgb2.len()
        || w2 == 0
        || h2 == 0
        || expected_len.is_none_or(|n| rgb1.len() < n)
    {
        return RgbDiff {
            changed_ratio: 1.0,
            changed_bbox: (w2 > 0 && h2 > 0).then_some(CropRegion {
                x: 0,
                y: 0,
                w: w2,
                h: h2,
            }),
        };
    }
    let total = u64::from(w1) * u64::from(h1);
    let mut changed = 0u64;
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;

    for y in 0..h1 {
        let row_off = (y as usize) * (w1 as usize) * 3;
        for x in 0..w1 {
            let i = row_off + (x as usize) * 3;
            let dr = rgb1[i].abs_diff(rgb2[i]);
            let dg = rgb1[i + 1].abs_diff(rgb2[i + 1]);
            let db = rgb1[i + 2].abs_diff(rgb2[i + 2]);
            if dr.max(dg).max(db) >= PIXEL_DELTA_THRESHOLD {
                changed += 1;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }

    let changed_ratio = (changed as f32) / (total as f32);
    let changed_bbox = (changed > 0).then_some(CropRegion {
        x: min_x,
        y: min_y,
        w: max_x - min_x + 1,
        h: max_y - min_y + 1,
    });
    RgbDiff {
        changed_ratio,
        changed_bbox,
    }
}

async fn wait_screen_change(
    provider: &dyn Provider,
    backend_ref: &str,
    threshold: f32,
    timeout_ms: u32,
    poll_ms: u32,
) -> LabResult<GuestWaitForResponse> {
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_millis(u64::from(timeout_ms));
    let poll = Duration::from_millis(u64::from(poll_ms));

    let cua = provider.require_cua()?;
    let base_png = cua.screenshot(backend_ref).await?;
    let (bw, bh, base_rgb) = tokio::task::spawn_blocking(move || decode_png_to_rgb8(&base_png))
        .await
        .map_err(crate::error::internal)??;
    let base_rgb = std::sync::Arc::new(base_rgb);
    let mut last_diff = RgbDiff {
        changed_ratio: 0.0,
        changed_bbox: None,
    };

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            let elapsed_ms = started.elapsed().as_millis() as u64;
            return Ok(GuestWaitForResponse {
                matched: false,
                elapsed_ms,
                detail: Some(format!(
                    "Screen did not change by >= {:.4} within {timeout_ms}ms (last delta {:.4})",
                    threshold, last_diff.changed_ratio
                )),
                settle: Some(SettleReport {
                    settled: false,
                    changed_ratio: last_diff.changed_ratio,
                    elapsed_ms,
                    changed_bbox: last_diff.changed_bbox,
                }),
            });
        }
        tokio::time::sleep(poll.min(deadline.saturating_duration_since(now))).await;

        let cur_png = cua.screenshot(backend_ref).await?;
        let base_ref = base_rgb.clone();
        last_diff = tokio::task::spawn_blocking(move || -> LabResult<RgbDiff> {
            let (cw, ch, cur_rgb) = decode_png_to_rgb8(&cur_png)?;
            Ok(diff_rgb8_frames(bw, bh, &base_ref, cw, ch, &cur_rgb))
        })
        .await
        .map_err(crate::error::internal)??;
        if last_diff.changed_ratio >= threshold {
            let elapsed_ms = started.elapsed().as_millis() as u64;
            return Ok(GuestWaitForResponse {
                matched: true,
                elapsed_ms,
                detail: Some(format!(
                    "Screen changed ({:.2}% of pixels)",
                    last_diff.changed_ratio * 100.0
                )),
                settle: Some(SettleReport {
                    settled: false,
                    changed_ratio: last_diff.changed_ratio,
                    elapsed_ms,
                    changed_bbox: last_diff.changed_bbox,
                }),
            });
        }
    }
}

async fn wait_screen_settle(
    provider: &dyn Provider,
    backend_ref: &str,
    mut opts: SettleOptions,
    timeout_ms: u32,
) -> LabResult<GuestWaitForResponse> {
    if opts.timeout_ms.is_none() {
        opts.timeout_ms = Some(timeout_ms);
    }
    let started = tokio::time::Instant::now();

    // Fast path: delegate to worker-side RFB visual-settle gate via `execute_guest_act` when the
    // worker implements it (returns `settle: Some(report)`).
    let probe_req = GuestActRequest {
        steps: Vec::new(),
        settle: Some(opts),
        include_screenshot: false,
        ..GuestActRequest::default()
    };
    let cua = provider.require_cua()?;
    if let Ok(act_resp) = cua.execute_guest_act(backend_ref, &probe_req).await
        && let Some(report) = act_resp.settle
    {
        let elapsed_ms = started.elapsed().as_millis() as u64;
        return Ok(GuestWaitForResponse {
            matched: report.settled,
            elapsed_ms,
            detail: Some(if report.settled {
                format!("Screen settled in {}ms", report.elapsed_ms)
            } else {
                format!(
                    "Screen did not settle within {}ms",
                    opts.effective_timeout_ms()
                )
            }),
            settle: Some(report),
        });
    }

    // Fallback: controller-side screenshot polling.
    let grace = Duration::from_millis(u64::from(opts.effective_grace_ms()));
    let poll = Duration::from_millis(u64::from(opts.effective_poll_ms().max(MIN_POLL_MS)));
    let stable_target = Duration::from_millis(u64::from(opts.effective_stable_ms()));
    let cap = Duration::from_millis(u64::from(
        opts.effective_timeout_ms()
            .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS),
    ));
    let threshold = opts.effective_threshold().clamp(0.0, 1.0);
    let deadline = started + cap;

    let initial_png = cua.screenshot(backend_ref).await?;
    let (iw, ih, initial_rgb) =
        tokio::task::spawn_blocking(move || decode_png_to_rgb8(&initial_png))
            .await
            .map_err(crate::error::internal)??;
    let initial_rgb = std::sync::Arc::new(initial_rgb);
    if !grace.is_zero() {
        let now = tokio::time::Instant::now();
        if now < deadline {
            tokio::time::sleep(grace.min(deadline.saturating_duration_since(now))).await;
        }
    }

    let mut prev = (iw, ih, initial_rgb.clone());
    let mut stable_since: Option<tokio::time::Instant> = None;

    loop {
        let cur_png = cua.screenshot(backend_ref).await?;
        let prev_for_diff = (prev.0, prev.1, prev.2.clone());
        let (cur_w, cur_h, cur_rgb, step_diff) = tokio::task::spawn_blocking(
            move || -> LabResult<(u32, u32, std::sync::Arc<Vec<u8>>, RgbDiff)> {
                let (cw, ch, crgb) = decode_png_to_rgb8(&cur_png)?;
                let diff = diff_rgb8_frames(
                    prev_for_diff.0,
                    prev_for_diff.1,
                    &prev_for_diff.2,
                    cw,
                    ch,
                    &crgb,
                );
                Ok((cw, ch, std::sync::Arc::new(crgb), diff))
            },
        )
        .await
        .map_err(crate::error::internal)??;
        let now = tokio::time::Instant::now();

        if step_diff.changed_ratio <= threshold {
            let since = *stable_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= stable_target {
                let init_ref = initial_rgb.clone();
                let cur_ref = cur_rgb.clone();
                let total_diff = tokio::task::spawn_blocking(move || {
                    diff_rgb8_frames(iw, ih, &init_ref, cur_w, cur_h, &cur_ref)
                })
                .await
                .map_err(crate::error::internal)?;
                let elapsed_ms = started.elapsed().as_millis() as u64;
                return Ok(GuestWaitForResponse {
                    matched: true,
                    elapsed_ms,
                    detail: Some(format!("Screen settled in {elapsed_ms}ms")),
                    settle: Some(SettleReport {
                        settled: true,
                        changed_ratio: total_diff.changed_ratio,
                        elapsed_ms,
                        changed_bbox: total_diff.changed_bbox,
                    }),
                });
            }
        } else {
            stable_since = None;
        }

        if now >= deadline {
            let init_ref = initial_rgb.clone();
            let cur_ref = cur_rgb.clone();
            let total_diff = tokio::task::spawn_blocking(move || {
                diff_rgb8_frames(iw, ih, &init_ref, cur_w, cur_h, &cur_ref)
            })
            .await
            .map_err(crate::error::internal)?;
            let elapsed_ms = started.elapsed().as_millis() as u64;
            return Ok(GuestWaitForResponse {
                matched: false,
                elapsed_ms,
                detail: Some(format!(
                    "Screen did not settle within {}ms",
                    cap.as_millis()
                )),
                settle: Some(SettleReport {
                    settled: false,
                    changed_ratio: total_diff.changed_ratio,
                    elapsed_ms,
                    changed_bbox: total_diff.changed_bbox,
                }),
            });
        }

        prev = (cur_w, cur_h, cur_rgb);
        tokio::time::sleep(poll.min(deadline.saturating_duration_since(now))).await;
    }
}

fn find_matching_element<'a>(
    elements: &'a [UiElement],
    name_needle: Option<&str>,
    type_needle: Option<&str>,
) -> Option<&'a UiElement> {
    for el in elements {
        let name_ok = name_needle.is_none_or(|n| {
            el.name
                .to_ascii_lowercase()
                .contains(&n.to_ascii_lowercase())
        });
        let type_ok = type_needle.is_none_or(|t| {
            let el_t = el.control_type.to_ascii_lowercase();
            let want = t.to_ascii_lowercase();
            el_t == want || el_t.contains(&want)
        });
        if name_ok && type_ok {
            return Some(el);
        }
        if let Some(child) = find_matching_element(&el.children, name_needle, type_needle) {
            return Some(child);
        }
    }
    None
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal polling helper forwarding validated wait_for parameters"
)]
async fn wait_ui_element(
    st: &AppState,
    m: &Machine,
    provider: &dyn Provider,
    name: Option<&str>,
    control_type: Option<&str>,
    window: Option<&str>,
    timeout_ms: u32,
    poll_ms: u32,
) -> LabResult<GuestWaitForResponse> {
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_millis(u64::from(timeout_ms));
    let poll = Duration::from_millis(u64::from(poll_ms));

    loop {
        if let Ok(tree) =
            ui_tree::fetch_ui_tree_raw(st, m, provider, window, 4, 200, UiTreeFormat::Json).await
            && let Some(el) = find_matching_element(&tree.elements, name, control_type)
        {
            let elapsed_ms = started.elapsed().as_millis() as u64;
            let rid = el.ref_id.as_deref().unwrap_or("?");
            return Ok(GuestWaitForResponse {
                matched: true,
                elapsed_ms,
                detail: Some(format!(
                    "Matched UI element {rid} ({}, epoch {})",
                    el.control_type, tree.epoch
                )),
                settle: None,
            });
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(GuestWaitForResponse {
                matched: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
                detail: Some(format!(
                    "No matching UI element appeared within {timeout_ms}ms"
                )),
                settle: None,
            });
        }
        tokio::time::sleep(poll.min(deadline.saturating_duration_since(now))).await;
    }
}

async fn wait_window(
    st: &AppState,
    m: &Machine,
    provider: &dyn Provider,
    title: &str,
    timeout_ms: u32,
    poll_ms: u32,
) -> LabResult<GuestWaitForResponse> {
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_millis(u64::from(timeout_ms));
    let poll = Duration::from_millis(u64::from(poll_ms));
    let needle = title.trim().to_ascii_lowercase();

    loop {
        if let Ok(tree) = ui_tree::fetch_ui_tree_raw(
            st,
            m,
            provider,
            Some(title.trim()),
            1,
            10,
            UiTreeFormat::Json,
        )
        .await
            && let Some(w) = tree
                .windows
                .iter()
                .find(|w| w.title.to_ascii_lowercase().contains(&needle))
        {
            return Ok(GuestWaitForResponse {
                matched: true,
                elapsed_ms: started.elapsed().as_millis() as u64,
                detail: Some(format!("Window '{}' appeared", w.title)),
                settle: None,
            });
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(GuestWaitForResponse {
                matched: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
                detail: Some(format!(
                    "No window matching '{title}' appeared within {timeout_ms}ms"
                )),
                settle: None,
            });
        }
        tokio::time::sleep(poll.min(deadline.saturating_duration_since(now))).await;
    }
}

async fn wait_port(
    st: &AppState,
    m: &Machine,
    provider: &dyn Provider,
    port: u16,
    host: &str,
    timeout_ms: u32,
    poll_ms: u32,
) -> LabResult<GuestWaitForResponse> {
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_millis(u64::from(timeout_ms));
    let poll = Duration::from_millis(u64::from(poll_ms));

    let (shell, script) = match m.os {
        OsFamily::Windows => (
            ExecShell::PowerShell,
            format!(
                "$c = New-Object System.Net.Sockets.TcpClient; \
                 try {{ $ar = $c.BeginConnect('{host}', {port}, $null, $null); \
                 if ($ar.AsyncWaitHandle.WaitOne(1000, $false) -and $c.Connected) {{ exit 0 }} else {{ exit 1 }} }} \
                 catch {{ exit 1 }} finally {{ $c.Dispose() }}"
            ),
        ),
        OsFamily::Linux | OsFamily::MacOs => (
            ExecShell::Sh,
            format!(
                "if command -v python3 >/dev/null 2>&1; then \
                   python3 -c \"import socket,sys; s=socket.create_connection(('{host}', {port}), 1); s.close()\" 2>/dev/null; \
                 elif command -v nc >/dev/null 2>&1; then \
                   nc -z -w 1 '{host}' {port} >/dev/null 2>&1; \
                 else \
                   exit 1; \
                 fi"
            ),
        ),
    };

    loop {
        let probe_timeout = Duration::from_secs(5).min(
            deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .max(Duration::from_secs(1)),
        );
        if let Ok(out) = session::run_guest_command(
            st,
            m,
            provider,
            &script,
            &[],
            Some(shell),
            false,
            probe_timeout,
        )
        .await
            && out.exit_code == 0
        {
            return Ok(GuestWaitForResponse {
                matched: true,
                elapsed_ms: started.elapsed().as_millis() as u64,
                detail: Some(format!("TCP {host}:{port} is accepting connections")),
                settle: None,
            });
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(GuestWaitForResponse {
                matched: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
                detail: Some(format!(
                    "TCP {host}:{port} was not reachable within {timeout_ms}ms"
                )),
                settle: None,
            });
        }
        tokio::time::sleep(poll.min(deadline.saturating_duration_since(now))).await;
    }
}

/// Escape POSIX Extended Regular Expression (`ERE`) metacharacters so `pgrep -fi`
/// performs a literal case-insensitive substring match without regex injection.
fn escape_posix_ere(literal: &str) -> String {
    let mut out = String::with_capacity(literal.len());
    for ch in literal.chars() {
        if matches!(
            ch,
            '\\' | '.' | '[' | ']' | '(' | ')' | '{' | '}' | '*' | '+' | '?' | '^' | '$' | '|'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn build_wait_process_script(os: OsFamily, name: &str) -> (ExecShell, String) {
    let trimmed = name.trim();
    match os {
        OsFamily::Windows => {
            let name_b64 = B64.encode(trimmed.as_bytes());
            (
                ExecShell::PowerShell,
                format!(
                    "$n = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{name_b64}')).Trim(); \
                     $base = $n -replace '\\.exe$', ''; \
                     if (@(Get-Process -ErrorAction SilentlyContinue | Where-Object {{ $_.ProcessName -ieq $base -or $_.ProcessName -ieq $n }}).Count -gt 0) {{ exit 0 }} else {{ exit 1 }}"
                ),
            )
        }
        OsFamily::Linux | OsFamily::MacOs => {
            let escaped = escape_posix_ere(trimmed);
            let pattern_b64 = B64.encode(escaped.as_bytes());
            (
                ExecShell::Sh,
                format!(
                    "PATTERN=$(printf '%s' '{pattern_b64}' | base64 -d 2>/dev/null || printf '%s' '{pattern_b64}' | base64 -D 2>/dev/null); \
                     if pgrep -fi -- \"$PATTERN\" >/dev/null 2>&1; then exit 0; else exit 1; fi"
                ),
            )
        }
    }
}

async fn wait_process(
    st: &AppState,
    m: &Machine,
    provider: &dyn Provider,
    name: &str,
    timeout_ms: u32,
    poll_ms: u32,
) -> LabResult<GuestWaitForResponse> {
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_millis(u64::from(timeout_ms));
    let poll = Duration::from_millis(u64::from(poll_ms));

    let (shell, script) = build_wait_process_script(m.os, name);

    loop {
        let probe_timeout = Duration::from_secs(5).min(
            deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .max(Duration::from_secs(1)),
        );
        if let Ok(out) = session::run_guest_command(
            st,
            m,
            provider,
            &script,
            &[],
            Some(shell),
            false,
            probe_timeout,
        )
        .await
            && out.exit_code == 0
        {
            return Ok(GuestWaitForResponse {
                matched: true,
                elapsed_ms: started.elapsed().as_millis() as u64,
                detail: Some(format!("Process '{name}' is running")),
                settle: None,
            });
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(GuestWaitForResponse {
                matched: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
                detail: Some(format!(
                    "Process '{name}' was not running within {timeout_ms}ms"
                )),
                settle: None,
            });
        }
        tokio::time::sleep(poll.min(deadline.saturating_duration_since(now))).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_rgb8_frames_computes_changed_ratio_and_bbox() {
        let a = vec![10u8; 10 * 10 * 3];
        let mut b = a.clone();
        // Mutate pixels at (2, 3) and (5, 7) by > threshold.
        for (x, y) in [(2usize, 3usize), (5, 7)] {
            let idx = (y * 10 + x) * 3;
            b[idx] = 200;
        }
        let diff = diff_rgb8_frames(10, 10, &a, 10, 10, &b);
        assert!((diff.changed_ratio - 0.02).abs() < 1e-6);
        assert_eq!(
            diff.changed_bbox,
            Some(CropRegion {
                x: 2,
                y: 3,
                w: 4,
                h: 5
            })
        );
    }

    #[test]
    fn validate_wait_condition_rejects_bad_inputs() {
        assert!(
            validate_wait_condition(&GuestWaitCondition::Port {
                port: 0,
                host: None
            })
            .is_err()
        );
        assert!(
            validate_wait_condition(&GuestWaitCondition::Port {
                port: 80,
                host: Some("127.0.0.1; rm -rf /".into())
            })
            .is_err()
        );
        assert!(
            validate_wait_condition(&GuestWaitCondition::UiElement {
                name: None,
                control_type: Some("   ".into()),
                window: None
            })
            .is_err()
        );
        assert!(
            validate_wait_condition(&GuestWaitCondition::Port {
                port: 8080,
                host: Some("127.0.0.1".into())
            })
            .is_ok()
        );
    }

    #[test]
    fn escape_posix_ere_escapes_all_regex_metacharacters() {
        assert_eq!(escape_posix_ere("a.b[0]+(foo)"), r"a\.b\[0\]\+\(foo\)");
        assert_eq!(
            escape_posix_ere(r"c++|g^{1,2}?$*\"),
            r"c\+\+\|g\^\{1,2\}\?\$\*\\"
        );
        assert_eq!(escape_posix_ere("firefox-esr"), "firefox-esr");
    }

    #[test]
    fn build_wait_process_script_encodes_escaped_ere_pattern_on_unix() {
        let raw = "  a.b[0]+(foo)  ";
        let expected_b64 = B64.encode(r"a\.b\[0\]\+\(foo\)".as_bytes());
        let raw_b64 = B64.encode("a.b[0]+(foo)".as_bytes());

        for os in [OsFamily::Linux, OsFamily::MacOs] {
            let (shell, script) = build_wait_process_script(os, raw);
            assert_eq!(shell, ExecShell::Sh);
            assert!(
                script.contains(&expected_b64),
                "script must encode ERE-escaped pattern for {os:?}: {script}"
            );
            assert!(
                !script.contains(&raw_b64),
                "script must not pass unescaped regex metacharacters for {os:?}: {script}"
            );
            assert!(script.contains("pgrep -fi -- \"$PATTERN\""));
        }
    }
}
