//! Pure domain parsing and resource-resolution helpers shared by `labctl` and `lab-mcp`.

use lab_core::{
    CatalogOs, CatalogResponse, Image, Job, JobState, Machine, NetShaping, NetworkCondition,
    NetworkMode, OsFamily, PackProfile, ResizeMachineRequest, Resources, RunbookScript, SizePreset,
    SoftwarePackSummary,
};
use uuid::Uuid;

use crate::error::{ClientError, ClientResult};

/// Desired resource changes for [`resolve_resize_request`].
#[derive(Debug, Clone, Copy, Default)]
pub struct ResizeSpec {
    pub size: Option<SizePreset>,
    pub vcpus: Option<u32>,
    pub memory_mib: Option<u64>,
    pub disk_gib: Option<u64>,
    pub restart: bool,
}

/// Parse a CLI size preset name (`"small"`, `"medium"`, or `"large"`).
pub fn parse_size_preset(s: &str) -> ClientResult<SizePreset> {
    match s {
        "small" => Ok(SizePreset::Small),
        "medium" => Ok(SizePreset::Medium),
        "large" => Ok(SizePreset::Large),
        other => Err(ClientError::local(
            format!("unknown size preset \"{other}\""),
            Some("Use small, medium, or large."),
        )),
    }
}

/// Resolve a size preset plus optional per-field overrides into a [`ResizeMachineRequest`] and
/// the resulting target [`Resources`] for `machine`.
///
/// When a preset is selected, its disk size is floored at `machine.resources.disk_gib` so presets
/// work smoothly on machines whose disk has already been grown. Explicit `vcpus`, `memory_mib`,
/// or `disk_gib` overrides always win over the preset.
pub fn resolve_resize_request(
    machine: &Machine,
    catalog: Option<&CatalogResponse>,
    spec: ResizeSpec,
) -> ClientResult<(ResizeMachineRequest, Resources)> {
    if spec.size == Some(SizePreset::Custom) {
        return Err(ClientError::local(
            "size must be small, medium, or large",
            Some("Omit size to change individual vCPU, memory, or disk values."),
        ));
    }
    if spec.size.is_none()
        && spec.vcpus.is_none()
        && spec.memory_mib.is_none()
        && spec.disk_gib.is_none()
    {
        return Err(ClientError::local(
            "say what to change: --size, --cpus, --memory-gib, or --disk-gib",
            Some("Example: `labctl resize <machine> --size medium --wait`."),
        ));
    }

    let preset_res = match spec.size {
        Some(preset) => {
            let preset_os = match machine.os {
                OsFamily::Windows => OsFamily::Windows,
                _ => OsFamily::Linux,
            };
            let res = catalog
                .and_then(|c| {
                    c.presets
                        .iter()
                        .find(|p| p.id == preset && p.os == preset_os)
                        .map(|p| Resources {
                            vcpus: p.vcpus,
                            memory_mib: p.memory_mib,
                            disk_gib: p.disk_gib,
                        })
                })
                .or_else(|| Resources::preset(&preset, &machine.os))
                .ok_or_else(|| {
                    ClientError::local(
                        "size must be small, medium, or large",
                        Some("Omit size to change individual vCPU, memory, or disk values."),
                    )
                })?;
            Some(res)
        }
        None => None,
    };

    let req = ResizeMachineRequest {
        vcpus: spec.vcpus.or(preset_res.as_ref().map(|p| p.vcpus)),
        memory_mib: spec
            .memory_mib
            .or(preset_res.as_ref().map(|p| p.memory_mib)),
        disk_gib: spec.disk_gib.or(preset_res
            .as_ref()
            .map(|p| p.disk_gib.max(machine.resources.disk_gib))),
        restart: spec.restart,
    };
    let target = Resources {
        vcpus: req.vcpus.unwrap_or(machine.resources.vcpus),
        memory_mib: req.memory_mib.unwrap_or(machine.resources.memory_mib),
        disk_gib: req.disk_gib.unwrap_or(machine.resources.disk_gib),
    };
    Ok((req, target))
}

