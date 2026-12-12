//! Condition-waiting contracts (`POST /api/machines/{id}/wait-for`).

use super::act::{SettleOptions, SettleReport};

api_type! {
    /// Target condition awaited by `POST /api/machines/{id}/wait-for`.
    #[serde(tag = "kind", rename_all = "snake_case")]
    pub enum GuestWaitCondition {
        /// Wait until the framebuffer changes by at least `threshold` (`0.0..=1.0`).
        ScreenChange {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            threshold: Option<f32>,
        },
        /// Wait until the framebuffer visually settles according to `settle` options.
        ScreenSettle {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            settle: Option<SettleOptions>,
        },
        /// Wait until an accessibility UI element matching `name` and/or `control_type` appears.
        UiElement {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            name: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            control_type: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            window: Option<String>,
        },
        /// Wait until a visible top-level window matching `title` (substring) appears.
        Window {
            title: String,
        },
        /// Wait until a TCP port is listening inside the guest.
        Port {
            port: u16,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            host: Option<String>,
        },
        /// Wait until a process matching `name` is running inside the guest.
        Process {
            name: String,
        },
    }

    /// `POST /api/machines/{id}/wait-for`: wait until a visual, UI, port, or process condition holds.
    pub struct GuestWaitForRequest {
        /// Condition to wait for.
        pub condition: GuestWaitCondition,
        /// Maximum wait duration in milliseconds (default 15000, server-clamped).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub timeout_ms: Option<u32>,
        /// Polling interval in milliseconds (default 250).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub poll_ms: Option<u32>,
        /// Optional intent narrative recorded in trajectory logs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub intent: Option<String>,
    }

    /// Response of `POST /api/machines/{id}/wait-for`.
    pub struct GuestWaitForResponse {
        /// `true` if the condition matched before `timeout_ms` elapsed.
        pub matched: bool,
        /// Total elapsed wait duration in milliseconds.
        pub elapsed_ms: u64,
        /// Human-readable summary of what matched (or why it timed out).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub detail: Option<String>,
        /// Visual-settle report when waiting on `screen_change` or `screen_settle`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub settle: Option<SettleReport>,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_wait_conditions_serde_round_trip() {
        for cond in [
            GuestWaitCondition::ScreenChange {
                threshold: Some(0.01),
            },
            GuestWaitCondition::ScreenSettle {
                settle: Some(SettleOptions::default()),
            },
            GuestWaitCondition::UiElement {
                name: Some("Sign in".into()),
                control_type: Some("Button".into()),
                window: None,
            },
            GuestWaitCondition::Window {
                title: "Settings".into(),
            },
            GuestWaitCondition::Port {
                port: 8080,
                host: Some("127.0.0.1".into()),
            },
            GuestWaitCondition::Process {
                name: "nginx".into(),
            },
        ] {
            let req = GuestWaitForRequest {
                condition: cond,
                timeout_ms: Some(10_000),
                poll_ms: Some(250),
                intent: Some("wait for app".into()),
            };
            let json = serde_json::to_string(&req).unwrap();
            let back: GuestWaitForRequest = serde_json::from_str(&json).unwrap();
            assert_eq!(back, req);
        }
    }
}
