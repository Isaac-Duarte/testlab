//! Condition-waiting contracts (`POST /api/machines/{id}/wait-for`).

use crate::{LabError, LabResult};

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

impl GuestWaitCondition {
    /// Validate wait condition parameters (finite `0.0..=1.0` `ScreenChange.threshold`,
    /// valid `ScreenSettle` options, non-zero TCP port, and non-empty filters).
    pub fn validate(&self) -> LabResult<()> {
        match self {
            Self::ScreenChange { threshold: Some(t) }
                if !t.is_finite() || !(0.0..=1.0).contains(t) =>
            {
                Err(LabError::invalid(
                    format!(
                        "Invalid screen_change threshold {t}: must be a finite number in 0.0..=1.0"
                    ),
                    Some("Pass a threshold between 0.0 and 1.0 (e.g. 0.01)."),
                )
                .on_field("condition.threshold"))
            }
            Self::ScreenSettle { settle: Some(opts) } => opts.validate(),
            Self::UiElement {
                name,
                control_type,
                window,
            } => {
                let has_filter = [name, control_type, window]
                    .iter()
                    .any(|v| v.as_deref().is_some_and(|s| !s.trim().is_empty()));
                if !has_filter {
                    return Err(LabError::invalid(
                        "ui_element wait condition requires at least one of name, control_type, or window",
                        None,
                    )
                    .on_field("condition"));
                }
                Ok(())
            }
            Self::Window { title } if title.trim().is_empty() => {
                Err(LabError::invalid("window title must not be empty", None)
                    .on_field("condition.title"))
            }
            Self::Port { port: 0, .. } => {
                Err(LabError::invalid("port must be between 1 and 65535", None)
                    .on_field("condition.port"))
            }
            Self::Process { name } if name.trim().is_empty() => {
                Err(LabError::invalid("process name must not be empty", None)
                    .on_field("condition.name"))
            }
            _ => Ok(()),
        }
    }
}

impl GuestWaitForRequest {
    /// Validate this wait request's condition and polling parameters.
    pub fn validate(&self) -> LabResult<()> {
        self.condition.validate()?;
        if self.poll_ms == Some(0) {
            return Err(LabError::invalid("poll_ms must be at least 1", None).on_field("poll_ms"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_wait_condition_validates_screen_change_threshold_and_filters() {
        assert!(
            GuestWaitCondition::ScreenChange {
                threshold: Some(0.05)
            }
            .validate()
            .is_ok()
        );
        assert!(
            GuestWaitCondition::ScreenChange { threshold: None }
                .validate()
                .is_ok()
        );
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.01, 1.01] {
            let err = GuestWaitCondition::ScreenChange {
                threshold: Some(bad),
            }
            .validate()
            .expect_err(&format!("expected threshold {bad} to fail"));
            assert_eq!(err.field(), Some("condition.threshold"));
        }
        assert!(
            GuestWaitCondition::Port {
                port: 0,
                host: None
            }
            .validate()
            .is_err()
        );
        assert!(
            GuestWaitCondition::Window {
                title: "   ".into()
            }
            .validate()
            .is_err()
        );
        assert!(
            GuestWaitCondition::Process {
                name: String::new()
            }
            .validate()
            .is_err()
        );
        assert!(
            GuestWaitCondition::UiElement {
                name: None,
                control_type: None,
                window: None,
            }
            .validate()
            .is_err()
        );
    }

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
