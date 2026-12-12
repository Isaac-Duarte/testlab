//! Batched sequential macro actions (`guest_act`) and visual-settle reporting contracts.

use crate::{LabError, LabResult, MouseButton, UnicodeMode};

pub use super::act_exec::execute_guest_act_default;
use super::screenshot::{CropRegion, ScreenshotFormat, ScreenshotMeta};

/// Default visual-settle grace period before first framebuffer diff poll (ms).
pub const DEFAULT_SETTLE_GRACE_MS: u32 = 100;
/// Default visual-settle poll cadence between consecutive frames (ms).
pub const DEFAULT_SETTLE_POLL_MS: u32 = 75;
/// Default consecutive quiet duration required to declare the screen settled (ms).
pub const DEFAULT_SETTLE_STABLE_MS: u32 = 300;
/// Default visual-settle upper bound timeout (ms).
pub const DEFAULT_SETTLE_TIMEOUT_MS: u32 = 3_000;
/// Default changed-pixel fraction below which consecutive frames count as stable.
pub const DEFAULT_SETTLE_THRESHOLD: f32 = 0.002;

api_type! {
    /// Visual-settle gating parameters executed on the worker node after actions complete.
    #[derive(Copy, Default)]
    pub struct SettleOptions {
        /// Initial wait before the first framebuffer poll in milliseconds (default 100).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub grace_ms: Option<u32>,
        /// Interval between consecutive framebuffer diff polls in milliseconds (default 75).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub poll_ms: Option<u32>,
        /// Required consecutive stable duration in milliseconds to declare settled (default 300).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub stable_ms: Option<u32>,
        /// Maximum total settle wait cap in milliseconds (default 3000).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub timeout_ms: Option<u32>,
        /// Fraction of changed pixels (`0.0..=1.0`) below which frames count as stable (default 0.002).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub threshold: Option<f32>,
    }

    /// Summary of visual-settle observation after executing guest action(s).
    pub struct SettleReport {
        /// `true` if the screen stabilized before `timeout_ms` elapsed.
        pub settled: bool,
        /// Fraction of pixels (`0.0..=1.0`) that changed between pre-action and post-action frames.
        pub changed_ratio: f32,
        /// Total milliseconds spent waiting for visual settle.
        pub elapsed_ms: u64,
        /// Bounding box of the changed framebuffer region in full-screen pixels, if any change occurred.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub changed_bbox: Option<CropRegion>,
    }

    /// One atomic step in a batched [`GuestActRequest`].
    #[serde(tag = "action", rename_all = "snake_case")]
    pub enum GuestActStep {
        /// Left-click at `(x, y)` or an epoch-scoped `target_ref`.
        Click {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            x: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            y: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            target_ref: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            epoch: Option<u64>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[ts(as = "Option<Vec<String>>", optional)]
            modifiers: Vec<String>,
        },
        /// Double-click at `(x, y)` or an epoch-scoped `target_ref`.
        DoubleClick {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            x: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            y: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            target_ref: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            epoch: Option<u64>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[ts(as = "Option<Vec<String>>", optional)]
            modifiers: Vec<String>,
        },
        /// Triple-click (select line/paragraph) at `(x, y)` or an epoch-scoped `target_ref`.
        TripleClick {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            x: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            y: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            target_ref: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            epoch: Option<u64>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[ts(as = "Option<Vec<String>>", optional)]
            modifiers: Vec<String>,
        },
        /// Right-click at `(x, y)` or an epoch-scoped `target_ref`.
        RightClick {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            x: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            y: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            target_ref: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            epoch: Option<u64>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[ts(as = "Option<Vec<String>>", optional)]
            modifiers: Vec<String>,
        },
        /// Middle-click at `(x, y)` or an epoch-scoped `target_ref`.
        MiddleClick {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            x: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            y: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            target_ref: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            epoch: Option<u64>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[ts(as = "Option<Vec<String>>", optional)]
            modifiers: Vec<String>,
        },
        /// Move the pointer to `(x, y)` or an epoch-scoped `target_ref`.
        Move {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            x: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            y: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            target_ref: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            epoch: Option<u64>,
        },
        /// Press and hold a mouse button (defaults to left) at `(x, y)` or `target_ref`.
        MouseDown {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            x: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            y: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            target_ref: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            epoch: Option<u64>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            button: Option<MouseButton>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[ts(as = "Option<Vec<String>>", optional)]
            modifiers: Vec<String>,
        },
        /// Release a held mouse button (defaults to left) at `(x, y)` or `target_ref`.
        MouseUp {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            x: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            y: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            target_ref: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            epoch: Option<u64>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            button: Option<MouseButton>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[ts(as = "Option<Vec<String>>", optional)]
            modifiers: Vec<String>,
        },
        /// Drag from `(x, y)` to `(to_x, to_y)` with smooth interpolation.
        Drag {
            x: u32,
            y: u32,
            to_x: u32,
            to_y: u32,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[ts(as = "Option<Vec<String>>", optional)]
            modifiers: Vec<String>,
        },
        /// Scroll vertically (`delta_y`, positive = up) and/or horizontally (`delta_x`, positive = right).
        Scroll {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            x: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            y: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            target_ref: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            epoch: Option<u64>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            delta_y: Option<i32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            delta_x: Option<i32>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[ts(as = "Option<Vec<String>>", optional)]
            modifiers: Vec<String>,
        },
        /// Type text into the focused guest input field.
        Type {
            text: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            delay_ms: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            unicode_mode: Option<UnicodeMode>,
        },
        /// Press one or more named key chords sequentially (e.g. `["Ctrl+A", "Backspace"]`).
        Key {
            keys: Vec<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            delay_ms: Option<u32>,
        },
        /// Hold a named key chord for `hold_ms` milliseconds, then release.
        HoldKey {
            keys: Vec<String>,
            hold_ms: u32,
        },
        /// Wait `ms` milliseconds between steps.
        Sleep {
            ms: u32,
        },
    }

    /// `POST /api/machines/{id}/act`: execute a sequential macro of input steps on the worker,
    /// optionally gated by visual settle and returning a single post-action screenshot.
    #[derive(Default)]
    pub struct GuestActRequest {
        /// Ordered sequence of actions executed strictly sequentially, failing fast on first error.
        pub steps: Vec<GuestActStep>,
        /// Optional visual-settle gating parameters evaluated after the final step.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub settle: Option<SettleOptions>,
        /// When `true`, attach a post-action (or fail-fast) screenshot in [`GuestActResponse`].
        #[serde(default)]
        #[ts(as = "Option<bool>", optional)]
        pub include_screenshot: bool,
        /// Optional maximum long-edge pixel dimension for the returned screenshot (e.g. `1280`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub max_long_edge: Option<u32>,
        /// Optional image encoding format (`png` or `webp`) for the returned screenshot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub format: Option<ScreenshotFormat>,
        /// Optional intent narrative recorded in trajectory logs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub intent: Option<String>,
        /// Optional framebuffer width hint paired with `screen_height` for coordinate scaling.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub screen_width: Option<u32>,
        /// Optional framebuffer height hint paired with `screen_width` for coordinate scaling.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub screen_height: Option<u32>,
    }

    /// Response of `POST /api/machines/{id}/act`.
    pub struct GuestActResponse {
        /// Number of steps completed cleanly before finishing or failing fast.
        pub steps_executed: u32,
        /// Zero-based index of the first step that failed when execution stopped early.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub failed_step: Option<u32>,
        /// Error message for `failed_step`, if execution stopped early.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub error: Option<String>,
        /// Visual-settle report when settle gating was requested or performed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub settle: Option<SettleReport>,
        /// Standard base64-encoded screenshot when `include_screenshot` was `true`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub screenshot_base64: Option<String>,
        /// Coordinate and format metadata for `screenshot_base64`, when present.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub screenshot_meta: Option<ScreenshotMeta>,
    }
}

