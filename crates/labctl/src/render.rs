//! Human-friendly text for API objects: aligned tables and key/value blocks.

use std::fmt::Write as _;

use lab_core::{
    ApiError, AttachedMedia, BaseImageBootMode, CatalogResponse, ConsoleRecording, Group,
    HostCapacity, Image, ImageState, Job, Machine, MachineMetricsHistory, MachinePackDetail,
    MachineVisibility, NodeInfo, NodeMetricsHistory, NodeUpdateMaintenanceWindow,
    NodeUpdateOverride, NodeUpdateOverview, NodeUpdateState, NodeVersionStatus, OsFamily,
    PackProfile, ResourceScope, RunbookScript, Snapshot, SoftwarePack, SoftwarePackSummary, User,
};
use serde::Serialize;
use time::OffsetDateTime;

/// The serde name of a unit enum (`MachineState::Running` → "running").
pub fn label<T: Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(serde_json::Value::String(s)) => s.replace('_', " "),
        Ok(other) => other.to_string(),
        Err(_) => "?".into(),
    }
}

/// Left-aligned columns separated by two spaces; no trailing whitespace.
pub fn table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        if row.len() > widths.len() {
            widths.resize(row.len(), 0);
        }
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let line = |cells: Vec<&str>| {
        let mut s = String::new();
        for (i, c) in cells.iter().enumerate() {
            if i > 0 {
                s.push_str("  ");
            }
            s.push_str(c);
            if i + 1 < cells.len() {
                let pad = widths
                    .get(i)
                    .copied()
                    .unwrap_or(0)
                    .saturating_sub(c.chars().count());
                s.push_str(&" ".repeat(pad));
            }
        }
        s.trim_end().to_owned() + "\n"
    };
    let mut out = line(headers.to_vec());
    for row in rows {
        out.push_str(&line(row.iter().map(String::as_str).collect()));
    }
    out
}

fn table_rows<T>(items: &[T], headers: &[&str], row: impl Fn(&T) -> Vec<String>) -> String {
    let rows: Vec<Vec<String>> = items.iter().map(row).collect();
    table(headers, &rows)
}

fn table_or_empty<T>(
    items: &[T],
    empty: &str,
    headers: &[&str],
    row: impl Fn(&T) -> Vec<String>,
) -> String {
    if items.is_empty() {
        empty.to_owned()
    } else {
        table_rows(items, headers, row)
    }
}

/// `key: value` lines with aligned values.
pub fn kv(pairs: &[(&str, String)]) -> String {
    let w = pairs
        .iter()
        .map(|(k, _)| k.chars().count())
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for (k, v) in pairs {
        let _ = writeln!(out, "{k}:{} {v}", " ".repeat(w - k.chars().count()));
    }
    out
}

pub fn short_id(id: &uuid::Uuid) -> String {
    id.to_string()[..8].to_owned()
}

pub fn mib(m: u64) -> String {
    if m >= 1024 && m.is_multiple_of(1024) {
        format!("{} GiB", m / 1024)
    } else if m >= 1024 {
        format!("{:.1} GiB", m as f64 / 1024.0)
    } else {
        format!("{m} MiB")
    }
}

pub fn when(t: &OffsetDateTime) -> String {
    let t = t.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}Z",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute()
    )
}

fn when_secs(t: &OffsetDateTime) -> String {
    let t = t.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}Z",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

fn bytes_human(b: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let f = b as f64;
    if f >= GIB {
        format!("{:.1} GiB", f / GIB)
    } else if f >= MIB {
        format!("{:.1} MiB", f / MIB)
    } else if f >= KIB {
        format!("{:.0} KiB", f / KIB)
    } else {
        format!("{b} B")
    }
}

fn rate_bps(bps: Option<u64>) -> String {
    bps.map_or_else(|| "-".into(), |b| format!("{}/s", bytes_human(b)))
}

fn or_dash(s: Option<&str>) -> String {
    s.filter(|s| !s.is_empty()).unwrap_or("-").to_owned()
}

fn non_empty(s: &str) -> Option<&str> {
    (!s.trim().is_empty()).then_some(s)
}

fn yes_no(b: bool) -> String {
    if b { "yes" } else { "no" }.into()
}

fn join_or(items: &[String], sep: &str, empty: &str) -> String {
    if items.is_empty() {
        empty.to_owned()
    } else {
        items.join(sep)
    }
}

fn push_opt<'a, T>(
    pairs: &mut Vec<(&'a str, String)>,
    k: &'a str,
    v: Option<T>,
    f: impl FnOnce(T) -> String,
) {
    if let Some(x) = v {
        pairs.push((k, f(x)));
    }
}

fn push_nonempty<'a>(pairs: &mut Vec<(&'a str, String)>, k: &'a str, v: Option<&str>) {
    if let Some(s) = v.filter(|s| !s.is_empty()) {
        pairs.push((k, s.to_owned()));
    }
}

fn visibility_label(m: &Machine) -> String {
    match m.visibility {
        MachineVisibility::Private => "private".into(),
        MachineVisibility::Group => match m.group_name.as_deref().filter(|s| !s.is_empty()) {
            Some(g) => format!("group ({g})"),
            None => "group".into(),
        },
        MachineVisibility::Everyone => "everyone".into(),
    }
}

fn scope_label(scope: ResourceScope, owner_name: Option<&str>) -> String {
    match scope {
        ResourceScope::Global => "global".into(),
        ResourceScope::User => match owner_name.filter(|s| !s.is_empty()) {
            Some(owner) => format!("user ({owner})"),
            None => "user".into(),
        },
    }
}

pub fn machines(ms: &[Machine]) -> String {
    table_or_empty(
        ms,
        "No machines yet. Create one in the portal.\n",
        &[
            "NAME",
            "STATE",
            "OS",
            "CPUS",
            "RAM",
            "DISK",
            "IP",
            "NET",
            "VISIBILITY",
            "TAGS",
            "ID",
        ],
        |m| {
            vec![
                m.name.clone(),
                label(&m.state),
                m.os_variant.clone(),
                m.resources.vcpus.to_string(),
                mib(m.resources.memory_mib),
                format!("{} GiB", m.resources.disk_gib),
                or_dash(m.ip_address.as_deref()),
                net_short(&m.network_condition),
                visibility_label(m),
                join_or(&m.tags, ",", "-"),
                short_id(&m.id),
            ]
        },
    )
}

/// A network condition in one word for tables ("-" when normal).
pub fn net_short(c: &lab_core::NetworkCondition) -> String {
    match c.mode {
        lab_core::NetworkMode::Normal => "-".into(),
        lab_core::NetworkMode::Offline => "offline".into(),
        lab_core::NetworkMode::Isolated => "isolated".into(),
        lab_core::NetworkMode::Slow => c.preset.clone().unwrap_or_else(|| "slow".into()),
    }
}

/// `labctl net`'s answer: the condition, and why it isn't in effect if it isn't.
pub fn network(m: &Machine) -> String {
    let mut out = format!("{}: network {}\n", m.name, m.network_condition.label());
    if let Some(e) = &m.network_error {
        let _ = writeln!(out, "Not in effect: {e}");
    } else if m.state != lab_core::MachineState::Running && !m.network_condition.is_normal() {
        out.push_str("Takes effect when it starts.\n");
    }
    out
}

/// `labctl thermal presets`: built-in thermal profiles and cluster availability.
pub fn thermal_options(o: &lab_core::ThermalOptions) -> String {
    let mut out = table_rows(&o.presets, &["PRESET", "LABEL", "TEMPERATURES"], |p| {
        vec![p.id.clone(), p.label.clone(), p.summary.clone()]
    });
    let _ = writeln!(
        out,
        "\nRange: {:.0}°C to {:.0}°C · Max sensors: {} · Max name: {} ASCII chars",
        o.limits.min_temp_c, o.limits.max_temp_c, o.limits.max_sensors, o.limits.max_name_len
    );
    if !o.available
        && let Some(reason) = &o.reason
    {
        let _ = writeln!(out, "Unavailable: {reason}");
    }
    out
}

/// `labctl thermal get|enable|disable|set|preset`: sensor table and attachment status.
pub fn thermal_state(machine_name: &str, state: &lab_core::ThermalStateResponse) -> String {
    let mut out = String::new();
    if !state.config.enabled {
        let _ = writeln!(out, "{machine_name}: virtual thermal sensors disabled");
        return out;
    }
    let hw = if state.hardware_attached {
        "BMC attached"
    } else {
        "pending start"
    };
    let _ = writeln!(out, "{machine_name}: thermal sensors enabled ({hw})\n");
    out.push_str(&table_rows(
        &state.config.sensors,
        &["ID", "NAME", "TEMP", "WARNING", "CRITICAL", "STATE"],
        |s| {
            let temp = if s.fault {
                "-".into()
            } else {
                format!("{:.1}°C", s.temperature_c)
            };
            let warn = s
                .warning_c
                .map_or_else(|| "-".into(), |v| format!("{v:.0}°C"));
            let crit = s
                .critical_c
                .map_or_else(|| "-".into(), |v| format!("{v:.0}°C"));
            let status = if s.fault {
                "fault"
            } else if s.critical_c.is_some_and(|c| s.temperature_c >= c) {
                "critical"
            } else if s.warning_c.is_some_and(|w| s.temperature_c >= w) {
                "warning"
            } else {
                "ok"
            };
            vec![
                s.id.clone(),
                s.name.clone(),
                temp,
                warn,
                crit,
                status.into(),
            ]
        },
    ));
    out
}

