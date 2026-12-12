//! Human-friendly text for API objects: aligned tables and key/value blocks.

use std::fmt::Write as _;

use lab_core::{
    CatalogResponse, ConsoleRecording, CreateJoinTokenResponse, HostCapacity, Image, ImageState,
    Job, Machine, MachineLogin, MachinePackDetail, NodeInfo, NodeJoinTokenInfo, PackProfile,
    RunbookScript, Snapshot, SoftwarePack, SoftwarePackSummary, User,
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

/// First 12 Unicode scalar values of a digest string (UTF-8 safe, never slices mid-codepoint).
pub fn short_sha(s: &str) -> String {
    s.chars().take(12).collect()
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

fn or_dash(s: Option<&str>) -> String {
    s.filter(|s| !s.is_empty()).unwrap_or("-").to_owned()
}

pub fn machines(ms: &[Machine]) -> String {
    if ms.is_empty() {
        return "No machines yet. Create one in the portal.\n".into();
    }
    let rows: Vec<Vec<String>> = ms
        .iter()
        .map(|m| {
            vec![
                m.name.clone(),
                label(&m.state),
                m.os_variant.clone(),
                m.resources.vcpus.to_string(),
                mib(m.resources.memory_mib),
                format!("{} GiB", m.resources.disk_gib),
                or_dash(m.ip_address.as_deref()),
                net_short(&m.network_condition),
                short_id(&m.id),
            ]
        })
        .collect();
    table(
        &[
            "NAME", "STATE", "OS", "CPUS", "RAM", "DISK", "IP", "NET", "ID",
        ],
        &rows,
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

/// `labctl net-conditions`: the presets and what this host can do.
pub fn network_options(o: &lab_core::NetworkOptions) -> String {
    let rows: Vec<Vec<String>> = o
        .presets
        .iter()
        .map(|p| vec![p.id.clone(), p.label.clone(), p.summary.clone()])
        .collect();
    let mut out = table(&["PRESET", "NAME", "VALUES"], &rows);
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

pub fn machine(m: &Machine, snaps: &[Snapshot]) -> String {
    let mut out = kv(&[
        ("Name", m.name.clone()),
        ("ID", m.id.to_string()),
        ("State", label(&m.state)),
        ("OS", format!("{} ({})", m.os_variant, label(&m.os))),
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
        (
            "Software",
            if m.packs.is_empty() {
                "none".into()
            } else {
                m.packs
                    .iter()
                    .map(|p| format!("{} ({})", p.pack_slug, label(&p.state)))
                    .collect::<Vec<_>>()
                    .join(", ")
            },
        ),
        ("Created", when(&m.created_at)),
        (
            "Expires",
            m.expires_at.as_ref().map_or_else(|| "never".into(), when),
        ),
        ("Idle stop", idle_stop(m)),
    ]);
    if m.forked_from_machine_name.is_some() || m.forked_from_machine_id.is_some() {
        let src = m
            .forked_from_machine_name
            .clone()
            .or_else(|| m.forked_from_machine_id.map(|id| id.to_string()))
            .unwrap_or_default();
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
            "Archived {} in {} ({}). Bring it back with `labctl restore {}`.",
            when(&a.archived_at),
            a.path,
            bytes(Some(a.size_bytes)),
            m.name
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
        let rows: Vec<Vec<String>> = snaps
            .iter()
            .map(|s| {
                vec![
                    format!("{}{}", s.name, if s.is_current { " *" } else { "" }),
                    when(&s.created_at),
                    or_dash(Some(&s.description)),
                ]
            })
            .collect();
        out.push_str(&table(&["NAME", "CREATED", "DESCRIPTION"], &rows));
    }
    out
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
    if recs.is_empty() {
        return "No recordings yet. Enable recording when opening the console in the portal.\n"
            .into();
    }
    let rows: Vec<Vec<String>> = recs
        .iter()
        .map(|r| {
            vec![
                short_id(&r.id),
                when(&r.started_at),
                duration_short(r.duration_secs),
                bytes(Some(r.size_bytes)),
                label(&r.protocol).to_uppercase(),
                r.started_by.clone(),
                if r.capped {
                    "capped".into()
                } else {
                    "-".into()
                },
            ]
        })
        .collect();
    table(
        &["ID", "STARTED", "DURATION", "SIZE", "PROTO", "BY", "NOTES"],
        &rows,
    )
}

fn progress(j: &Job) -> String {
    match j.progress {
        Some(p) => format!("{:.0}%", (p * 100.0).clamp(0.0, 100.0)),
        None => "-".into(),
    }
}

/// What a job is doing, or why it failed.
pub fn job_message(j: &Job) -> String {
    match &j.error {
        Some(e) => match &e.hint {
            Some(h) => format!("{} ({h})", e.message),
            None => e.message.clone(),
        },
        None => j.message.clone(),
    }
}

pub fn jobs(js: &[Job]) -> String {
    if js.is_empty() {
        return "No jobs.\n".into();
    }
    let rows: Vec<Vec<String>> = js
        .iter()
        .map(|j| {
            vec![
                short_id(&j.id),
                label(&j.kind),
                label(&j.state),
                progress(j),
                when(&j.updated_at),
                job_message(j),
            ]
        })
        .collect();
    table(
        &["ID", "KIND", "STATE", "PROGRESS", "UPDATED", "MESSAGE"],
        &rows,
    )
}

pub fn user(u: &User) -> String {
    kv(&[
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
    ])
}

pub fn capacity(c: &HostCapacity) -> String {
    let usable = c.memory_available_mib.saturating_sub(c.memory_reserved_mib);
    let pairs = vec![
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
    ];
    let mut out = kv(&pairs);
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

/// Compute nodes (`labctl nodes`, `labctl node list`, and the `Nodes:` section of `labctl capacity`).
pub fn nodes(ns: &[NodeInfo]) -> String {
    if ns.is_empty() {
        return "No compute nodes registered.\n".into();
    }
    let rows: Vec<Vec<String>> = ns
        .iter()
        .map(|n| {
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
                vms,
                ram,
                disk,
                n.last_seen_at.as_ref().map_or_else(|| "-".into(), when),
            ]
        })
        .collect();
    table(
        &[
            "NAME",
            "ID",
            "PROVIDER",
            "STATUS",
            "VMS",
            "RAM",
            "DISK",
            "LAST SEEN",
        ],
        &rows,
    )
}

/// Detailed view of a single compute node (`labctl node inspect`).
pub fn node_detail(n: &NodeInfo) -> String {
    let oses = if n.supported_os.is_empty() {
        "-".into()
    } else {
        n.supported_os
            .iter()
            .map(label)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let labels = if n.labels.is_empty() {
        "-".into()
    } else {
        n.labels.join(", ")
    };
    let version = match &n.version {
        Some(v) => format!("{v} ({})", label(&n.version_status)),
        None => format!("- ({})", label(&n.version_status)),
    };
    let mut caps = Vec::new();
    let c = &n.capabilities;
    for (flag, name) in [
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
    ] {
        if flag {
            caps.push(name);
        }
    }
    let mut pairs = vec![
        ("Name", n.name.clone()),
        ("ID", n.id.clone()),
        ("Provider", label(&n.provider)),
        ("Arch", or_dash(non_empty(&n.arch))),
        ("Supported OS", oses),
        ("Status", label(&n.status)),
        ("Draining", if n.draining { "yes" } else { "no" }.into()),
        (
            "Schedulable",
            if n.schedulable { "yes" } else { "no" }.into(),
        ),
        ("RAM reserve", mib(n.memory_reserve_mib)),
        (
            "Max VMs",
            n.max_vms
                .map_or_else(|| "unlimited".into(), |v| v.to_string()),
        ),
        ("Labels", labels),
        ("Version", version),
        (
            "Capabilities",
            if caps.is_empty() {
                "none".into()
            } else {
                caps.join(", ")
            },
        ),
        (
            "Last seen",
            n.last_seen_at.as_ref().map_or_else(|| "-".into(), when),
        ),
    ];
    if let Some(cap) = &n.capacity {
        let usable = cap
            .memory_available_mib
            .saturating_sub(cap.memory_reserved_mib.max(n.memory_reserve_mib));
        pairs.push(("Hostname", cap.hostname.clone()));
        pairs.push(("CPU threads", cap.cpu_threads.to_string()));
        pairs.push((
            "RAM",
            format!("{} usable of {}", mib(usable), mib(cap.memory_total_mib)),
        ));
        pairs.push((
            "Disk",
            format!(
                "{} GiB free of {} GiB",
                cap.disk_free_gib, cap.disk_total_gib
            ),
        ));
        pairs.push(("Running VMs", cap.running_vms.to_string()));
        if !cap.cached_images.is_empty() {
            pairs.push(("Cached images", cap.cached_images.join(", ")));
        }
    }
    kv(&pairs)
}

/// Output of `labctl node token create`.
pub fn join_token_created(resp: &CreateJoinTokenResponse, base_url: &str) -> String {
    let mut out = kv(&[
        ("Token ID", resp.token.id.to_string()),
        ("Prefix", resp.token.token_prefix.clone()),
        (
            "Suggested name",
            or_dash(resp.token.suggested_name.as_deref()),
        ),
        (
            "Provider",
            resp.token
                .expected_provider
                .as_ref()
                .map_or_else(|| "any".into(), label),
        ),
        ("Expires", when(&resp.token.expires_at)),
        ("Secret", resp.secret.clone()),
    ]);
    let _ = writeln!(
        out,
        "\nRun on the worker host (secret shown once):\n  lab-node join {base_url} --token {}",
        resp.secret
    );
    out
}

/// Table output for `labctl node token list`.
pub fn join_tokens(tokens: &[NodeJoinTokenInfo]) -> String {
    if tokens.is_empty() {
        return "No join tokens. Mint one with `labctl node token create`.\n".into();
    }
    let now = OffsetDateTime::now_utc();
    let rows: Vec<Vec<String>> = tokens
        .iter()
        .map(|t| {
            let state = if t.used_at.is_some() {
                match &t.used_by_node_id {
                    Some(n) => format!("used ({n})"),
                    None => "used".into(),
                }
            } else if t.expires_at <= now {
                "expired".into()
            } else {
                "active".into()
            };
            vec![
                t.id.to_string(),
                t.token_prefix.clone(),
                or_dash(t.suggested_name.as_deref()),
                t.expected_provider
                    .as_ref()
                    .map_or_else(|| "any".into(), label),
                state,
                when(&t.expires_at),
            ]
        })
        .collect();
    table(
        &["ID", "PREFIX", "NAME", "PROVIDER", "STATE", "EXPIRES"],
        &rows,
    )
}

fn gb(b: u64) -> String {
    format!("{:.1} GB", b as f64 / 1e9)
}

/// The storage locations (`Storage:` part of `labctl capacity`).
pub fn storage(locs: &[lab_core::StorageLocation]) -> String {
    let rows: Vec<Vec<String>> = locs
        .iter()
        .map(|l| {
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
        })
        .collect();
    let mut out = table(&["LOCATION", "PATH", "SPACE", "DISK"], &rows);
    for l in locs.iter().filter(|l| !l.available) {
        let _ = writeln!(
            out,
            "  {}: {}\n    Fix: {}",
            label(&l.kind),
            l.reason.as_deref().unwrap_or("unavailable"),
            l.hint.as_deref().unwrap_or("run `labctl doctor`")
        );
    }
    out
}

pub fn catalog(c: &CatalogResponse) -> String {
    let rows: Vec<Vec<String>> =
        c.os.iter()
            .map(|o| {
                vec![
                    o.id.clone(),
                    o.name.clone(),
                    if o.available { "yes" } else { "no" }.into(),
                    format!("~{} min", o.minutes),
                    o.reason.clone().unwrap_or_default(),
                ]
            })
            .collect();
    let mut out = table(&["ID", "NAME", "AVAILABLE", "READY IN", "WHY NOT"], &rows);
    out.push_str("\nSizes:\n");
    let rows: Vec<Vec<String>> = c
        .presets
        .iter()
        .map(|p| {
            vec![
                label(&p.id),
                label(&p.os),
                p.vcpus.to_string(),
                mib(p.memory_mib),
                format!("{} GiB", p.disk_gib),
            ]
        })
        .collect();
    out.push_str(&table(&["SIZE", "OS", "VCPUS", "MEMORY", "DISK"], &rows));
    out
}

pub fn bytes(n: Option<u64>) -> String {
    match n {
        Some(b) if b >= 1_000_000_000 => format!("{:.1} GB", b as f64 / 1e9),
        Some(b) => format!("{:.0} MB", b as f64 / 1e6),
        None => "-".into(),
    }
}

pub fn image_backups(bs: &[lab_core::ImageBackup]) -> String {
    if bs.is_empty() {
        return "No golden-image backups yet. Make one with `labctl image backup <image>`.\n"
            .into();
    }
    let rows: Vec<Vec<String>> = bs
        .iter()
        .map(|b| {
            vec![
                b.name.clone(),
                b.catalog_id.clone(),
                bytes(Some(b.size_bytes)),
                when(&b.created_at),
                b.path.clone(),
            ]
        })
        .collect();
    table(&["IMAGE", "CATALOG", "SIZE", "BACKED UP", "PATH"], &rows)
}

pub fn images(is: &[Image]) -> String {
    if is.is_empty() {
        return "No images yet. See `labctl catalog`, then `labctl image add|download|build`.\n"
            .into();
    }
    let rows: Vec<Vec<String>> = is
        .iter()
        .map(|i| {
            let note = match (&i.error, i.state) {
                (Some(e), _) => e.clone(),
                (None, ImageState::Pending) => match i.job_id {
                    Some(j) => format!("in progress (job {})", short_id(&j)),
                    None => "in progress".into(),
                },
                _ => match &i.custom {
                    Some(c) => format!(
                        "\"{}\" by {} from {}",
                        i.name, c.created_by_login, c.source_machine_name
                    ),
                    None => i.path.clone(),
                },
            };
            vec![
                short_id(&i.id),
                i.catalog_id.clone(),
                if i.custom.is_some() {
                    "custom".to_owned()
                } else {
                    label(&i.kind)
                },
                label(&i.state),
                bytes(i.size_bytes),
                i.used_by.to_string(),
                note,
            ]
        })
        .collect();
    table(
        &[
            "ID",
            "CATALOG",
            "KIND",
            "STATE",
            "SIZE",
            "USED BY",
            "PATH / NOTE",
        ],
        &rows,
    )
}

fn os_list_from_pack(m: &lab_core::PackManifest) -> Vec<lab_core::OsFamily> {
    [
        lab_core::OsFamily::Windows,
        lab_core::OsFamily::Linux,
        lab_core::OsFamily::MacOs,
    ]
    .into_iter()
    .filter(|os| m.os.get(*os).is_some())
    .collect()
}

fn os_list_from_runbook(m: &lab_core::RunbookManifest) -> Vec<lab_core::OsFamily> {
    [
        lab_core::OsFamily::Windows,
        lab_core::OsFamily::Linux,
        lab_core::OsFamily::MacOs,
    ]
    .into_iter()
    .filter(|os| m.os.get(*os).is_some())
    .collect()
}

fn non_empty(s: &str) -> Option<&str> {
    (!s.trim().is_empty()).then_some(s)
}

/// `labctl pack list`.
pub fn packs(ps: &[SoftwarePackSummary]) -> String {
    if ps.is_empty() {
        return "No software packs yet. An admin imports or creates one on the Software Packs page.\n"
            .into();
    }
    let rows: Vec<Vec<String>> = ps
        .iter()
        .map(|p| {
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
                or_dash(non_empty(&p.category)),
                oses,
                label(&p.source),
                p.profile_count.to_string(),
                p.machine_count.to_string(),
            ]
        })
        .collect();
    table(
        &[
            "ID", "SLUG", "NAME", "CATEGORY", "OS", "SOURCE", "PROFILES", "MACHINES",
        ],
        &rows,
    )
}

/// `labctl pack inspect`.
pub fn pack_detail(p: &SoftwarePack) -> String {
    let oses = os_list_from_pack(&p.manifest)
        .into_iter()
        .map(|o| label(&o))
        .collect::<Vec<_>>()
        .join(", ");
    let actions = p
        .manifest
        .actions
        .iter()
        .map(|a| a.slug.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    kv(&[
        ("ID", p.id.to_string()),
        ("Slug", p.slug.clone()),
        ("Name", p.name.clone()),
        ("Version", or_dash(non_empty(&p.version))),
        ("Category", or_dash(non_empty(&p.category))),
        ("Source", label(&p.source)),
        ("OS", if oses.is_empty() { "-".into() } else { oses }),
        (
            "Actions",
            if actions.is_empty() {
                "-".into()
            } else {
                actions
            },
        ),
        ("Profiles", p.profile_count.to_string()),
        ("Machines", p.machine_count.to_string()),
        ("Description", or_dash(non_empty(&p.description))),
    ])
}

/// `labctl pack-profile list`.
pub fn pack_profiles(ps: &[PackProfile]) -> String {
    if ps.is_empty() {
        return "No pack profiles yet. An admin creates one on the Software Packs page.\n".into();
    }
    let rows: Vec<Vec<String>> = ps
        .iter()
        .map(|p| {
            vec![
                short_id(&p.id),
                p.name.clone(),
                p.pack_slug.clone(),
                p.secret_keys_set.len().to_string(),
                p.machine_count.to_string(),
            ]
        })
        .collect();
    table(&["ID", "NAME", "PACK", "SECRETS", "MACHINES"], &rows)
}

/// `labctl pack-profile inspect`.
pub fn pack_profile_detail(p: &PackProfile) -> String {
    let secrets = if p.secret_keys_set.is_empty() {
        "none".into()
    } else {
        p.secret_keys_set.join(", ")
    };
    let mut out = kv(&[
        ("ID", p.id.to_string()),
        ("Name", p.name.clone()),
        (
            "Pack",
            format!("{} ({})", p.pack_slug, short_id(&p.pack_id)),
        ),
        ("Secrets set", secrets),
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
    if ps.is_empty() {
        return format!("No software packs tracked on {}.\n", m.name);
    }
    let rows: Vec<Vec<String>> = ps
        .iter()
        .map(|p| {
            vec![
                p.pack_slug.clone(),
                p.pack_name.clone(),
                or_dash(p.profile_name.as_deref()),
                label(&p.state),
                or_dash(p.version.as_deref()),
                p.checked_at.as_ref().map_or_else(|| "never".into(), when),
            ]
        })
        .collect();
    table(
        &["SLUG", "PACK", "PROFILE", "STATE", "VERSION", "CHECKED"],
        &rows,
    )
}

/// `labctl software check` / post-install summary.
pub fn machine_pack_detail(m: &Machine, p: &MachinePackDetail) -> String {
    let mut pairs = vec![
        ("Machine", m.name.clone()),
        ("Pack", format!("{} ({})", p.pack_name, p.pack_slug)),
        ("State", label(&p.state)),
        ("Healthy", if p.healthy { "yes" } else { "no" }.into()),
        ("Version", or_dash(p.version.as_deref())),
        ("Profile", or_dash(p.profile_name.as_deref())),
        ("Mode", label(&p.mode)),
        (
            "Deferred start",
            if p.deferred_start { "yes" } else { "no" }.into(),
        ),
        (
            "Checked",
            p.checked_at.as_ref().map_or_else(|| "never".into(), when),
        ),
    ];
    if let Some(msg) = &p.summary {
        pairs.push(("Summary", msg.clone()));
    }
    if let Some(l) = &p.logs {
        pairs.push((
            "Logs",
            format!(
                "{} ({} bytes, {})",
                l.download_url,
                l.size_bytes,
                when(&l.collected_at)
            ),
        ));
    }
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
    if rbs.is_empty() {
        return "No runbooks yet. An admin creates or imports one on the Runbooks page.\n".into();
    }
    let rows: Vec<Vec<String>> = rbs
        .iter()
        .map(|r| {
            let oses = os_list_from_runbook(&r.manifest)
                .into_iter()
                .map(|o| label(&o))
                .collect::<Vec<_>>()
                .join(",");
            vec![
                short_id(&r.id),
                r.slug.clone(),
                r.name.clone(),
                or_dash(non_empty(&r.category)),
                oses,
                label(&r.source),
            ]
        })
        .collect();
    table(&["ID", "SLUG", "NAME", "CATEGORY", "OS", "SOURCE"], &rows)
}

pub fn login(m: &Machine, l: &MachineLogin) -> String {
    let mut out = kv(&[
        ("Machine", m.name.clone()),
        ("Host name", l.hostname.clone()),
        ("User", l.username.clone()),
        ("Password", l.password.clone()),
    ]);
    if let Some(ip) = &m.ip_address {
        let _ = writeln!(out, "Address:   {ip}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tests::machine as m;
    use lab_core::{ApiError, JobKind, JobState, MachineState, Quota, Role};
    use uuid::Uuid;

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
NAME   STATE    OS                    CPUS  RAM    DISK    IP              NET      ID
web-1  running  ubuntu-24.04-desktop  2     2 GiB  24 GiB  192.168.122.15  -        3f2a1b4c
win11  stopped  win11-24h2            2     8 GiB  80 GiB  -               offline  9c0d2e11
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
        assert!(text.contains("Size:       2 vCPUs, 2 GiB RAM, 24 GiB disk\n"));
        assert!(text.contains("Backend:    libvirt tl-web-1\n"));
        assert!(text.contains("Notes:\n  for the demo\n"));
        assert!(text.ends_with("Snapshots:\nNAME     CREATED            DESCRIPTION\nclean *  1970-01-01 00:00Z  -\n"), "{text}");
        assert!(machine(&x, &[]).ends_with("No snapshots.\n"));
    }

    fn job(state: JobState, error: Option<ApiError>) -> Job {
        Job {
            id: "1a2b3c4d-0000-4000-8000-000000000000".parse().unwrap(),
            kind: JobKind::CreateMachine,
            state,
            machine_id: None,
            user_id: Uuid::nil(),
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
        let c = HostCapacity {
            hostname: "labhost".into(),
            memory_total_mib: 65536,
            memory_available_mib: 40960,
            memory_reserved_mib: 16384,
            disk_total_gib: 228,
            disk_free_gib: 155,
            cpu_threads: 48,
            storage: vec![],
            nodes: vec![],
        };
        let text = capacity(&c);
        assert!(text.starts_with("Memory:      40 GiB available of 64 GiB (16 GiB kept back for other services, so 24 GiB for new machines)\n"), "{text}");
        assert!(text.contains("CPU threads: 48\n"));
        assert!(!text.contains("Nodes:\n"), "{text}");
    }

    #[test]
    fn nodes_table_and_capacity_with_nodes() {
        use lab_core::{
            NodeCapabilities, NodeCapacity, NodeStatus, NodeVersionStatus, OsFamily, ProviderKind,
        };

        assert_eq!(nodes(&[]), "No compute nodes registered.\n");

        let online = NodeInfo {
            id: "mac-node".into(),
            name: "MacBook Pro".into(),
            provider: ProviderKind::Tart,
            arch: "aarch64".into(),
            supported_os: vec![OsFamily::MacOs],
            status: NodeStatus::Online,
            draining: false,
            schedulable: true,
            memory_reserve_mib: 16_384,
            max_vms: Some(2),
            labels: vec!["apple-silicon".into()],
            capabilities: NodeCapabilities::default(),
            version: Some("0.1.0".into()),
            version_status: NodeVersionStatus::UpToDate,
            last_seen_at: Some(OffsetDateTime::UNIX_EPOCH),
            capacity: Some(NodeCapacity {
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
            }),
        };
        let offline = NodeInfo {
            id: "mac-mini".into(),
            name: "Mac mini".into(),
            provider: ProviderKind::Tart,
            arch: "aarch64".into(),
            supported_os: vec![OsFamily::MacOs],
            status: NodeStatus::Offline,
            draining: false,
            schedulable: true,
            memory_reserve_mib: 8_192,
            max_vms: None,
            labels: vec![],
            capabilities: NodeCapabilities::default(),
            version: None,
            version_status: NodeVersionStatus::UpToDate,
            last_seen_at: None,
            capacity: None,
        };

        let table_out = nodes(&[online.clone(), offline]);
        assert!(
            table_out.starts_with("NAME         ID        PROVIDER  STATUS   VMS  RAM"),
            "{table_out}"
        );
        assert!(
            table_out.contains("MacBook Pro  mac-node  tart      online   1/2  20 GiB free of 48 GiB  420 GiB free of 1000 GiB  1970-01-01 00:00Z\n"),
            "{table_out}"
        );
        assert!(
            table_out.contains("Mac mini     mac-mini  tart      offline  -    -                      -                         -\n"),
            "{table_out}"
        );

        let c = HostCapacity {
            hostname: "labhost".into(),
            memory_total_mib: 65536,
            memory_available_mib: 40960,
            memory_reserved_mib: 16384,
            disk_total_gib: 228,
            disk_free_gib: 155,
            cpu_threads: 48,
            storage: vec![],
            nodes: vec![online],
        };
        let cap_out = capacity(&c);
        assert!(cap_out.contains("\nNodes:\nNAME"), "{cap_out}");
        assert!(cap_out.contains("MacBook Pro"), "{cap_out}");
    }

    #[test]
    fn labels() {
        assert_eq!(label(&MachineState::Running), "running");
        assert_eq!(label(&JobKind::InstallPack), "install pack");
        assert_eq!(mib(1536), "1.5 GiB");
        assert_eq!(mib(512), "512 MiB");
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
        let out = table(&["H1", "H2"], &rows);
        assert!(out.contains("H1     H2"));
        assert!(out.contains("short\n"));
        assert!(out.contains("alpha  beta  extra-col-wider-than-nothing  col4\n"));
    }

    #[test]
    fn short_sha_handles_multibyte_utf8_without_panicking() {
        assert_eq!(short_sha("0123456789abcdef"), "0123456789ab");
        assert_eq!(short_sha("abc"), "abc");
        // 3-byte UTF-8 characters straddling byte index 12 must not panic.
        let non_ascii = "日本語テスト文字列あいうえおかき";
        assert_eq!(short_sha(non_ascii).chars().count(), 12);
        assert_eq!(short_sha(non_ascii), "日本語テスト文字列あいう");
    }
}