impl SettleOptions {
    /// Effective grace period in milliseconds.
    #[must_use]
    pub const fn effective_grace_ms(&self) -> u32 {
        match self.grace_ms {
            Some(v) => v,
            None => DEFAULT_SETTLE_GRACE_MS,
        }
    }

    /// Effective poll interval in milliseconds.
    #[must_use]
    pub const fn effective_poll_ms(&self) -> u32 {
        match self.poll_ms {
            Some(v) => v,
            None => DEFAULT_SETTLE_POLL_MS,
        }
    }

    /// Effective consecutive stable window in milliseconds.
    #[must_use]
    pub const fn effective_stable_ms(&self) -> u32 {
        match self.stable_ms {
            Some(v) => v,
            None => DEFAULT_SETTLE_STABLE_MS,
        }
    }

    /// Effective maximum settle timeout in milliseconds.
    #[must_use]
    pub const fn effective_timeout_ms(&self) -> u32 {
        match self.timeout_ms {
            Some(v) => v,
            None => DEFAULT_SETTLE_TIMEOUT_MS,
        }
    }

    /// Effective changed-pixel fraction threshold (`0.0..=1.0`), falling back to
    /// [`DEFAULT_SETTLE_THRESHOLD`] when unset or non-finite (`NaN` / `±inf`).
    #[must_use]
    pub const fn effective_threshold(&self) -> f32 {
        match self.threshold {
            Some(v) if v.is_finite() => v.clamp(0.0, 1.0),
            _ => DEFAULT_SETTLE_THRESHOLD,
        }
    }