/// `labctl battery presets`: built-in virtual battery profiles and cluster availability.
pub fn battery_options(o: &lab_core::BatteryOptions) -> String {
    let mut out = table_rows(
        &o.presets,
        &[
            "PRESET", "LABEL", "CHARGE", "AC", "STATE", "HEALTH", "CYCLES", "SUMMARY",
        ],
        |p| {
            let c = &p.config;
            let charge = if c.present {
                format!("{:.0}%", c.charge_percent)
            } else {
                "-".into()
            };
            let health = if c.present {
                format!("{:.0}%", c.health_percent())
            } else {
                "-".into()
            };
            let cycles = if c.present {
                c.cycle_count.to_string()
            } else {
                "-".into()
            };
            vec![
                p.id.clone(),
                p.label.clone(),
                charge,
                if c.ac_online { "online" } else { "offline" }.into(),
                label(&c.state),
                health,
                cycles,
                p.summary.clone(),
            ]
        },
    );
    let l = &o.limits;
    let _ = writeln!(
        out,
        "\nCharge: {:.0}-{:.0}% · Health: {:.0}-{:.0}% · Capacity: {}-{} mWh · Rate: 0-{} mW · Voltage: {}-{} mV · Cycles: 0-{}",
        l.min_charge_percent,
        l.max_charge_percent,
        l.min_health_percent,
        l.max_health_percent,
        l.min_capacity_mwh,
        l.max_capacity_mwh,
        l.max_rate_mw,
        l.min_voltage_mv,
        l.max_voltage_mv,
        l.max_cycle_count,
    );
    if !o.available
        && let Some(reason) = &o.reason
    {
        let _ = writeln!(out, "Unavailable: {reason}");
    }
    out
}

/// `labctl battery get|set|update`: virtual ACPI battery summary and hardware attachment status.
pub fn battery_state(machine_name: &str, state: &lab_core::BatteryStateResponse) -> String {
    let mut out = String::new();
    let c = &state.config;
    if !c.enabled {
        let _ = writeln!(out, "{machine_name}: virtual battery disabled");
        return out;
    }
    let hw = if state.hardware_attached {
        "ACPI battery attached"
    } else {
        "pending start"
    };
    let _ = writeln!(out, "{machine_name}: virtual battery enabled ({hw})\n");
    let charge = if c.present {
        format!(
            "{:.1}% ({} / {} mWh)",
            c.charge_percent, state.remaining_capacity_mwh, c.full_charge_capacity_mwh
        )
    } else {
        "not present".into()
    };
    let rate = if c.present && c.rate_mw > 0 {
        format!("{} mW ({:.1} W)", c.rate_mw, f64::from(c.rate_mw) / 1000.0)
    } else {
        format!("{} mW", c.rate_mw)
    };
    let health = if c.present {
        format!(
            "{:.1}% ({} / {} mWh full/design)",
            state.health_percent, c.full_charge_capacity_mwh, c.design_capacity_mwh
        )
    } else {
        format!(
            "- ({} / {} mWh full/design)",
            c.full_charge_capacity_mwh, c.design_capacity_mwh
        )
    };
    let voltage = if c.present {
        format!("{} mV (design {} mV)", c.voltage_mv, c.design_voltage_mv)
    } else {
        format!(
            "{} mV (battery absent; design {} mV)",
            c.voltage_mv, c.design_voltage_mv
        )
    };
    let pairs = [
        (
            "AC adapter",
            if c.ac_online { "online" } else { "offline" }.into(),
        ),
        (
            "Battery",
            if c.present { "present" } else { "absent" }.into(),
        ),
        ("State", label(&c.state)),
        ("Charge", charge),
        ("Power rate", rate),
        ("Health", health),
        ("Cycles", c.cycle_count.to_string()),
        ("Voltage", voltage),
        (
            "Thresholds",
            format!("warning {}%, low {}%", c.warning_percent, c.low_percent),
        ),
        (
            "Identity",
            format!(
                "{} {} ({}, serial {})",
                c.oem, c.model, c.chemistry, c.serial
            ),
        ),
    ];
    out.push_str(&kv(&pairs));
    out
}

/// `labctl wifi adapters`: physical USB Wi-Fi adapters across compute nodes.
pub fn wifi_options(o: &lab_core::WifiOptions) -> String {
    let mut out = if o.adapters.is_empty() {
        "No physical USB Wi-Fi adapters detected.\n".to_owned()
    } else {
        table_rows(
            &o.adapters,
            &["NODE", "PORT", "VID:PID", "ADAPTER", "STATUS"],
            |a| {
                let status = if !a.node_online {
                    "node offline".to_owned()
                } else if let Some(ref name) = a.in_use_by_machine_name {
                    format!("in use by {name}")
                } else {
                    "available".to_owned()
                };
                vec![
                    a.node_name.clone(),
                    a.adapter.id.clone(),
                    format!("{}:{}", a.adapter.vendor_id, a.adapter.product_id),
                    a.adapter.label.clone(),
                    status,
                ]
            },
        )
    };
    if let Some(reason) = o.reason.as_deref() {
        let _ = writeln!(out, "\nUnavailable: {reason}");
    }
    out
}

/// `labctl wifi get|attach|detach`: machine USB Wi-Fi passthrough status.
pub fn wifi_state(machine_name: &str, state: &lab_core::MachineWifiResponse) -> String {
    let mut out = String::new();
    match state.wifi.as_ref() {
        Some(att) => {
            let status = if att.active {
                "attached"
            } else {
                "pending boot"
            };
            let _ = writeln!(out, "{machine_name}: USB Wi-Fi {status}");
            let pairs = vec![
                ("Adapter", att.label.clone()),
                ("USB port", att.adapter_id.clone()),
                ("VID:PID", format!("{}:{}", att.vendor_id, att.product_id)),
            ];
            out.push_str(&kv(&pairs));
        }
        None => {
            let _ = writeln!(out, "{machine_name}: no USB Wi-Fi adapter attached");
        }
    }
    if !state.node_adapters.is_empty() {
        out.push_str("\nNode adapters:\n");
        out.push_str(&table_rows(
            &state.node_adapters,
            &["PORT", "VID:PID", "ADAPTER", "STATUS"],
            |a| {
                let status = if !a.node_online {
                    "node offline".to_owned()
                } else if let Some(ref name) = a.in_use_by_machine_name {
                    format!("in use by {name}")
                } else {
                    "available".to_owned()
                };
                vec![
                    a.adapter.id.clone(),
                    format!("{}:{}", a.adapter.vendor_id, a.adapter.product_id),
                    a.adapter.label.clone(),
                    status,
                ]
            },
        ));
    }
    out
}

/// `labctl net-conditions`: the presets and what this host can do.
pub fn network_options(o: &lab_core::NetworkOptions) -> String {
    let mut out = table_rows(&o.presets, &["PRESET", "NAME", "VALUES"], |p| {
        vec![p.id.clone(), p.label.clone(), p.summary.clone()]
    });
    let l = &o.limits;
    let _ = writeln!(
        out,
        "\nCustom slow values: --delay 0-{} ms, --jitter 0-{} ms, --loss 0-{}%, --rate {}-{} kbit/s.",
        l.max_delay_ms, l.max_jitter_ms, l.max_loss_pct, l.min_rate_kbit, l.max_rate_kbit
    );
    for (name, a) in [
        ("offline", &o.offline),
        ("isolated", &o.isolated),
        ("slow", &o.slow),
    ] {
        if !a.available {
            let _ = writeln!(
                out,
                "Not available here: {name}. {}",
                a.reason.as_deref().unwrap_or_default()
            );
        }
    }
    out
}

/// The "Idle stop" line: when it stops if nobody uses it, or why it won't.
fn idle_stop(m: &Machine) -> String {
    match (&m.idle_stop_at, m.keep_running) {
        (_, true) => "never (keep running is on)".into(),
        (Some(at), false) => format!("{} if idle", when(at)),
        (None, false) => "-".into(),
    }
}

/// After `labctl extend`.
pub fn expiry(m: &Machine) -> String {
    match &m.expires_at {
        Some(at) => format!("{} deletes itself at {}.\n", m.name, when(at)),
        None => format!("{} no longer deletes itself.\n", m.name),
    }
}

/// After `labctl keep-running`.
pub fn keep_running(m: &Machine) -> String {
    if m.keep_running {
        format!("{} keeps running when idle.\n", m.name)
    } else {
        format!("{} stops when idle.\n", m.name)
    }
}

/// After `labctl rename`.
pub fn renamed(old_name: &str, m: &Machine) -> String {
    format!("Renamed {old_name} to {}.\n", m.name)
}