/// Pick the smallest standard size preset (`Small`, `Medium`, `Large`) that satisfies `entry`'s
/// catalog minimums (`min`). Falls back to `Small` when `min` is unset, or `Large` if even
/// `Large` falls short.
pub fn default_size_for(catalog: &CatalogResponse, entry: &CatalogOs) -> SizePreset {
    let Some(min) = entry.min.as_ref() else {
        return SizePreset::Small;
    };
    let preset_os = match entry.os {
        OsFamily::Windows => OsFamily::Windows,
        _ => OsFamily::Linux,
    };
    for size in [SizePreset::Small, SizePreset::Medium, SizePreset::Large] {
        let resources = catalog
            .presets
            .iter()
            .find(|p| p.id == size && p.os == preset_os)
            .map(|p| Resources {
                vcpus: p.vcpus,
                memory_mib: p.memory_mib,
                disk_gib: p.disk_gib,
            })
            .or_else(|| Resources::preset(&size, &entry.os));
        if let Some(r) = resources
            && r.vcpus >= min.vcpus
            && r.memory_mib >= min.memory_mib
            && r.disk_gib >= min.disk_gib
        {
            return size;
        }
    }
    SizePreset::Large
}

/// Parse a CLI/MCP network condition (`normal`, `offline`, `isolated`, `slow`, or a preset id)
/// and validate that `group` and custom shaping fields match the selected mode.
pub fn parse_condition(
    word: &str,
    group: Option<String>,
    shaping: Option<NetShaping>,
) -> ClientResult<NetworkCondition> {
    let w = word.trim().to_ascii_lowercase().replace('-', "_");
    let mut c = match w.as_str() {
        "normal" => NetworkCondition::of(NetworkMode::Normal),
        "offline" => NetworkCondition::of(NetworkMode::Offline),
        "isolated" => NetworkCondition::of(NetworkMode::Isolated),
        "slow" | "custom" => NetworkCondition::of(NetworkMode::Slow),
        id => NetworkCondition {
            preset: Some(id.to_owned()),
            ..NetworkCondition::of(NetworkMode::Slow)
        },
    };
    if group.is_some() && c.mode != NetworkMode::Isolated {
        return Err(ClientError::local(
            "--group only goes with isolated",
            Some("Use `labctl net MACHINE isolated --group NAME`."),
        ));
    }
    if shaping.is_some() && c.mode != NetworkMode::Slow {
        return Err(ClientError::local(
            "--delay, --jitter, --loss and --rate only go with slow",
            Some("Use `labctl net MACHINE slow --delay 200 --loss 2`."),
        ));
    }
    c.group = group;
    if c.mode == NetworkMode::Slow && c.preset.is_none() {
        c.shaping = Some(shaping.ok_or_else(|| {
            ClientError::local(
                "slow needs a preset or custom values",
                Some("Name a preset (`labctl net-conditions`), or add --delay, --loss or --rate."),
            )
        })?);
    } else if shaping.is_some() {
        return Err(ClientError::local(
            "a preset has its own values",
            Some("Use `slow --delay ...` for custom values."),
        ));
    }
    Ok(c)
}

/// Resolve a [`SoftwarePackSummary`] by exact slug, case-insensitive name, UUID, or unique UUID prefix.
pub fn resolve_pack<'a>(
    packs: &'a [SoftwarePackSummary],
    query: &str,
) -> ClientResult<&'a SoftwarePackSummary> {
    if let Ok(id) = query.parse::<Uuid>()
        && let Some(p) = packs.iter().find(|p| p.id == id)
    {
        return Ok(p);
    }
    let ql = query.trim().to_lowercase();
    if ql.is_empty() {
        return Err(ClientError::local(
            format!("no software pack matching \"{query}\""),
            Some("See `labctl pack list`."),
        ));
    }
    if let Some(p) = packs.iter().find(|p| p.slug.to_lowercase() == ql) {
        return Ok(p);
    }
    let by_name: Vec<_> = packs
        .iter()
        .filter(|p| p.name.to_lowercase() == ql)
        .collect();
    match by_name.as_slice() {
        [one] => return Ok(one),
        [_, ..] => {
            return Err(ClientError::local(
                format!("\"{query}\" matches more than one software pack"),
                Some("Use the pack slug or UUID instead."),
            ));
        }
        [] => {}
    }
    let by_id: Vec<_> = packs
        .iter()
        .filter(|p| p.id.to_string().starts_with(&ql))
        .collect();
    match by_id.as_slice() {
        [one] => Ok(one),
        [] => Err(ClientError::local(
            format!("no software pack matching \"{query}\""),
            Some("See `labctl pack list`."),
        )),
        _ => Err(ClientError::local(
            format!("\"{query}\" matches more than one software pack"),
            Some("Use the exact slug or more of the UUID."),
        )),
    }
}

