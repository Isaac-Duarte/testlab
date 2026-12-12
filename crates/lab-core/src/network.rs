//! Machine network conditions: normal NAT, link-down offline, peer-group isolation, and
//! host-side traffic shaping.
//!
//! * `normal`: standard NAT networking.
//! * `offline`: the virtual cable is unplugged (link down). Console and guest agent still
//!   work because they do not use the guest network.
//! * `isolated`: reaches the other isolated machines of its group (DHCP still works), but
//!   not the internet, the LAN, or the host.
//! * `slow`: added latency, jitter, packet loss, and an optional bandwidth cap via host `tc`.
//!
//! [`normalize`] is the canonical validator: it resolves presets, strips fields that do not
//! apply to the chosen [`NetworkMode`], trims group names, and returns field-tagged
//! [`LabError::Invalid`] errors on out-of-range inputs.

use crate::{LabError, LabResult};

api_type! {
    /// Which network condition a machine has.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum NetworkMode {
        #[default]
        Normal,
        Offline,
        Isolated,
        Slow,
    }

    /// Latency, loss and bandwidth for the `slow` condition. Latency and loss apply to
    /// traffic on its way to the machine, so a round trip sees the full latency; the
    /// bandwidth cap applies both ways.
    pub struct NetShaping {
        /// Added round-trip latency (0-5000 ms).
        pub delay_ms: u32,
        /// Random variation of the latency (0-1000 ms, at most `delay_ms`).
        #[serde(default)]
        pub jitter_ms: u32,
        /// Packets dropped (0-50 %, in steps of 0.1).
        #[serde(default)]
        pub loss_pct: f32,
        /// Bandwidth cap each way in kbit/s (64-1000000); None = no cap.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub rate_kbit: Option<u32>,
    }

    /// A machine's network condition (`PUT /api/machines/{id}/network`, and
    /// `network_condition` when creating one).
    #[derive(Default)]
    pub struct NetworkCondition {
        pub mode: NetworkMode,
        /// `slow` only: a preset id from `GET /api/network-conditions` (mutually exclusive with
        /// `shaping` on input; normalized responses include both `preset` and its effective
        /// `shaping`). None with `shaping` = custom values.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub preset: Option<String>,
        /// `slow` only: custom shaping values (required without `preset`; mutually exclusive with
        /// `preset` on input).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub shaping: Option<NetShaping>,
        /// `isolated` only: machines with the same group reach each other, whoever owns
        /// them. None = the owner's other isolated machines without a group.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub group: Option<String>,
    }

    /// A ready-made `slow` condition.
    pub struct NetPreset {
        /// e.g. `slow_wan`
        pub id: String,
        /// e.g. "Slow WAN"
        pub label: String,
        /// e.g. "300 ms, 2 Mbit/s"
        pub summary: String,
        pub shaping: NetShaping,
    }

    /// Bounds of custom `slow` values.
    pub struct NetLimits {
        pub max_delay_ms: u32,
        pub max_jitter_ms: u32,
        pub max_loss_pct: f32,
        pub min_rate_kbit: u32,
        pub max_rate_kbit: u32,
        /// Longest isolated group name.
        pub max_group_len: u32,
    }

    /// Whether this host can apply a kind of condition right now.
    pub struct NetAvailability {
        pub available: bool,
        /// Why not, and what fixes it (admins).
        #[serde(default)]
        pub reason: Option<String>,
    }

    /// Per-node network condition capability availability.
    pub struct NodeNetworkOptions {
        pub node_id: String,
        pub node_name: String,
        pub provider: crate::ProviderKind,
        pub online: bool,
        pub offline: NetAvailability,
        pub isolated: NetAvailability,
        pub slow: NetAvailability,
    }

    /// `GET /api/network-conditions`: presets, bounds and what this cluster and its nodes support.
    pub struct NetworkOptions {
        pub presets: Vec<NetPreset>,
        pub limits: NetLimits,
        /// `offline` (available when at least one online node reports `net_offline`).
        pub offline: NetAvailability,
        /// `isolated` (available when at least one online node reports `net_isolated`).
        pub isolated: NetAvailability,
        /// `slow` (available when at least one online node reports `net_slow_tc` / `CAP_NET_ADMIN`).
        pub slow: NetAvailability,
        /// Per-node capability availability breakdown.
        #[serde(default)]
        pub nodes: Vec<NodeNetworkOptions>,
    }
}

impl NetworkCondition {
    pub fn normal() -> Self {
        Self::of(NetworkMode::Normal)
    }

    pub fn of(mode: NetworkMode) -> Self {
        Self {
            mode,
            preset: None,
            shaping: None,
            group: None,
        }
    }

    pub fn is_normal(&self) -> bool {
        self.mode == NetworkMode::Normal
    }