pub fn machine(m: &Machine, snaps: &[Snapshot]) -> String {
    let os_label = if m.iso_boot {
        format!("{} ({}, ISO boot)", m.os_variant, label(&m.os))
    } else {
        format!("{} ({})", m.os_variant, label(&m.os))
    };
    let software = if m.packs.is_empty() {
        "none".into()
    } else {
        m.packs
            .iter()
            .map(|p| format!("{} ({})", p.pack_slug, label(&p.state)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut out = kv(&[
        ("Name", m.name.clone()),
        ("ID", m.id.to_string()),
        ("State", label(&m.state)),
        ("OS", os_label),
        (
            "Size",
            format!(
                "{} vCPUs, {} RAM, {} GiB disk",
                m.resources.vcpus,
                mib(m.resources.memory_mib),
                m.resources.disk_gib
            ),
        ),
        ("IP address", or_dash(m.ip_address.as_deref())),
        (
            "Network",
            match &m.network_error {
                Some(e) => format!("{} (not in effect: {e})", m.network_condition.label()),
                None => m.network_condition.label(),
            },
        ),
        (
            "Backend",
            format!("{} {}", label(&m.provider), m.backend_ref),
        ),
        ("Software", software),
        ("Created", when(&m.created_at)),
        (
            "Expires",
            m.expires_at.as_ref().map_or_else(|| "never".into(), when),
        ),
        ("Idle stop", idle_stop(m)),
    ]);
    let _ = writeln!(out, "Visibility: {}", visibility_label(m));
    if !m.tags.is_empty() {
        let _ = writeln!(out, "Tags: {}", m.tags.join(", "));
    }
    if let Some(hw) = &m.hardware {
        let mut parts = vec![format!("disk {}", label(&hw.disk_bus))];
        if let Some(sb) = hw.secure_boot {
            parts.push(format!("secure boot {}", if sb { "on" } else { "off" }));
        }
        if let Some(tpm) = hw.tpm {
            parts.push(format!("TPM {}", if tpm { "on" } else { "off" }));
        }
        let _ = writeln!(out, "Hardware: {}", parts.join(", "));
    }
    if let Some(b) = &m.battery
        && b.enabled
    {
        let _ = writeln!(out, "Battery: {}", b.summary());
    }
    if !m.attached_media.is_empty() {
        let slots: Vec<String> = m
            .attached_media
            .iter()
            .map(|slot| {
                let disc = slot
                    .image_name
                    .as_deref()
                    .map(str::to_owned)
                    .or_else(|| slot.image_id.as_ref().map(short_id))
                    .unwrap_or_else(|| "empty".into());
                match slot.boot_order {
                    Some(n) => format!("{}: {disc} (boot #{n})", slot.target_dev),
                    None => format!("{}: {disc}", slot.target_dev),
                }
            })
            .collect();
        let _ = writeln!(out, "Media: {}", slots.join(", "));
    }
    if let Some(src) = m
        .forked_from_machine_name
        .clone()
        .or_else(|| m.forked_from_machine_id.map(|id| id.to_string()))
    {
        match &m.forked_from_snapshot {
            Some(snap) => {
                let _ = writeln!(out, "Forked from: {src} (@ {snap})");
            }
            None => {
                let _ = writeln!(out, "Forked from: {src}");
            }
        }
    }
    if !m.notes.is_empty() {
        let _ = writeln!(out, "Notes:\n  {}", m.notes.replace('\n', "\n  "));
    }
    if let Some(a) = &m.archive {
        let _ = writeln!(
            out,
            "Archived {} in {} ({}). Restore it from the Machines page in the web portal.",
            when(&a.archived_at),
            a.path,
            bytes(Some(a.size_bytes)),
        );
        if !a.snapshots.is_empty() {
            let _ = writeln!(
                out,
                "Snapshots it had (folded into the archived disk): {}",
                a.snapshots.join(", ")
            );
        }
    }
    out.push('\n');
    if snaps.is_empty() {
        out.push_str("No snapshots.\n");
    } else {
        out.push_str("Snapshots:\n");
        out.push_str(&table_rows(
            snaps,
            &["NAME", "CREATED", "DESCRIPTION"],
            |s| {
                vec![
                    format!("{}{}", s.name, if s.is_current { " *" } else { "" }),
                    when(&s.created_at),
                    or_dash(Some(&s.description)),
                ]
            },
        ));
    }
    out
}

/// `labctl media list`.
pub fn media(m: &Machine, slots: &[AttachedMedia]) -> String {
    table_or_empty(
        slots,
        &format!("No optical drives on {}.\n", m.name),
        &["DEVICE", "MEDIA", "IMAGE ID", "BOOT"],
        |slot| {
            vec![
                slot.target_dev.clone(),
                slot.image_name.clone().unwrap_or_else(|| "(empty)".into()),
                slot.image_id.as_ref().map_or_else(|| "-".into(), short_id),
                slot.boot_order
                    .map_or_else(|| "-".into(), |n| format!("#{n}")),
            ]
        },
    )
}

fn duration_short(secs: Option<u64>) -> String {
    match secs {
        None => "recording".into(),
        Some(s) if s < 60 => format!("{s}s"),
        Some(s) if s < 3600 => format!("{}m {:02}s", s / 60, s % 60),
        Some(s) => format!("{}h {:02}m", s / 3600, (s % 3600) / 60),
    }
}

pub fn recordings(recs: &[ConsoleRecording]) -> String {
    table_or_empty(
        recs,
        "No recordings yet. Enable recording when opening the console in the portal.\n",
        &["ID", "STARTED", "DURATION", "SIZE", "PROTO", "BY", "NOTES"],
        |r| {
            vec![
                short_id(&r.id),
                when(&r.started_at),
                duration_short(r.duration_secs),
                bytes(Some(r.size_bytes)),
                label(&r.protocol).to_uppercase(),
                r.started_by.clone(),
                if r.capped { "capped" } else { "-" }.into(),
            ]
        },
    )
}

fn progress(j: &Job) -> String {
    j.progress.map_or_else(
        || "-".into(),
        |p| format!("{:.0}%", (p * 100.0).clamp(0.0, 100.0)),
    )
}

fn format_api_error(e: &ApiError) -> String {
    match &e.hint {
        Some(h) if !h.is_empty() => format!("{} ({h})", e.message),
        _ => e.message.clone(),
    }
}

/// What a job is doing, or why it failed.
pub fn job_message(j: &Job) -> String {
    j.error
        .as_ref()
        .map_or_else(|| j.message.clone(), format_api_error)
}

pub fn jobs(js: &[Job]) -> String {
    table_or_empty(
        js,
        "No jobs.\n",
        &["ID", "KIND", "STATE", "PROGRESS", "UPDATED", "MESSAGE"],
        |j| {
            vec![
                short_id(&j.id),
                label(&j.kind),
                label(&j.state),
                progress(j),
                when(&j.updated_at),
                job_message(j),
            ]
        },
    )
}

pub fn user(u: &User) -> String {
    let mut pairs = vec![
        ("Login", u.login.clone()),
        ("Name", u.display_name.clone()),
        ("Role", label(&u.role)),
        (
            "Quota",
            format!(
                "{} running machines, {} vCPUs, {} RAM, {} GiB disk",
                u.quota.max_running,
                u.quota.max_vcpus,
                mib(u.quota.max_memory_mib),
                u.quota.max_disk_gib
            ),
        ),
        ("Member since", when(&u.created_at)),
    ];
    if !u.groups.is_empty() {
        let gs = u
            .groups
            .iter()
            .map(|g| format!("{} ({})", g.group_name, label(&g.group_role)))
            .collect::<Vec<_>>()
            .join(", ");
        pairs.push(("Groups", gs));
    }
    kv(&pairs)
}

/// Project/team groups (`labctl groups`).
pub fn groups(gs: &[Group]) -> String {
    table_or_empty(
        gs,
        "No groups yet.\n",
        &["NAME", "SLUG", "MEMBERS", "QUOTA", "ID"],
        |g| {
            let quota = g.quota.as_ref().map_or_else(
                || "-".into(),
                |q| {
                    let parts: Vec<String> = [
                        q.max_running.map(|r| format!("{r} running")),
                        q.max_vcpus.map(|c| format!("{c} vCPU")),
                        q.max_memory_mib.map(|m| format!("{} RAM", mib(m))),
                        q.max_disk_gib.map(|d| format!("{d} GiB disk")),
                    ]
                    .into_iter()
                    .flatten()
                    .collect();
                    join_or(&parts, ", ", "-")
                },
            );
            vec![
                g.name.clone(),
                g.slug.clone(),
                g.member_count.to_string(),
                quota,
                g.id.to_string(),
            ]
        },
    )
}

pub fn capacity(c: &HostCapacity) -> String {
    let usable = c.memory_available_mib.saturating_sub(c.memory_reserved_mib);
    let mut out = kv(&[
        (
            "Memory",
            format!(
                "{} available of {} ({} kept back for other services, so {} for new machines)",
                mib(c.memory_available_mib),
                mib(c.memory_total_mib),
                mib(c.memory_reserved_mib),
                mib(usable)
            ),
        ),
        (
            "Disk",
            format!("{} GiB free of {} GiB", c.disk_free_gib, c.disk_total_gib),
        ),
        ("CPU threads", c.cpu_threads.to_string()),
    ]);
    if !c.storage.is_empty() {
        out.push_str("\nStorage:\n");
        out.push_str(&storage(&c.storage));
    }
    if !c.nodes.is_empty() {
        out.push_str("\nNodes:\n");
        out.push_str(&nodes(&c.nodes));
    }
    out
}

/// Format the `VERSION` column for `labctl nodes` / `labctl node list`.
fn node_version_cell(n: &NodeInfo) -> String {
    let current = n.version.as_deref().filter(|s| !s.is_empty());
    let target = n.target_version.as_deref().filter(|s| !s.is_empty());

    if n.update_state.is_some_and(NodeUpdateState::is_active) {
        return match (current, target) {
            (Some(cur), Some(tgt)) if cur != tgt => format!("{cur} -> {tgt} (updating)"),
            (_, Some(tgt)) => format!("{tgt} (updating)"),
            (Some(cur), None) => format!("{cur} (updating)"),
            (None, None) => "updating".into(),
        };
    }

    let mut showed_target = false;
    let mut out = match (current, target) {
        (Some(cur), Some(tgt)) if cur != tgt && n.version_status != NodeVersionStatus::UpToDate => {
            showed_target = true;
            format!("{cur} -> {tgt}")
        }
        (Some(cur), _) => cur.to_owned(),
        (None, _) => "-".into(),
    };

    if n.update_policy == NodeUpdateOverride::Pinned {
        out.push_str(" (pinned)");
    } else if n.version_status == NodeVersionStatus::Incompatible {
        out.push_str(" (incompatible)");
    } else if n.version_status == NodeVersionStatus::UpdateAvailable && !showed_target {
        out.push_str(" (update available)");
    }
    out
}

/// Compute nodes (`labctl nodes`, `labctl node list`, and the `Nodes:` section of `labctl capacity`).
pub fn nodes(ns: &[NodeInfo]) -> String {
    table_or_empty(
        ns,
        "No compute nodes registered.\n",
        &[
            "NAME",
            "ID",
            "PROVIDER",
            "STATUS",
            "VERSION",
            "VMS",
            "RAM",
            "DISK",
            "LAST SEEN",
        ],
        |n| {
            let (vms, ram, disk) = match &n.capacity {
                Some(cap) => {
                    let usable = cap
                        .memory_available_mib
                        .saturating_sub(cap.memory_reserved_mib.max(n.memory_reserve_mib));
                    let vms = match n.max_vms {
                        Some(limit) => format!("{}/{}", cap.running_vms, limit),
                        None if cap.max_vms > 0 => format!("{}/{}", cap.running_vms, cap.max_vms),
                        None => cap.running_vms.to_string(),
                    };
                    (
                        vms,
                        format!("{} free of {}", mib(usable), mib(cap.memory_total_mib)),
                        format!(
                            "{} GiB free of {} GiB",
                            cap.disk_free_gib, cap.disk_total_gib
                        ),
                    )
                }
                None => ("-".into(), "-".into(), "-".into()),
            };
            let mut status = label(&n.status);
            if n.draining {
                status.push_str(" (draining)");
            } else if !n.schedulable {
                status.push_str(" (unschedulable)");
            }
            vec![
                n.name.clone(),
                n.id.clone(),
                label(&n.provider),
                status,
                node_version_cell(n),
                vms,
                ram,
                disk,
                n.last_seen_at.as_ref().map_or_else(|| "-".into(), when),
            ]
        },
    )
}

/// Detailed view of a single compute node (`labctl node inspect`).
pub fn node_detail(n: &NodeInfo) -> String {
    let oses: Vec<String> = n.supported_os.iter().map(label).collect();
    let version = format!(
        "{} ({})",
        n.version.as_deref().unwrap_or("-"),
        label(&n.version_status)
    );
    let c = &n.capabilities;
    let caps: Vec<String> = [
        (c.live_snapshots, "live_snapshots"),
        (c.hibernate, "hibernate"),
        (c.send_key, "send_key"),
        (c.send_mouse, "send_mouse"),
        (c.net_offline, "net_offline"),
        (c.net_isolated, "net_isolated"),
        (c.net_slow_tc, "net_slow_tc"),
        (c.flatten_disk, "flatten_disk"),
        (c.archive_export, "archive_export"),
        (c.domain_stats, "domain_stats"),
        (c.cdrom_media, "cdrom_media"),
        (c.remote_update, "remote_update"),
    ]
    .into_iter()
    .filter(|(flag, _)| *flag)
    .map(|(_, name)| name.to_owned())
    .collect();
    let mut pairs = vec![
        ("Name", n.name.clone()),
        ("ID", n.id.clone()),
        ("Provider", label(&n.provider)),
        ("Arch", or_dash(non_empty(&n.arch))),
        ("Target triple", or_dash(n.target_triple.as_deref())),
        ("Supported OS", join_or(&oses, ", ", "-")),
        ("Status", label(&n.status)),
        ("Draining", yes_no(n.draining)),
        ("Schedulable", yes_no(n.schedulable)),
        ("RAM reserve", mib(n.memory_reserve_mib)),
        (
            "Max VMs",
            n.max_vms
                .map_or_else(|| "unlimited".into(), |v| v.to_string()),
        ),
        ("Labels", join_or(&n.labels, ", ", "-")),
        ("Version", version),
        ("Remote update", yes_no(n.capabilities.remote_update)),
        ("Update policy", label(&n.update_policy)),
    ];
    push_nonempty(
        &mut pairs,
        "Update hold reason",
        n.update_hold_reason.as_deref(),
    );
    push_opt(&mut pairs, "Update state", n.update_state, |s| label(&s));
    push_nonempty(&mut pairs, "Target version", n.target_version.as_deref());
    push_opt(
        &mut pairs,
        "Active update job",
        n.active_update_job_id,
        |id| id.to_string(),
    );
    push_opt(&mut pairs, "Last update", n.last_update_at.as_ref(), when);
    push_opt(
        &mut pairs,
        "Last update error",
        n.last_update_error.as_ref(),
        format_api_error,
    );
    pairs.push(("Capabilities", join_or(&caps, ", ", "none")));
    pairs.push((
        "Last seen",
        n.last_seen_at.as_ref().map_or_else(|| "-".into(), when),
    ));
    if let Some(cap) = &n.capacity {
        let usable = cap
            .memory_available_mib
            .saturating_sub(cap.memory_reserved_mib.max(n.memory_reserve_mib));
        pairs.extend([
            ("Hostname", cap.hostname.clone()),
            ("CPU threads", cap.cpu_threads.to_string()),
            (
                "RAM",
                format!("{} usable of {}", mib(usable), mib(cap.memory_total_mib)),
            ),
            (
                "Disk",
                format!(
                    "{} GiB free of {} GiB",
                    cap.disk_free_gib, cap.disk_total_gib
                ),
            ),
            ("Running VMs", cap.running_vms.to_string()),
        ]);
        push_opt(&mut pairs, "CPU usage", cap.cpu_usage_pct, |v| {
            format!("{v:.1}%")
        });
        if let (Some(l1), Some(l5), Some(l15)) =
            (cap.load_avg_1m, cap.load_avg_5m, cap.load_avg_15m)
        {
            pairs.push(("Load average", format!("{l1:.2} / {l5:.2} / {l15:.2}")));
        }
        push_opt(&mut pairs, "Cache used", cap.cache_used_bytes, bytes_human);
        if !cap.cached_images.is_empty() {
            pairs.push(("Cached images", cap.cached_images.join(", ")));
        }
    }
    if let Some(t) = &n.transport {
        push_opt(&mut pairs, "WS RTT", t.ws_rtt_ms, |rtt| format!("{rtt} ms"));
        pairs.push(("Active streams", t.active_streams.to_string()));
    }
    kv(&pairs)
}

fn format_maintenance_window(w: Option<&NodeUpdateMaintenanceWindow>) -> String {
    const DAY_NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let Some(w) = w.filter(|w| w.enabled) else {
        return "disabled (any time)".into();
    };
    let mut names = Vec::new();
    for &d in &w.days {
        if let Some(&name) = DAY_NAMES.get(usize::from(d))
            && !names.contains(&name)
        {
            names.push(name);
        }
    }
    let days = if names.is_empty() {
        "daily".to_owned()
    } else {
        names.join(", ")
    };
    format!(
        "{days} {:02}:00 UTC ({}h)",
        w.start_hour_utc, w.duration_hours
    )
}

fn short_sha256(hex: &str) -> String {
    if hex.chars().count() > 12 {
        hex.chars().take(12).collect()
    } else if hex.is_empty() {
        "-".into()
    } else {
        hex.to_owned()
    }
}

/// Fleet worker node update policy, rollout status, hosted releases, and recent updates
/// (`labctl node updates`).
pub fn node_updates(o: &NodeUpdateOverview) -> String {
    let mut out = kv(&[
        ("Controller version", o.controller_version.clone()),
        ("Policy mode", label(&o.policy.mode)),
        ("Drain mode", label(&o.policy.drain_mode)),
        ("Max concurrent", o.policy.max_concurrent.to_string()),
        ("Pause on failure", yes_no(o.policy.pause_on_failure)),
        ("Auto cordon", yes_no(o.policy.auto_cordon)),
        ("Drain timeout", format!("{}s", o.policy.drain_timeout_secs)),
        (
            "Maintenance window",
            format_maintenance_window(o.policy.maintenance_window.as_ref()),
        ),
    ]);

    if let Some(r) = &o.rollout {
        out.push_str("\nRollout:\n");
        let mut rpairs = vec![
            ("ID", r.id.to_string()),
            ("State", label(&r.state)),
            ("Trigger", label(&r.trigger)),
            ("Target version", r.target_version.clone()),
            ("Drain mode", label(&r.drain_mode)),
            (
                "Progress",
                format!(
                    "{}/{} completed ({} skipped)",
                    r.completed_node_ids.len(),
                    r.node_ids.len(),
                    r.skipped_node_ids.len()
                ),
            ),
            ("Nodes", join_or(&r.node_ids, ", ", "-")),
        ];
        push_opt(&mut rpairs, "Failed node", r.failed_node_id.clone(), |s| s);
        push_nonempty(&mut rpairs, "Pause reason", r.pause_reason.as_deref());
        push_opt(
            &mut rpairs,
            "Last error",
            r.last_error.as_ref(),
            format_api_error,
        );
        rpairs.push(("Started", when(&r.created_at)));
        push_opt(&mut rpairs, "Finished", r.finished_at.as_ref(), when);
        out.push_str(&kv(&rpairs));
    }

    out.push_str("\nHosted releases:\n");
    out.push_str(&table_or_empty(
        &o.hosted_releases,
        "No controller-hosted releases.\n",
        &["VERSION", "TARGET", "SIZE", "SHA256", "UPLOADED"],
        |a| {
            vec![
                a.version.clone(),
                a.target_triple.clone(),
                bytes_human(a.size_bytes),
                short_sha256(&a.sha256),
                when(&a.uploaded_at),
            ]
        },
    ));

    out.push_str("\nRecent updates:\n");
    out.push_str(&table_or_empty(
        &o.recent_updates,
        "No recent node updates.\n",
        &[
            "NODE", "VERSION", "STATE", "TRIGGER", "DRAIN", "STARTED", "JOB", "ERROR",
        ],
        |u| {
            let version = match u.from_version.as_deref().filter(|s| !s.is_empty()) {
                Some(from) => format!("{from} -> {}", u.to_version),
                None => u.to_version.clone(),
            };
            vec![
                u.node_id.clone(),
                version,
                label(&u.state),
                label(&u.trigger),
                label(&u.drain_mode),
                when(&u.started_at),
                u.job_id.as_ref().map_or_else(|| "-".into(), short_id),
                u.error
                    .as_ref()
                    .map_or_else(|| "-".into(), format_api_error),
            ]
        },
    ));
    out
}

/// Recent host performance telemetry samples (`labctl node metrics <id>`).
pub fn node_metrics(h: &NodeMetricsHistory) -> String {
    let io_pair = |a: Option<u64>, b: Option<u64>| match (a, b) {
        (None, None) => "-".into(),
        (x, y) => format!("{}/{}", rate_bps(x), rate_bps(y)),
    };
    table_or_empty(
        &h.points,
        &format!("No metrics recorded yet for node {}.\n", h.node_id),
        &[
            "TIME",
            "CPU",
            "LOAD 1M",
            "RAM",
            "DISK",
            "DISK R/W",
            "NET RX/TX",
            "VMS",
            "RTT",
        ],
        |p| {
            vec![
                when_secs(&p.ts),
                p.cpu_usage_pct
                    .map_or_else(|| "-".into(), |c| format!("{c:.1}%")),
                p.load_avg_1m
                    .map_or_else(|| "-".into(), |l| format!("{l:.2}")),
                format!("{}/{}", mib(p.memory_used_mib), mib(p.memory_total_mib)),
                format!("{}/{} GiB", p.disk_used_gib, p.disk_total_gib),
                io_pair(p.disk_read_bytes_per_sec, p.disk_write_bytes_per_sec),
                io_pair(p.net_rx_bytes_per_sec, p.net_tx_bytes_per_sec),
                p.running_vms.to_string(),
                p.ws_rtt_ms
                    .map_or_else(|| "-".into(), |ms| format!("{ms} ms")),
            ]
        },
    )
}

/// Recent VM resource telemetry samples (`labctl metrics <machine>`).
pub fn machine_metrics(name: &str, h: &MachineMetricsHistory) -> String {
    table_or_empty(
        &h.points,
        &format!("No metrics recorded yet for {name}.\n"),
        &["TIME", "CPU", "RAM", "DISK USED"],
        |p| {
            let ram = match p.memory_used_mib {
                Some(used) => format!("{}/{}", mib(used), mib(p.memory_total_mib)),
                None => format!("-/{}", mib(p.memory_total_mib)),
            };
            vec![
                when_secs(&p.ts),
                format!("{:.1}%", p.cpu_pct),
                ram,
                p.disk_used_bytes.map_or_else(|| "-".into(), bytes_human),
            ]
        },
    )
}

fn gb(b: u64) -> String {
    format!("{:.1} GB", b as f64 / 1e9)
}

/// The storage locations (`Storage:` part of `labctl capacity`).
pub fn storage(locs: &[lab_core::StorageLocation]) -> String {
    let mut out = table_rows(locs, &["LOCATION", "PATH", "SPACE", "DISK"], |l| {
        let space = match (l.available, l.free_bytes, l.total_bytes) {
            (true, Some(f), Some(t)) => format!("{} free of {}", gb(f), gb(t)),
            (true, _, _) => "?".into(),
            (false, _, _) => "UNAVAILABLE".into(),
        };
        let mut disk = l.device.clone().unwrap_or_else(|| "-".into());
        match (l.rotational, l.usb) {
            (_, Some(true)) => disk.push_str(" (USB)"),
            (Some(true), _) => disk.push_str(" (spinning disk)"),
            _ => {}
        }
        vec![label(&l.kind), l.path.clone(), space, disk]
    });
    for l in locs.iter().filter(|l| !l.available) {
        let _ = writeln!(
            out,
            "  {}: {}\n    Fix: {}",
            label(&l.kind),
            l.reason.as_deref().unwrap_or("unavailable"),
            l.hint
                .as_deref()
                .unwrap_or("check host storage configuration")
        );
    }
    out
}

pub fn catalog(c: &CatalogResponse) -> String {
    let mut out = table_rows(
        &c.os,
        &["ID", "NAME", "AVAILABLE", "READY IN", "WHY NOT"],
        |o| {
            vec![
                o.id.clone(),
                o.name.clone(),
                yes_no(o.available),
                format!("~{} min", o.minutes),
                o.reason.clone().unwrap_or_default(),
            ]
        },
    );
    out.push_str("\nSizes:\n");
    out.push_str(&table_rows(
        &c.presets,
        &["SIZE", "OS", "VCPUS", "MEMORY", "DISK"],
        |p| {
            vec![
                label(&p.id),
                label(&p.os),
                p.vcpus.to_string(),
                mib(p.memory_mib),
                format!("{} GiB", p.disk_gib),
            ]
        },
    ));
    out
}

pub fn bytes(n: Option<u64>) -> String {
    match n {
        Some(b) if b >= 1_000_000_000 => format!("{:.1} GB", b as f64 / 1e9),
        Some(b) => format!("{:.0} MB", b as f64 / 1e6),
        None => "-".into(),
    }
}

pub fn images(is: &[Image]) -> String {
    table_or_empty(
        is,
        "No images yet. See `labctl catalog`, then add or build images on the Images page in the web portal.\n",
        &[
            "ID",
            "CATALOG",
            "KIND",
            "STATE",
            "SIZE",
            "USED BY",
            "PATH / NOTE",
        ],
        |i| {
            let note = match (&i.error, i.state) {
                (Some(e), _) => e.clone(),
                (None, ImageState::Pending) => match i.job_id {
                    Some(j) => format!("in progress (job {})", short_id(&j)),
                    None => "in progress".into(),
                },
                _ => match (&i.custom, &i.custom_iso) {
                    (Some(c), _) => {
                        let raw = if c.boot_mode == BaseImageBootMode::Raw {
                            " (raw)"
                        } else {
                            ""
                        };
                        format!(
                            "\"{}\"{raw} by {} from {}",
                            i.name, c.created_by_login, c.source_machine_name
                        )
                    }
                    (None, Some(ci)) => {
                        format!(
                            "\"{}\" ({}) by {}",
                            i.name,
                            label(&ci.os),
                            ci.created_by_login
                        )
                    }
                    (None, None) => i.path.clone(),
                },
            };
            let kind = if i.custom.is_some() {
                "custom".to_owned()
            } else if i.custom_iso.is_some() {
                "custom iso".to_owned()
            } else {
                label(&i.kind)
            };
            vec![
                short_id(&i.id),
                i.catalog_id.clone(),
                kind,
                label(&i.state),
                bytes(i.size_bytes),
                i.used_by.to_string(),
                note,
            ]
        },
    )
}

fn os_labels(has: impl Fn(OsFamily) -> bool) -> Vec<String> {
    [OsFamily::Windows, OsFamily::Linux, OsFamily::MacOs]
        .into_iter()
        .filter(|os| has(*os))
        .map(|os| label(&os))
        .collect()
}

/// `labctl pack list`.
pub fn packs(ps: &[SoftwarePackSummary]) -> String {
    table_or_empty(
        ps,
        "No software packs yet. Create or import one on the Software page.\n",
        &[
            "ID",
            "SLUG",
            "NAME",
            "SCOPE",
            "VISIBILITY",
            "CATEGORY",
            "OS",
            "SOURCE",
            "PROFILES",
            "MACHINES",
        ],
        |p| {
            let oses = p
                .supported_os
                .iter()
                .map(label)
                .collect::<Vec<_>>()
                .join(",");
            vec![
                short_id(&p.id),
                p.slug.clone(),
                p.name.clone(),
                scope_label(p.scope, p.owner_name.as_deref()),
                label(&p.visibility),
                or_dash(non_empty(&p.category)),
                oses,
                label(&p.source),
                p.profile_count.to_string(),
                p.machine_count.to_string(),
            ]
        },
    )
}

/// `labctl pack inspect`.
pub fn pack_detail(p: &SoftwarePack) -> String {
    let oses = os_labels(|os| p.manifest.os.get(os).is_some());
    let actions: Vec<String> = p.manifest.actions.iter().map(|a| a.slug.clone()).collect();
    let mut pairs = vec![
        ("ID", p.id.to_string()),
        ("Slug", p.slug.clone()),
        ("Name", p.name.clone()),
        ("Scope", scope_label(p.scope, p.owner_name.as_deref())),
        ("Visibility", label(&p.visibility)),
        ("Version", or_dash(non_empty(&p.version))),
        ("Category", or_dash(non_empty(&p.category))),
        ("Source", label(&p.source)),
        ("OS", join_or(&oses, ", ", "-")),
        ("Actions", join_or(&actions, ", ", "-")),
        ("Profiles", p.profile_count.to_string()),
        ("Machines", p.machine_count.to_string()),
        ("Description", or_dash(non_empty(&p.description))),
    ];
    if !p.required_node_labels.is_empty() {
        pairs.push(("Node labels", p.required_node_labels.join(", ")));
    }
    kv(&pairs)
}

/// `labctl pack-profile list`.
pub fn pack_profiles(ps: &[PackProfile]) -> String {
    table_or_empty(
        ps,
        "No pack profiles yet. An admin creates one on the Software Packs page.\n",
        &["ID", "NAME", "PACK", "SECRETS", "MACHINES"],
        |p| {
            vec![
                short_id(&p.id),
                p.name.clone(),
                p.pack_slug.clone(),
                p.secret_keys_set.len().to_string(),
                p.machine_count.to_string(),
            ]
        },
    )
}

/// `labctl pack-profile inspect`.
pub fn pack_profile_detail(p: &PackProfile) -> String {
    let mut out = kv(&[
        ("ID", p.id.to_string()),
        ("Name", p.name.clone()),
        (
            "Pack",
            format!("{} ({})", p.pack_slug, short_id(&p.pack_id)),
        ),
        ("Secrets set", join_or(&p.secret_keys_set, ", ", "none")),
        ("Machines", p.machine_count.to_string()),
    ]);
    if !p.params.is_empty() {
        let _ = writeln!(out, "Parameters:");
        for (k, v) in &p.params {
            let _ = writeln!(out, "  {k}: {v}");
        }
    }
    out
}

/// `labctl software list`.
pub fn machine_packs(m: &Machine, ps: &[MachinePackDetail]) -> String {
    table_or_empty(
        ps,
        &format!("No software packs tracked on {}.\n", m.name),
        &["SLUG", "PACK", "PROFILE", "STATE", "VERSION", "CHECKED"],
        |p| {
            vec![
                p.pack_slug.clone(),
                p.pack_name.clone(),
                or_dash(p.profile_name.as_deref()),
                label(&p.state),
                or_dash(p.version.as_deref()),
                p.checked_at.as_ref().map_or_else(|| "never".into(), when),
            ]
        },
    )
}

/// `labctl software check` / post-install summary.
pub fn machine_pack_detail(m: &Machine, p: &MachinePackDetail) -> String {
    let mut pairs = vec![
        ("Machine", m.name.clone()),
        ("Pack", format!("{} ({})", p.pack_name, p.pack_slug)),
        ("State", label(&p.state)),
        ("Healthy", yes_no(p.healthy)),
        ("Version", or_dash(p.version.as_deref())),
        ("Profile", or_dash(p.profile_name.as_deref())),
        ("Mode", label(&p.mode)),
        ("Deferred start", yes_no(p.deferred_start)),
        (
            "Checked",
            p.checked_at.as_ref().map_or_else(|| "never".into(), when),
        ),
    ];
    push_opt(&mut pairs, "Summary", p.summary.clone(), |s| s);
    push_opt(&mut pairs, "Logs", p.logs.as_ref(), |l| {
        format!(
            "{} ({} bytes, {})",
            l.download_url,
            l.size_bytes,
            when(&l.collected_at)
        )
    });
    let mut out = kv(&pairs);
    for (i, s) in p.steps.iter().enumerate() {
        let _ = writeln!(
            out,
            "  [{}] {}. {}",
            if s.done { "x" } else { " " },
            i + 1,
            s.text.lines().next().unwrap_or("")
        );
    }
    out
}

/// `labctl runbook list`.
pub fn runbooks(rbs: &[RunbookScript]) -> String {
    table_or_empty(
        rbs,
        "No runbooks yet. Create or import one on the Software page.\n",
        &[
            "ID",
            "SLUG",
            "NAME",
            "SCOPE",
            "VISIBILITY",
            "CATEGORY",
            "OS",
            "SOURCE",
        ],
        |r| {
            vec![
                short_id(&r.id),
                r.slug.clone(),
                r.name.clone(),
                scope_label(r.scope, r.owner_name.as_deref()),
                label(&r.visibility),
                or_dash(non_empty(&r.category)),
                os_labels(|os| r.manifest.os.get(os).is_some()).join(","),
                label(&r.source),
            ]
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tests::machine as m;
    use lab_core::{
        ApiError, CustomImageInfo, CustomIsoInfo, DiskBus, GroupQuota, ImageKind, JobKind,
        JobState, MachineHardwareConfig, MachineMetricsPoint, MachineState, NodeCapabilities,
        NodeCapacity, NodeMetricsPoint, NodeReleaseAsset, NodeRolloutState, NodeRolloutStatus,
        NodeRolloutTrigger, NodeStatus, NodeUpdateDrainMode, NodeUpdatePolicy,
        NodeUpdatePolicyMode, NodeUpdateRecord, NodeUpdateTrigger, PackSource, ProviderKind, Quota,
        ResourceVisibility, Role,
    };
    use uuid::Uuid;

    fn assert_contains_all(haystack: &str, needles: &[&str]) {
        for n in needles {
            assert!(haystack.contains(n), "missing {n:?} in:\n{haystack}");
        }
    }

    fn host_capacity(nodes: Vec<NodeInfo>) -> HostCapacity {
        HostCapacity {
            hostname: "labhost".into(),
            memory_total_mib: 65536,
            memory_available_mib: 40960,
            memory_reserved_mib: 16384,
            disk_total_gib: 228,
            disk_free_gib: 155,
            cpu_threads: 48,
            storage: vec![],
            nodes,
            storage_backend: lab_core::StorageBackendKind::LocalFs,
        }
    }

    fn sample_node(id: &str, provider: ProviderKind) -> NodeInfo {
        NodeInfo {
            id: id.into(),
            name: id.into(),
            provider,
            arch: if provider == ProviderKind::Tart {
                "aarch64"
            } else {
                "x86_64"
            }
            .into(),
            supported_os: vec![if provider == ProviderKind::Tart {
                OsFamily::MacOs
            } else {
                OsFamily::Linux
            }],
            status: NodeStatus::Online,
            draining: false,
            schedulable: true,
            memory_reserve_mib: 4096,
            max_vms: None,
            labels: vec![],
            capabilities: NodeCapabilities::default(),
            version: Some("0.4.0".into()),
            version_status: NodeVersionStatus::UpToDate,
            last_seen_at: Some(OffsetDateTime::UNIX_EPOCH),
            capacity: None,
            transport: None,
            update_policy: NodeUpdateOverride::Inherit,
            target_triple: Some(
                if provider == ProviderKind::Tart {
                    "aarch64-apple-darwin"
                } else {
                    "x86_64-unknown-linux-gnu"
                }
                .into(),
            ),
            update_hold_reason: None,
            update_state: None,
            target_version: None,
            active_update_job_id: None,
            last_update_at: None,
            last_update_error: None,
        }
    }

    fn sample_image(id: Uuid, kind: ImageKind, name: &str, path: &str, size: u64) -> Image {
        Image {
            id,
            catalog_id: "custom".into(),
            kind,
            name: name.into(),
            path: path.into(),
            state: ImageState::Ready,
            size_bytes: Some(size),
            sha256: Some("abc".into()),
            managed: true,
            used_by: 0,
            used_by_names: vec![],
            job_id: None,
            error: None,
            created_at: OffsetDateTime::UNIX_EPOCH,
            custom: None,
            custom_iso: None,
            baked_packs: vec![],
            required_node_labels: vec![],
        }
    }

    fn job(state: JobState, error: Option<ApiError>) -> Job {
        Job {
            id: "1a2b3c4d-0000-4000-8000-000000000000".parse().unwrap(),
            kind: JobKind::CreateMachine,
            state,
            machine_id: None,
            machine_name: None,
            machine_imported: None,
            user_id: Some(Uuid::nil()),
            message: "Copying disk".into(),
            progress: Some(0.456),
            eta_seconds: None,
            step_index: None,
            step_count: None,
            step_label: None,
            steps: vec![],
            error,
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn table_alignment() {
        let t = table(
            &["A", "LONGER", "C"],
            &[
                vec!["xxxx".into(), "y".into(), String::new()],
                vec!["z".into(), "wwwwwww".into(), "end".into()],
            ],
        );
        assert_eq!(t, "A     LONGER   C\nxxxx  y\nz     wwwwwww  end\n");
    }

    #[test]
    fn machines_table() {
        let mut web = m("web-1", "3f2a1b4c-0000-4000-8000-000000000001");
        web.ip_address = Some("192.168.122.15".into());
        let mut win = m("win11", "9c0d2e11-0000-4000-8000-000000000002");
        win.state = MachineState::Stopped;
        win.os_variant = "win11-24h2".into();
        win.resources.memory_mib = 8192;
        win.resources.disk_gib = 80;
        win.network_condition = lab_core::NetworkCondition::of(lab_core::NetworkMode::Offline);
        assert_eq!(
            machines(&[web, win]),
            "\
NAME   STATE    OS                    CPUS  RAM    DISK    IP              NET      VISIBILITY  TAGS  ID
web-1  running  ubuntu-24.04-desktop  2     2 GiB  24 GiB  192.168.122.15  -        private     -     3f2a1b4c
win11  stopped  win11-24h2            2     8 GiB  80 GiB  -               offline  private     -     9c0d2e11
"
        );
        assert_eq!(
            machines(&[]),
            "No machines yet. Create one in the portal.\n"
        );
    }

    #[test]
    fn machine_detail() {
        let mut x = m("web-1", "3f2a1b4c-0000-4000-8000-000000000001");
        x.notes = "for the demo".into();
        let snaps = vec![Snapshot {
            name: "clean".into(),
            description: String::new(),
            created_at: OffsetDateTime::UNIX_EPOCH,
            is_current: true,
            created_by: None,
            size_bytes: None,
            packs_snapshot: Vec::new(),
            clean_packs: Vec::new(),
        }];
        let text = machine(&x, &snaps);
        assert!(text.starts_with("Name:       web-1\nID:         3f2a1b4c-0000-4000-8000-000000000001\nState:      running\n"), "{text}");
        assert_contains_all(
            &text,
            &[
                "Size:       2 vCPUs, 2 GiB RAM, 24 GiB disk\n",
                "Backend:    libvirt tl-web-1\n",
                "Notes:\n  for the demo\n",
            ],
        );
        assert!(text.ends_with("Snapshots:\nNAME     CREATED            DESCRIPTION\nclean *  1970-01-01 00:00Z  -\n"), "{text}");
        assert!(machine(&x, &[]).ends_with("No snapshots.\n"));
    }

    #[test]
    fn jobs_table() {
        let failed = job(
            JobState::Failed,
            Some(ApiError {
                code: "capacity".into(),
                message: "not enough RAM".into(),
                hint: Some("Stop a machine".into()),
                field: None,
            }),
        );
        assert_eq!(
            jobs(&[job(JobState::Running, None), failed]),
            "\
ID        KIND            STATE    PROGRESS  UPDATED            MESSAGE
1a2b3c4d  create machine  running  46%       1970-01-01 00:00Z  Copying disk
1a2b3c4d  create machine  failed   46%       1970-01-01 00:00Z  not enough RAM (Stop a machine)
"
        );
    }

    #[test]
    fn user_and_capacity() {
        let u = User {
            id: Uuid::nil(),
            login: "alice@example.com".into(),
            display_name: "Alice".into(),
            role: Role::Admin,
            quota: Quota {
                max_vcpus: 16,
                max_memory_mib: 32768,
                max_disk_gib: 500,
                max_running: 3,
            },
            created_at: OffsetDateTime::UNIX_EPOCH,
            disabled: false,
            groups: Vec::new(),
        };
        assert_eq!(
            user(&u),
            "\
Login:        alice@example.com
Name:         Alice
Role:         admin
Quota:        3 running machines, 16 vCPUs, 32 GiB RAM, 500 GiB disk
Member since: 1970-01-01 00:00Z
"
        );
        let text = capacity(&host_capacity(vec![]));
        assert!(text.starts_with("Memory:      40 GiB available of 64 GiB (16 GiB kept back for other services, so 24 GiB for new machines)\n"), "{text}");
        assert!(text.contains("CPU threads: 48\n"));
        assert!(!text.contains("Nodes:\n"), "{text}");
    }

    #[test]
    fn nodes_table_and_capacity_with_nodes() {
        assert_eq!(nodes(&[]), "No compute nodes registered.\n");

        let mut online = sample_node("mac-node", ProviderKind::Tart);
        online.name = "MacBook Pro".into();
        online.memory_reserve_mib = 16_384;
        online.max_vms = Some(2);
        online.labels = vec!["apple-silicon".into()];
        online.version = Some("0.1.0".into());
        online.capacity = Some(NodeCapacity {
            hostname: "macbook-pro.local".into(),
            memory_total_mib: 49_152,
            memory_available_mib: 36_864,
            memory_reserved_mib: 16_384,
            disk_total_gib: 1000,
            disk_free_gib: 420,
            cpu_threads: 14,
            max_vms: 2,
            running_vms: 1,
            cached_images: vec!["ghcr.io/cirruslabs/macos-tahoe-base:latest".into()],
            ..NodeCapacity::default()
        });

        let mut offline = sample_node("mac-mini", ProviderKind::Tart);
        offline.name = "Mac mini".into();
        offline.status = NodeStatus::Offline;
        offline.memory_reserve_mib = 8_192;
        offline.version = None;
        offline.last_seen_at = None;
        offline.target_triple = None;

        let table_out = nodes(&[online.clone(), offline]);
        assert!(
            table_out.starts_with("NAME         ID        PROVIDER  STATUS   VERSION  VMS  RAM"),
            "{table_out}"
        );
        assert_contains_all(
            &table_out,
            &[
                "MacBook Pro  mac-node  tart      online   0.1.0    1/2  20 GiB free of 48 GiB  420 GiB free of 1000 GiB  1970-01-01 00:00Z\n",
                "Mac mini     mac-mini  tart      offline  -        -    -                      -                         -\n",
            ],
        );

        let cap_out = capacity(&host_capacity(vec![online]));
        assert_contains_all(&cap_out, &["\nNodes:\nNAME", "MacBook Pro"]);
    }

    #[test]
    fn labels() {
        assert_eq!(label(&MachineState::Running), "running");
        assert_eq!(label(&JobKind::InstallPack), "install pack");
        assert_eq!(label(&JobKind::UpdateMedia), "update media");
        assert_eq!(mib(1536), "1.5 GiB");
        assert_eq!(mib(512), "512 MiB");
    }

    #[test]
    fn machine_iso_boot_hardware_media_and_custom_iso_rendering() {
        let iso_id: Uuid = "11111111-0000-4000-8000-000000000001".parse().unwrap();
        let raw_id: Uuid = "22222222-0000-4000-8000-000000000002".parse().unwrap();
        let mut x = m("win-iso", "3f2a1b4c-0000-4000-8000-000000000001");
        x.os = OsFamily::Windows;
        x.os_variant = "custom-iso".into();
        x.iso_boot = true;
        x.hardware = Some(MachineHardwareConfig {
            disk_bus: DiskBus::Sata,
            secure_boot: Some(true),
            tpm: Some(true),
            thermal_sensors: None,
            battery: None,
        });
        x.attached_media = vec![
            AttachedMedia {
                target_dev: "sdb".into(),
                image_id: Some(iso_id),
                image_name: Some("Windows 11 ISO".into()),
                boot_order: Some(1),
            },
            AttachedMedia {
                target_dev: "sdc".into(),
                image_id: None,
                image_name: None,
                boot_order: None,
            },
        ];

        assert_contains_all(
            &machine(&x, &[]),
            &[
                "OS:         custom-iso (windows, ISO boot)\n",
                "Hardware: disk sata, secure boot on, TPM on\n",
                "Media: sdb: Windows 11 ISO (boot #1), sdc: empty\n",
            ],
        );

        assert_contains_all(
            &media(&x, &x.attached_media),
            &[
                "DEVICE  MEDIA           IMAGE ID  BOOT",
                "sdb     Windows 11 ISO  11111111  #1",
                "sdc     (empty)         -         -",
            ],
        );
        assert_eq!(media(&x, &[]), "No optical drives on win-iso.\n");

        let mut iso_img = sample_image(
            iso_id,
            ImageKind::Iso,
            "Windows 11 ISO",
            "/srv/library/sha256/abc.iso",
            5_000_000_000,
        );
        iso_img.used_by = 1;
        iso_img.used_by_names = vec!["win-iso".into()];
        iso_img.custom_iso = Some(CustomIsoInfo {
            description: "Retail ISO".into(),
            os: OsFamily::Windows,
            created_by: Uuid::nil(),
            created_by_login: "alice@example.com".into(),
        });
        let mut raw_img = sample_image(
            raw_id,
            ImageKind::Golden,
            "Win11 Raw",
            "/srv/library/raw.qcow2",
            12_000_000_000,
        );
        raw_img.custom = Some(CustomImageInfo {
            description: String::new(),
            os: OsFamily::Windows,
            created_by: Uuid::nil(),
            created_by_login: "alice@example.com".into(),
            source_machine_id: x.id,
            source_machine_name: "win-iso".into(),
            disk_gib: 64,
            boot_mode: BaseImageBootMode::Raw,
            hardware: x.hardware,
        });
        assert_contains_all(
            &images(&[iso_img, raw_img]),
            &[
                "custom iso",
                "\"Windows 11 ISO\" (windows) by alice@example.com",
                "\"Win11 Raw\" (raw) by alice@example.com from win-iso",
            ],
        );
    }

    #[test]
    fn table_handles_ragged_rows_without_panicking() {
        let rows = vec![
            vec!["short".to_owned()],
            vec![
                "alpha".to_owned(),
                "beta".to_owned(),
                "extra-col-wider-than-nothing".to_owned(),
                "col4".to_owned(),
            ],
            vec![],
        ];
        assert_contains_all(
            &table(&["H1", "H2"], &rows),
            &[
                "H1     H2",
                "short\n",
                "alpha  beta  extra-col-wider-than-nothing  col4\n",
            ],
        );
    }

    #[test]
    fn metrics_tables_render_empty_and_populated_samples() {
        assert!(
            node_metrics(&NodeMetricsHistory {
                node_id: "kvm-01".into(),
                points: vec![],
            })
            .contains("No metrics recorded yet for node kvm-01")
        );
        assert!(
            machine_metrics(
                "win-1",
                &MachineMetricsHistory {
                    machine_id: Uuid::nil(),
                    points: vec![],
                }
            )
            .contains("No metrics recorded yet for win-1")
        );

        let rendered = node_metrics(&NodeMetricsHistory {
            node_id: "kvm-01".into(),
            points: vec![NodeMetricsPoint {
                ts: OffsetDateTime::UNIX_EPOCH,
                cpu_usage_pct: Some(41.2),
                load_avg_1m: Some(2.15),
                memory_used_mib: 16384,
                memory_total_mib: 65536,
                disk_used_gib: 80,
                disk_total_gib: 400,
                disk_read_bytes_per_sec: Some(10 * 1024 * 1024),
                disk_write_bytes_per_sec: Some(2 * 1024 * 1024),
                net_rx_bytes_per_sec: None,
                net_tx_bytes_per_sec: None,
                running_vms: 4,
                ws_rtt_ms: Some(9),
            }],
        });
        assert_contains_all(
            &rendered,
            &[
                "1970-01-01 00:00:00Z",
                "41.2%",
                "2.15",
                "16 GiB/64 GiB",
                "10.0 MiB/s/2.0 MiB/s",
                "9 ms",
            ],
        );

        let vm_rendered = machine_metrics(
            "win-1",
            &MachineMetricsHistory {
                machine_id: Uuid::nil(),
                points: vec![MachineMetricsPoint {
                    ts: OffsetDateTime::UNIX_EPOCH,
                    cpu_pct: 7.4,
                    memory_used_mib: Some(2048),
                    memory_total_mib: 4096,
                    disk_used_bytes: Some(3 * 1024 * 1024 * 1024),
                }],
            },
        );
        assert_contains_all(&vm_rendered, &["7.4%", "2 GiB/4 GiB", "3.0 GiB"]);
    }

    #[test]
    fn node_version_states_and_inspect_render_update_fields() {
        let base = |id: &str| {
            let mut n = sample_node(id, ProviderKind::Libvirt);
            n.capabilities.remote_update = true;
            n
        };

        let mut outdated = base("kvm-outdated");
        outdated.version = Some("0.3.2".into());
        outdated.target_version = Some("0.4.0".into());
        outdated.version_status = NodeVersionStatus::UpdateAvailable;

        let mut updating = base("kvm-updating");
        updating.target_version = Some("0.4.0".into());
        updating.update_state = Some(NodeUpdateState::Verifying);

        let mut pinned = base("kvm-pinned");
        pinned.version = Some("0.3.2".into());
        pinned.update_policy = NodeUpdateOverride::Pinned;
        pinned.update_hold_reason = Some("soak test".into());

        assert_contains_all(
            &nodes(&[outdated, updating, pinned.clone(), base("kvm-current")]),
            &[
                "0.3.2 -> 0.4.0",
                "0.4.0 (updating)",
                "0.3.2 (pinned)",
                "0.4.0  ",
            ],
        );

        let mut detailed = pinned;
        detailed.update_state = Some(NodeUpdateState::RolledBack);
        detailed.target_version = Some("0.4.0".into());
        detailed.active_update_job_id =
            Some("aaaaaaaa-0000-4000-8000-000000000001".parse().unwrap());
        detailed.last_update_at = Some(OffsetDateTime::UNIX_EPOCH);
        detailed.last_update_error = Some(ApiError {
            code: "update_rolled_back".into(),
            message: "worker failed health check".into(),
            hint: Some("Inspect lab-node doctor".into()),
            field: None,
        });
        assert_contains_all(
            &node_detail(&detailed),
            &[
                "Target triple:      x86_64-unknown-linux-gnu\n",
                "Remote update:      yes\n",
                "Update policy:      pinned\n",
                "Update hold reason: soak test\n",
                "Update state:       rolled back\n",
                "Target version:     0.4.0\n",
                "Active update job:  aaaaaaaa-0000-4000-8000-000000000001\n",
                "Last update:        1970-01-01 00:00Z\n",
                "Last update error:  worker failed health check (Inspect lab-node doctor)\n",
                "remote_update",
            ],
        );
    }

    #[test]
    fn node_updates_renders_empty_and_populated_overviews() {
        let empty_out = node_updates(&NodeUpdateOverview {
            controller_version: "0.4.0".into(),
            policy: NodeUpdatePolicy::default(),
            rollout: None,
            recent_updates: vec![],
            hosted_releases: vec![],
        });
        assert_contains_all(
            &empty_out,
            &[
                "Controller version: 0.4.0\n",
                "Policy mode:        manual\n",
                "Maintenance window: disabled (any time)\n",
                "No controller-hosted releases.\n",
                "No recent node updates.\n",
            ],
        );
        assert!(!empty_out.contains("Rollout:\n"), "{empty_out}");

        let rollout_id: Uuid = "bbbbbbbb-0000-4000-8000-000000000002".parse().unwrap();
        let job_id: Uuid = "cccccccc-0000-4000-8000-000000000003".parse().unwrap();
        let err = ApiError {
            code: "update_rolled_back".into(),
            message: "tart check failed".into(),
            hint: None,
            field: None,
        };
        let pop_out = node_updates(&NodeUpdateOverview {
            controller_version: "0.4.0".into(),
            policy: NodeUpdatePolicy {
                mode: NodeUpdatePolicyMode::Auto,
                drain_mode: NodeUpdateDrainMode::HibernateVms,
                maintenance_window: Some(NodeUpdateMaintenanceWindow {
                    enabled: true,
                    days: vec![0, 6],
                    start_hour_utc: 3,
                    duration_hours: 4,
                }),
                max_concurrent: 2,
                pause_on_failure: true,
                auto_cordon: true,
                drain_timeout_secs: 600,
            },
            rollout: Some(NodeRolloutStatus {
                id: rollout_id,
                state: NodeRolloutState::Paused,
                trigger: NodeRolloutTrigger::Auto,
                target_version: "0.4.0".into(),
                drain_mode: NodeUpdateDrainMode::HibernateVms,
                max_concurrent: 2,
                pause_on_failure: true,
                node_ids: vec!["kvm-1".into(), "mac-1".into(), "kvm-2".into()],
                completed_node_ids: vec!["kvm-1".into()],
                skipped_node_ids: vec!["kvm-2".into()],
                failed_node_id: Some("mac-1".into()),
                pause_reason: Some("node_update_failed".into()),
                last_error: Some(err.clone()),
                created_by: None,
                created_at: OffsetDateTime::UNIX_EPOCH,
                updated_at: OffsetDateTime::UNIX_EPOCH,
                finished_at: None,
            }),
            hosted_releases: vec![NodeReleaseAsset {
                version: "0.4.0".into(),
                target_triple: "aarch64-apple-darwin".into(),
                filename: "lab-node-v0.4.0-aarch64-apple-darwin".into(),
                sha256: "deadbeef00112233445566778899".into(),
                size_bytes: 16 * 1024 * 1024,
                uploaded_at: OffsetDateTime::UNIX_EPOCH,
            }],
            recent_updates: vec![NodeUpdateRecord {
                id: Uuid::nil(),
                node_id: "mac-1".into(),
                rollout_id: Some(rollout_id),
                job_id: Some(job_id),
                trigger: NodeUpdateTrigger::Rollout,
                state: NodeUpdateState::RolledBack,
                from_version: Some("0.3.2".into()),
                to_version: "0.4.0".into(),
                drain_mode: NodeUpdateDrainMode::HibernateVms,
                error: Some(err),
                started_at: OffsetDateTime::UNIX_EPOCH,
                updated_at: OffsetDateTime::UNIX_EPOCH,
                finished_at: Some(OffsetDateTime::UNIX_EPOCH),
            }],
        });
        assert_contains_all(
            &pop_out,
            &[
                "Maintenance window: Sun, Sat 03:00 UTC (4h)\n",
                "Rollout:\n",
                "1/3 completed (1 skipped)\n",
                "Failed node:    mac-1\n",
                "Pause reason:   node_update_failed\n",
                "aarch64-apple-darwin",
                "deadbeef0011",
                "0.3.2 -> 0.4.0",
                "rolled back",
                "cccccccc",
                "tart check failed",
            ],
        );
    }

    #[test]
    fn groups_roles_and_scoped_software_render_cleanly() {
        for (role, want) in [
            (Role::Admin, "admin"),
            (Role::Operator, "operator"),
            (Role::Member, "member"),
            (Role::Viewer, "viewer"),
        ] {
            assert_eq!(label(&role), want);
        }

        assert_eq!(groups(&[]), "No groups yet.\n");
        let gid = Uuid::nil();
        assert_contains_all(
            &groups(&[Group {
                id: gid,
                slug: "qa-team".into(),
                name: "QA Team".into(),
                description: String::new(),
                member_count: 4,
                machine_count: 2,
                quota: Some(GroupQuota {
                    max_vcpus: Some(32),
                    max_memory_mib: Some(65536),
                    max_disk_gib: None,
                    max_running: Some(6),
                }),
                created_at: OffsetDateTime::UNIX_EPOCH,
                updated_at: OffsetDateTime::UNIX_EPOCH,
            }]),
            &["QA Team", "qa-team", "6 running, 32 vCPU, 64 GiB RAM"],
        );

        assert_contains_all(
            &packs(&[SoftwarePackSummary {
                id: gid,
                slug: "my-tool".into(),
                name: "My Tool".into(),
                version: "1.0.0".into(),
                category: "dev".into(),
                description: String::new(),
                source: PackSource::Ui,
                supported_os: vec![OsFamily::Linux],
                requires_profile: false,
                profile_count: 1,
                machine_count: 2,
                scope: ResourceScope::User,
                owner_id: Some(gid),
                owner_name: Some("Alice".into()),
                visibility: ResourceVisibility::Scoped,
                allowed_roles: vec![Role::Member],
                allowed_group_ids: vec![],
                shared_user_ids: vec![],
                can_edit: true,
                required_node_labels: vec!["gpu".into()],
                created_at: OffsetDateTime::UNIX_EPOCH,
                updated_at: OffsetDateTime::UNIX_EPOCH,
            }]),
            &["SCOPE", "VISIBILITY", "user (Alice)", "scoped"],
        );
    }

    #[test]
    fn battery_options_and_state_rendering() {
        let opts = lab_core::BatteryOptions {
            presets: lab_core::battery_presets(),
            limits: lab_core::battery::limits(),
            available: false,
            reason: Some("No KVM nodes online".into()),
        };
        assert_contains_all(
            &battery_options(&opts),
            &[
                "PRESET",
                "HEALTH",
                "CYCLES",
                "healthy_ac",
                "degraded",
                "58%",
                "920",
                "worn_out",
                "missing",
                "Unavailable: No KVM nodes online",
            ],
        );

        let mid = Uuid::nil();
        let degraded = lab_core::BatteryStateResponse::from_config(
            mid,
            lab_core::find_battery_preset("degraded").unwrap().config,
            true,
        );
        assert_contains_all(
            &battery_state("laptop-1", &degraded),
            &[
                "laptop-1: virtual battery enabled (ACPI battery attached)",
                "AC adapter: offline",
                "Battery:    present",
                "State:      discharging",
                "Charge:     65.0% (22620 / 34800 mWh)",
                "Power rate: 14000 mW (14.0 W)",
                "Health:     58.0% (34800 / 60000 mWh full/design)",
                "Cycles:     920",
                "Voltage:    11050 mV (design 11400 mV)",
            ],
        );

        let missing = lab_core::BatteryStateResponse::from_config(
            mid,
            lab_core::find_battery_preset("missing").unwrap().config,
            false,
        );
        assert_contains_all(
            &battery_state("ac-only", &missing),
            &[
                "ac-only: virtual battery enabled (pending start)",
                "AC adapter: online",
                "Battery:    absent",
                "Charge:     not present",
                "0 mV (battery absent; design 11400 mV)",
            ],
        );

        let disabled = lab_core::BatteryStateResponse::from_config(
            mid,
            lab_core::BatteryConfig::disabled(),
            false,
        );
        assert_eq!(
            battery_state("plain-vm", &disabled),
            "plain-vm: virtual battery disabled\n"
        );
    }
}