    /// Validate that explicit settle options are within sane bounds (finite `threshold` in
    /// `0.0..=1.0` and non-zero `poll_ms`).
    pub fn validate(&self) -> LabResult<()> {
        if let Some(t) = self.threshold
            && (!t.is_finite() || !(0.0..=1.0).contains(&t))
        {
            return Err(LabError::invalid(
                format!("Invalid settle threshold {t}: must be a finite number in 0.0..=1.0"),
                Some("Pass a threshold between 0.0 and 1.0 (e.g. 0.002)."),
            )
            .on_field("settle.threshold"));
        }
        if self.poll_ms == Some(0) {
            return Err(LabError::invalid(
                "settle.poll_ms must be at least 1",
                Some("Pass a positive polling interval in milliseconds (e.g. 75)."),
            )
            .on_field("settle.poll_ms"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_act_request_serde_round_trip_covers_all_step_variants() {
        let req = GuestActRequest {
            steps: vec![
                GuestActStep::Click {
                    x: Some(100),
                    y: Some(200),
                    target_ref: None,
                    epoch: None,
                    modifiers: vec!["Ctrl".into()],
                },
                GuestActStep::DoubleClick {
                    x: None,
                    y: None,
                    target_ref: Some("e5".into()),
                    epoch: Some(3),
                    modifiers: vec![],
                },
                GuestActStep::TripleClick {
                    x: Some(10),
                    y: Some(20),
                    target_ref: None,
                    epoch: None,
                    modifiers: vec![],
                },
                GuestActStep::RightClick {
                    x: Some(10),
                    y: Some(20),
                    target_ref: None,
                    epoch: None,
                    modifiers: vec![],
                },
                GuestActStep::MiddleClick {
                    x: Some(10),
                    y: Some(20),
                    target_ref: None,
                    epoch: None,
                    modifiers: vec![],
                },
                GuestActStep::Move {
                    x: Some(30),
                    y: Some(40),
                    target_ref: None,
                    epoch: None,
                },
                GuestActStep::MouseDown {
                    x: Some(30),
                    y: Some(40),
                    target_ref: None,
                    epoch: None,
                    button: Some(MouseButton::Left),
                    modifiers: vec![],
                },
                GuestActStep::MouseUp {
                    x: Some(50),
                    y: Some(60),
                    target_ref: None,
                    epoch: None,
                    button: Some(MouseButton::Left),
                    modifiers: vec![],
                },
                GuestActStep::Drag {
                    x: 10,
                    y: 20,
                    to_x: 300,
                    to_y: 400,
                    modifiers: vec![],
                },
                GuestActStep::Scroll {
                    x: Some(100),
                    y: Some(100),
                    target_ref: None,
                    epoch: None,
                    delta_y: Some(-3),
                    delta_x: Some(2),
                    modifiers: vec![],
                },
                GuestActStep::Type {
                    text: "hello".into(),
                    delay_ms: Some(20),
                    unicode_mode: Some(UnicodeMode::Auto),
                },
                GuestActStep::Key {
                    keys: vec!["Enter".into()],
                    delay_ms: None,
                },
                GuestActStep::HoldKey {
                    keys: vec!["Space".into()],
                    hold_ms: 400,
                },
                GuestActStep::Sleep { ms: 150 },
            ],
            settle: Some(SettleOptions {
                grace_ms: Some(100),
                poll_ms: Some(50),
                stable_ms: Some(250),
                timeout_ms: Some(2000),
                threshold: Some(0.005),
            }),
            include_screenshot: true,
            max_long_edge: Some(1280),
            format: Some(ScreenshotFormat::Webp),
            intent: Some("fill login form".into()),
            screen_width: Some(1920),
            screen_height: Some(1080),
        };
        let json = serde_json::to_string(&req).unwrap();
        let back: GuestActRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back, req);
    }

    #[test]
    fn effective_threshold_rejects_non_finite_and_clamps_range() {
        assert!(
            (SettleOptions::default().effective_threshold() - DEFAULT_SETTLE_THRESHOLD).abs()
                < f32::EPSILON
        );
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let opts = SettleOptions {
                threshold: Some(bad),
                ..SettleOptions::default()
            };
            assert!(
                (opts.effective_threshold() - DEFAULT_SETTLE_THRESHOLD).abs() < f32::EPSILON,
                "expected fallback for {bad}"
            );
        }
        assert!(
            (SettleOptions {
                threshold: Some(-0.25),
                ..SettleOptions::default()
            }
            .effective_threshold()
                - 0.0)
                .abs()
                < f32::EPSILON
        );
        assert!(
            (SettleOptions {
                threshold: Some(1.5),
                ..SettleOptions::default()
            }
            .effective_threshold()
                - 1.0)
                .abs()
                < f32::EPSILON
        );
        assert!(
            (SettleOptions {
                threshold: Some(0.05),
                ..SettleOptions::default()
            }
            .effective_threshold()
                - 0.05)
                .abs()
                < f32::EPSILON
        );
    }
}