    /// Short label for lists and the audit log, e.g. "Slow WAN (300 ms, 2 Mbit/s)".
    pub fn label(&self) -> String {
        match self.mode {
            NetworkMode::Normal => "Normal".into(),
            NetworkMode::Offline => "Offline".into(),
            NetworkMode::Isolated => match &self.group {
                Some(g) => format!("Isolated ({g})"),
                None => "Isolated".into(),
            },
            NetworkMode::Slow => {
                let preset = self
                    .preset
                    .as_deref()
                    .and_then(preset)
                    .map_or_else(|| "Custom".into(), |p| p.label);
                match &self.shaping {
                    Some(s) => format!("{preset} ({})", s.summary()),
                    None => preset,
                }
            }
        }
    }
}

pub const MAX_DELAY_MS: u32 = 5000;
pub const MAX_JITTER_MS: u32 = 1000;
pub const MAX_LOSS_PCT: f32 = 50.0;
pub const MIN_RATE_KBIT: u32 = 64;
pub const MAX_RATE_KBIT: u32 = 1_000_000;
pub const MAX_GROUP_LEN: usize = 32;

pub fn limits() -> NetLimits {
    NetLimits {
        max_delay_ms: MAX_DELAY_MS,
        max_jitter_ms: MAX_JITTER_MS,
        max_loss_pct: MAX_LOSS_PCT,
        min_rate_kbit: MIN_RATE_KBIT,
        max_rate_kbit: MAX_RATE_KBIT,
        max_group_len: MAX_GROUP_LEN as u32,
    }
}

/// The presets, in the order the UI shows them.
pub fn presets() -> Vec<NetPreset> {
    let p = |id: &str, label: &str, shaping: NetShaping| NetPreset {
        id: id.into(),
        label: label.into(),
        summary: shaping.summary(),
        shaping,
    };
    vec![
        p(
            "slow_wan",
            "Slow WAN",
            NetShaping {
                delay_ms: 300,
                jitter_ms: 20,
                loss_pct: 0.0,
                rate_kbit: Some(2_000),
            },
        ),
        p(
            "lossy",
            "Lossy",
            NetShaping {
                delay_ms: 40,
                jitter_ms: 10,
                loss_pct: 5.0,
                rate_kbit: None,
            },
        ),
        p(
            "satellite",
            "Satellite",
            NetShaping {
                delay_ms: 600,
                jitter_ms: 50,
                loss_pct: 0.5,
                rate_kbit: Some(10_000),
            },
        ),
        p(
            "mobile_3g",
            "3G mobile",
            NetShaping {
                delay_ms: 150,
                jitter_ms: 60,
                loss_pct: 1.0,
                rate_kbit: Some(1_000),
            },
        ),
    ]
}

pub fn preset(id: &str) -> Option<NetPreset> {
    presets().into_iter().find(|p| p.id == id)
}

fn fmt_rate(kbit: u32) -> String {
    if kbit >= 1000 && kbit.is_multiple_of(100) {
        let m = f64::from(kbit) / 1000.0;
        if m.fract() == 0.0 {
            format!("{m:.0} Mbit/s")
        } else {
            format!("{m:.1} Mbit/s")
        }
    } else {
        format!("{kbit} kbit/s")
    }
}

fn fmt_pct(p: f32) -> String {
    let r = (p * 10.0).round() / 10.0;
    if r.fract() == 0.0 {
        format!("{r:.0}%")
    } else {
        format!("{r:.1}%")
    }
}