/// Resolve a [`PackProfile`] by exact UUID, unique case-insensitive name, or unique UUID prefix.
///
/// When `query` is `None`, succeeds if exactly one profile exists.
pub fn resolve_pack_profile<'a>(
    ps: &'a [PackProfile],
    query: Option<&str>,
) -> ClientResult<&'a PackProfile> {
    let Some(q) = query else {
        return match ps {
            [one] => Ok(one),
            [] => Err(ClientError::local(
                "there are no profiles for this pack yet",
                Some("An admin creates one on the Software Packs page."),
            )),
            _ => Err(ClientError::local(
                "there's more than one profile for this pack",
                Some("Pick one with --profile NAME (see `labctl pack-profile list`)."),
            )),
        };
    };
    let trimmed = q.trim();
    if trimmed.is_empty() {
        return Err(ClientError::local(
            format!("no pack profile called \"{q}\""),
            Some("See `labctl pack-profile list`."),
        ));
    }
    if let Ok(id) = trimmed.parse::<Uuid>()
        && let Some(p) = ps.iter().find(|p| p.id == id)
    {
        return Ok(p);
    }
    let ql = trimmed.to_lowercase();
    let by_name: Vec<_> = ps.iter().filter(|p| p.name.to_lowercase() == ql).collect();
    match by_name.as_slice() {
        [one] => return Ok(one),
        [_, ..] => {
            return Err(ClientError::local(
                format!("\"{q}\" matches more than one profile"),
                Some("Use the profile UUID instead (see `labctl pack-profile list`)."),
            ));
        }
        [] => {}
    }
    let found: Vec<_> = ps
        .iter()
        .filter(|p| p.id.to_string().starts_with(&ql))
        .collect();
    match found.as_slice() {
        [one] => Ok(one),
        [] => Err(ClientError::local(
            format!("no pack profile called \"{q}\""),
            Some("See `labctl pack-profile list`."),
        )),
        _ => Err(ClientError::local(
            format!("\"{q}\" matches more than one profile"),
            Some("Type more of the id, or use the name."),
        )),
    }
}

/// Resolve a [`RunbookScript`] by exact slug, case-insensitive name, UUID, or unique UUID prefix.
pub fn resolve_runbook<'a>(
    runbooks: &'a [RunbookScript],
    query: &str,
) -> ClientResult<&'a RunbookScript> {
    if let Ok(id) = query.parse::<Uuid>()
        && let Some(r) = runbooks.iter().find(|r| r.id == id)
    {
        return Ok(r);
    }
    let ql = query.trim().to_lowercase();
    if ql.is_empty() {
        return Err(ClientError::local(
            format!("no runbook matching \"{query}\""),
            Some("See `labctl runbook list`."),
        ));
    }
    if let Some(r) = runbooks.iter().find(|r| r.slug.to_lowercase() == ql) {
        return Ok(r);
    }
    let by_name: Vec<_> = runbooks
        .iter()
        .filter(|r| r.name.to_lowercase() == ql)
        .collect();
    match by_name.as_slice() {
        [one] => return Ok(one),
        [_, ..] => {
            return Err(ClientError::local(
                format!("\"{query}\" matches more than one runbook"),
                Some("Use the runbook slug or UUID instead."),
            ));
        }
        [] => {}
    }
    let by_id: Vec<_> = runbooks
        .iter()
        .filter(|r| r.id.to_string().starts_with(&ql))
        .collect();
    match by_id.as_slice() {
        [one] => Ok(one),
        [] => Err(ClientError::local(
            format!("no runbook matching \"{query}\""),
            Some("See `labctl runbook list`."),
        )),
        _ => Err(ClientError::local(
            format!("\"{query}\" matches more than one runbook"),
            Some("Use the exact slug or more of the UUID."),
        )),
    }
}