impl NetShaping {
    /// e.g. "300 ms ±20 ms, 5% loss, 2 Mbit/s".
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.delay_ms > 0 {
            if self.jitter_ms > 0 {
                parts.push(format!("{} ms ±{} ms", self.delay_ms, self.jitter_ms));
            } else {
                parts.push(format!("{} ms", self.delay_ms));
            }
        }
        if self.loss_pct > 0.0 {
            parts.push(format!("{} loss", fmt_pct(self.loss_pct)));
        }
        if let Some(r) = self.rate_kbit {
            parts.push(fmt_rate(r));
        }
        if parts.is_empty() {
            "no changes".into()
        } else {
            parts.join(", ")
        }
    }

    /// Check the bounds; `loss_pct` is rounded to 0.1.
    pub fn validated(&self) -> LabResult<Self> {
        let bad = |m: String, field: &str| {
            LabError::invalid(m, None).on_field(&format!("shaping.{field}"))
        };
        if self.delay_ms > MAX_DELAY_MS {
            return Err(bad(
                format!("Latency must be 0 to {MAX_DELAY_MS} ms"),
                "delay_ms",
            ));
        }
        if self.jitter_ms > MAX_JITTER_MS || self.jitter_ms > self.delay_ms {
            return Err(bad(
                format!("Jitter must be 0 to {MAX_JITTER_MS} ms, and no more than the latency"),
                "jitter_ms",
            ));
        }
        if !self.loss_pct.is_finite() || !(0.0..=MAX_LOSS_PCT).contains(&self.loss_pct) {
            return Err(bad(
                format!("Packet loss must be 0 to {MAX_LOSS_PCT:.0}%"),
                "loss_pct",
            ));
        }
        if let Some(r) = self.rate_kbit
            && !(MIN_RATE_KBIT..=MAX_RATE_KBIT).contains(&r)
        {
            return Err(bad(
                format!(
                    "Bandwidth must be {MIN_RATE_KBIT} kbit/s to {} Gbit/s",
                    MAX_RATE_KBIT / 1_000_000
                ),
                "rate_kbit",
            ));
        }
        let s = Self {
            loss_pct: (self.loss_pct * 10.0).round() / 10.0,
            ..self.clone()
        };
        if s.delay_ms == 0 && s.loss_pct == 0.0 && s.rate_kbit.is_none() {
            return Err(LabError::invalid(
                "A slow network needs latency, loss or a bandwidth cap",
                Some("Set at least one of them, or pick Normal."),
            ));
        }
        Ok(s)
    }
}

/// Check a requested condition and fill it in: a preset's values, no fields that don't
/// belong to the mode, a trimmed group.
pub fn normalize(c: &NetworkCondition) -> LabResult<NetworkCondition> {
    match c.mode {
        NetworkMode::Normal | NetworkMode::Offline => Ok(NetworkCondition::of(c.mode)),
        NetworkMode::Isolated => {
            let group = c.group.as_deref().map(str::trim).filter(|g| !g.is_empty());
            if let Some(g) = group
                && (g.len() > MAX_GROUP_LEN
                    || !g
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || "._-".contains(ch)))
            {
                return Err(LabError::invalid(
                    format!("\"{g}\" isn't a valid group name"),
                    Some("Use up to 32 letters, numbers, dots, dashes or underscores."),
                )
                .on_field("group"));
            }
            Ok(NetworkCondition {
                mode: NetworkMode::Isolated,
                preset: None,
                shaping: None,
                group: group.map(str::to_owned),
            })
        }
        NetworkMode::Slow => {
            let (preset, shaping) = match (&c.preset, &c.shaping) {
                (Some(_), Some(_)) => {
                    return Err(LabError::invalid(
                        "Specify either 'preset' or custom shaping parameters, not both.",
                        Some(
                            "Omit 'preset' to use custom shaping values, or omit 'shaping' to use the preset.",
                        ),
                    )
                    .on_field("preset"));
                }
                (Some(id), None) => {
                    let p = preset(id).ok_or_else(|| {
                        LabError::invalid(
                            format!("There's no network preset \"{id}\""),
                            Some("Pick one from the list, or set custom values."),
                        )
                        .on_field("preset")
                    })?;
                    (Some(p.id), p.shaping)
                }
                (None, Some(s)) => (None, s.validated()?),
                (None, None) => {
                    return Err(LabError::invalid(
                        "A slow network needs a preset or custom values",
                        Some("Pick a preset, or set latency, loss or bandwidth."),
                    ));
                }
            };
            Ok(NetworkCondition {
                mode: NetworkMode::Slow,
                preset,
                shaping: Some(shaping),
                group: None,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slow(s: NetShaping) -> NetworkCondition {
        NetworkCondition {
            shaping: Some(s),
            ..NetworkCondition::of(NetworkMode::Slow)
        }
    }

    fn shaping(delay: u32, jitter: u32, loss: f32, rate: Option<u32>) -> NetShaping {
        NetShaping {
            delay_ms: delay,
            jitter_ms: jitter,
            loss_pct: loss,
            rate_kbit: rate,
        }
    }

    #[test]
    fn presets_are_valid_and_unique() {
        let ps = presets();
        assert!(ps.len() >= 3);
        for p in &ps {
            assert_eq!(p.shaping.validated().unwrap(), p.shaping, "{}", p.id);
            assert_eq!(ps.iter().filter(|q| q.id == p.id).count(), 1);
        }
        assert_eq!(
            preset("slow_wan").unwrap().summary,
            "300 ms ±20 ms, 2 Mbit/s"
        );
        assert_eq!(preset("lossy").unwrap().summary, "40 ms ±10 ms, 5% loss");
        assert_eq!(
            preset("satellite").unwrap().summary,
            "600 ms ±50 ms, 0.5% loss, 10 Mbit/s"
        );
    }

    #[test]
    fn normalize_fills_presets_and_drops_stray_fields() {
        let c = normalize(&NetworkCondition {
            preset: Some("slow_wan".into()),
            group: Some("x".into()),
            ..NetworkCondition::of(NetworkMode::Slow)
        })
        .unwrap();
        assert_eq!(c.preset.as_deref(), Some("slow_wan"));
        assert_eq!(c.shaping.unwrap().delay_ms, 300);
        assert_eq!(c.group, None);

        let off = normalize(&NetworkCondition {
            shaping: Some(shaping(1, 0, 0.0, None)),
            group: Some("g".into()),
            ..NetworkCondition::of(NetworkMode::Offline)
        })
        .unwrap();
        assert_eq!(off, NetworkCondition::of(NetworkMode::Offline));

        let iso = normalize(&NetworkCondition {
            group: Some("  ".into()),
            ..NetworkCondition::of(NetworkMode::Isolated)
        })
        .unwrap();
        assert_eq!(iso.group, None);
        let iso = normalize(&NetworkCondition {
            group: Some(" lab-1 ".into()),
            ..NetworkCondition::of(NetworkMode::Isolated)
        })
        .unwrap();
        assert_eq!(iso.group.as_deref(), Some("lab-1"));
        assert_eq!(iso.label(), "Isolated (lab-1)");
    }

    #[test]
    fn normalize_refuses_bad_values() {
        let err = |c: NetworkCondition| normalize(&c).unwrap_err();
        let e = err(NetworkCondition {
            preset: Some("nope".into()),
            ..NetworkCondition::of(NetworkMode::Slow)
        });
        assert_eq!(e.field(), Some("preset"));
        let e = err(NetworkCondition {
            preset: Some("slow_wan".into()),
            shaping: Some(shaping(100, 0, 0.0, None)),
            ..NetworkCondition::of(NetworkMode::Slow)
        });
        assert_eq!(e.field(), Some("preset"));
        assert!(
            e.to_string()
                .contains("Specify either 'preset' or custom shaping parameters, not both."),
            "{e}"
        );
        err(NetworkCondition::of(NetworkMode::Slow));
        assert_eq!(
            err(slow(shaping(5001, 0, 0.0, None))).field(),
            Some("shaping.delay_ms")
        );
        assert_eq!(
            err(slow(shaping(100, 200, 0.0, None))).field(),
            Some("shaping.jitter_ms")
        );
        assert_eq!(
            err(slow(shaping(2000, 1001, 0.0, None))).field(),
            Some("shaping.jitter_ms")
        );
        assert_eq!(
            err(slow(shaping(0, 0, 50.5, None))).field(),
            Some("shaping.loss_pct")
        );
        assert_eq!(
            err(slow(shaping(0, 0, f32::NAN, None))).field(),
            Some("shaping.loss_pct")
        );
        assert_eq!(
            err(slow(shaping(0, 0, -1.0, None))).field(),
            Some("shaping.loss_pct")
        );
        assert_eq!(
            err(slow(shaping(10, 0, 0.0, Some(63)))).field(),
            Some("shaping.rate_kbit")
        );
        assert_eq!(
            err(slow(shaping(10, 0, 0.0, Some(1_000_001)))).field(),
            Some("shaping.rate_kbit")
        );
        // Nothing to do at all.
        err(slow(shaping(0, 0, 0.0, None)));
        let e = err(NetworkCondition {
            group: Some("no spaces".into()),
            ..NetworkCondition::of(NetworkMode::Isolated)
        });
        assert_eq!(e.field(), Some("group"));
        err(NetworkCondition {
            group: Some("x".repeat(33)),
            ..NetworkCondition::of(NetworkMode::Isolated)
        });
    }

    #[test]
    fn bounds_are_inclusive_and_loss_is_rounded() {
        let s = slow(shaping(5000, 1000, 50.0, Some(1_000_000)));
        assert!(normalize(&s).is_ok());
        let s = normalize(&slow(shaping(0, 0, 2.345, Some(64)))).unwrap();
        assert_eq!(s.shaping.as_ref().unwrap().loss_pct, 2.3);
        assert_eq!(s.label(), "Custom (2.3% loss, 64 kbit/s)");
    }

    #[test]
    fn labels() {
        assert_eq!(NetworkCondition::normal().label(), "Normal");
        assert_eq!(
            NetworkCondition::of(NetworkMode::Offline).label(),
            "Offline"
        );
        let c = normalize(&NetworkCondition {
            preset: Some("satellite".into()),
            ..NetworkCondition::of(NetworkMode::Slow)
        })
        .unwrap();
        assert_eq!(c.label(), "Satellite (600 ms ±50 ms, 0.5% loss, 10 Mbit/s)");
        assert_eq!(fmt_rate(1500), "1.5 Mbit/s");
        assert_eq!(fmt_rate(64), "64 kbit/s");
    }
}