/// Returns `true` when `job` has reached a terminal state.
pub fn is_finished(job: &Job) -> bool {
    matches!(
        job.state,
        JobState::Succeeded | JobState::Failed | JobState::Cancelled
    )
}

/// Lowercase label for a [`JobState`].
pub const fn job_state_label(state: JobState) -> &'static str {
    match state {
        JobState::Queued => "queued",
        JobState::Running => "running",
        JobState::Succeeded => "succeeded",
        JobState::Failed => "failed",
        JobState::Cancelled => "cancelled",
    }
}

/// RFC 3986 unreserved characters left unencoded in a path segment.
const SEGMENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Percent-encode a single URL path segment.
pub fn encode_segment(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, SEGMENT).to_string()
}

/// Resolve an [`Image`] by exact id, exact or case-insensitive name, or unique id prefix.
pub fn resolve_image<'a>(images: &'a [Image], query: &str) -> ClientResult<&'a Image> {
    if let Ok(id) = query.parse::<Uuid>()
        && let Some(img) = images.iter().find(|i| i.id == id)
    {
        return Ok(img);
    }
    let by_name: Vec<&Image> = images.iter().filter(|i| i.name == query).collect();
    match by_name.len() {
        1 => return Ok(by_name[0]),
        n if n > 1 => {
            let ids: Vec<String> = by_name.iter().map(|i| i.id.to_string()).collect();
            return Err(ClientError::local(
                format!("{n} images are called '{query}'"),
                Some(&format!("Use the id instead: {}", ids.join(", "))),
            ));
        }
        _ => {}
    }
    let q_lower = query.to_lowercase();
    let by_ci_name: Vec<&Image> = images
        .iter()
        .filter(|i| i.name.to_lowercase() == q_lower)
        .collect();
    match by_ci_name.len() {
        1 => return Ok(by_ci_name[0]),
        n if n > 1 => {
            let ids: Vec<String> = by_ci_name.iter().map(|i| i.id.to_string()).collect();
            return Err(ClientError::local(
                format!("{n} images match the name '{query}'"),
                Some(&format!("Use the id instead: {}", ids.join(", "))),
            ));
        }
        _ => {}
    }
    let q_hex = query.to_ascii_lowercase();
    if !q_hex.is_empty() && q_hex.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        let by_id: Vec<&Image> = images
            .iter()
            .filter(|i| i.id.to_string().starts_with(&q_hex))
            .collect();
        match by_id.len() {
            1 => return Ok(by_id[0]),
            n if n > 1 => {
                return Err(ClientError::local(
                    format!("'{query}' matches {n} image ids"),
                    Some("Type more of the id."),
                ));
            }
            _ => {}
        }
    }
    Err(ClientError::local(
        format!("There's no image called '{query}'"),
        Some("Run `labctl images` to list names and ids."),
    ))
}

/// Resolve a [`Machine`] by exact name or unique id prefix (at least 4 hex characters).
pub fn resolve_machine<'a>(machines: &'a [Machine], query: &str) -> ClientResult<&'a Machine> {
    let by_name: Vec<&Machine> = machines.iter().filter(|m| m.name == query).collect();
    match by_name.len() {
        1 => return Ok(by_name[0]),
        n if n > 1 => {
            let ids: Vec<String> = by_name.iter().map(|m| m.id.to_string()).collect();
            return Err(ClientError::local(
                format!("{n} machines are called '{query}'"),
                Some(&format!("Use the id instead: {}", ids.join(", "))),
            ));
        }
        _ => {}
    }
    let q = query.to_ascii_lowercase();
    if q.len() >= 4 && q.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        let by_id: Vec<&Machine> = machines
            .iter()
            .filter(|m| m.id.to_string().starts_with(&q))
            .collect();
        match by_id.len() {
            1 => return Ok(by_id[0]),
            n if n > 1 => {
                return Err(ClientError::local(
                    format!("'{query}' matches {n} machine ids"),
                    Some("Type more of the id."),
                ));
            }
            _ => {}
        }
    }
    Err(ClientError::local(
        format!("There's no machine called '{query}' that you can see"),
        Some("Run `labctl machines` to list names and ids."),
    ))
}
