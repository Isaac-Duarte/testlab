//! Pure domain parsing and resource-resolution helpers shared by `labctl` and `lab-mcp`.

use lab_core::{
    CatalogOs, CatalogResponse, DiskBus, Image, ImageKind, Job, JobState, Machine, MakeImageMode,
    NetShaping, NetworkCondition, NetworkMode, OsFamily, PackProfile, ResizeMachineRequest,
    Resources, RunbookScript, SizePreset, SoftwarePackSummary,
};
use uuid::Uuid;

use crate::error::{ClientError, ClientResult};

/// Transport-neutral hint attached when [`resolve_machine`] finds no matching machine.
pub const LIST_MACHINES_HINT: &str = "List available machines to see names and IDs.";

/// Transport-neutral hint attached when [`resolve_image`] finds no matching image.
pub const LIST_IMAGES_HINT: &str = "List available images to see names and IDs.";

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
            "specify what to change: size, vcpus, memory_mib, or disk_gib",
            Some(
                "Pass a size preset (small, medium, or large) or individual vCPU, memory, or disk values.",
            ),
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

/// Parse a CLI/MCP primary disk controller bus (`"virtio"` or `"sata"`).
pub fn parse_disk_bus(s: &str) -> ClientResult<DiskBus> {
    match s.trim().to_ascii_lowercase().as_str() {
        "virtio" => Ok(DiskBus::Virtio),
        "sata" => Ok(DiskBus::Sata),
        other => Err(ClientError::local(
            format!("unknown disk bus \"{other}\""),
            Some("Use virtio or sata."),
        )),
    }
}

/// Parse a CLI/MCP base-image preparation mode (`"auto"`, `"generalize"`, or `"raw"`).
pub fn parse_make_image_mode(s: &str) -> ClientResult<MakeImageMode> {
    match s.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(MakeImageMode::Auto),
        "generalize" => Ok(MakeImageMode::Generalize),
        "raw" => Ok(MakeImageMode::Raw),
        other => Err(ClientError::local(
            format!("unknown make-image mode \"{other}\""),
            Some("Use auto, generalize, or raw."),
        )),
    }
}

/// Parse an ISO-bootable OS family (`"linux"` or `"windows"`).
pub fn parse_iso_os_family(s: &str) -> ClientResult<OsFamily> {
    match s.trim().to_ascii_lowercase().as_str() {
        "linux" => Ok(OsFamily::Linux),
        "windows" => Ok(OsFamily::Windows),
        other => Err(ClientError::local(
            format!("unsupported OS family \"{other}\" for ISO boot"),
            Some("Use linux or windows."),
        )),
    }
}

/// Pick the smallest standard size preset (`Small`, `Medium`, `Large`) for `os` whose resources
/// satisfy `min`. Falls back to `Large` if even `Large` falls short.
pub fn default_size_for_min(
    catalog: &CatalogResponse,
    os: OsFamily,
    min: &Resources,
) -> SizePreset {
    let preset_os = match os {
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
            .or_else(|| Resources::preset(&size, &os));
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

/// Pick the smallest standard size preset (`Small`, `Medium`, `Large`) that satisfies `entry`'s
/// catalog minimums (`min`). Falls back to `Small` when `min` is unset, or `Large` if even
/// `Large` falls short.
pub fn default_size_for(catalog: &CatalogResponse, entry: &CatalogOs) -> SizePreset {
    let Some(min) = entry.min.as_ref() else {
        return SizePreset::Small;
    };
    default_size_for_min(catalog, entry.os, min)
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
            "group only goes with isolated mode",
            Some("Select mode 'isolated' when specifying a group name."),
        ));
    }
    if shaping.is_some() && c.mode != NetworkMode::Slow {
        return Err(ClientError::local(
            "delay, jitter, loss, and rate only go with slow mode",
            Some("Select mode 'slow' when specifying custom delay, jitter, loss, or rate values."),
        ));
    }
    c.group = group;
    if c.mode == NetworkMode::Slow && c.preset.is_none() {
        c.shaping = Some(shaping.ok_or_else(|| {
            ClientError::local(
                "slow needs a preset or custom values",
                Some("Name a network condition preset, or provide delay, loss, or rate values."),
            )
        })?);
    } else if shaping.is_some() {
        return Err(ClientError::local(
            "a preset has its own values",
            Some("Use 'slow' mode with custom delay, jitter, loss, or rate instead of a preset."),
        ));
    }
    Ok(c)
}

/// Shared resolver for entities identified by UUID, exact slug, unique case-insensitive name, or
/// unique UUID prefix.
fn resolve_by_id_slug_or_name<'a, T>(
    items: &'a [T],
    query: &str,
    noun: &str,
    list_hint: &str,
    slug_noun: &str,
    fields: impl Fn(&T) -> (Uuid, &str, &str),
) -> ClientResult<&'a T> {
    if let Ok(id) = query.parse::<Uuid>()
        && let Some(item) = items.iter().find(|it| fields(it).0 == id)
    {
        return Ok(item);
    }
    let ql = query.trim().to_lowercase();
    if ql.is_empty() {
        return Err(ClientError::local(
            format!("no {noun} matching \"{query}\""),
            Some(list_hint),
        ));
    }
    if let Some(item) = items.iter().find(|it| fields(it).1.to_lowercase() == ql) {
        return Ok(item);
    }
    let by_name: Vec<_> = items
        .iter()
        .filter(|it| fields(it).2.to_lowercase() == ql)
        .collect();
    match by_name.as_slice() {
        [one] => return Ok(one),
        [_, ..] => {
            return Err(ClientError::local(
                format!("\"{query}\" matches more than one {noun}"),
                Some(&format!("Use the {slug_noun} slug or UUID instead.")),
            ));
        }
        [] => {}
    }
    let by_id: Vec<_> = items
        .iter()
        .filter(|it| fields(it).0.to_string().starts_with(&ql))
        .collect();
    match by_id.as_slice() {
        [one] => Ok(one),
        [] => Err(ClientError::local(
            format!("no {noun} matching \"{query}\""),
            Some(list_hint),
        )),
        _ => Err(ClientError::local(
            format!("\"{query}\" matches more than one {noun}"),
            Some("Use the exact slug or more of the UUID."),
        )),
    }
}

/// Resolve a [`SoftwarePackSummary`] by exact slug, case-insensitive name, UUID, or unique UUID prefix.
pub fn resolve_pack<'a>(
    packs: &'a [SoftwarePackSummary],
    query: &str,
) -> ClientResult<&'a SoftwarePackSummary> {
    resolve_by_id_slug_or_name(
        packs,
        query,
        "software pack",
        "List available software packs to see slugs, names, and IDs.",
        "pack",
        |p| (p.id, &p.slug, &p.name),
    )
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
                Some(
                    "Specify a profile name or UUID (list available pack profiles to see options).",
                ),
            )),
        };
    };
    let trimmed = q.trim();
    if trimmed.is_empty() {
        return Err(ClientError::local(
            format!("no pack profile called \"{q}\""),
            Some("List available pack profiles to see names and IDs."),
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
                Some("Use the profile UUID instead (list available pack profiles to find it)."),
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
            Some("List available pack profiles to see names and IDs."),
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
    resolve_by_id_slug_or_name(
        runbooks,
        query,
        "runbook",
        "List available runbooks to see slugs, names, and IDs.",
        "runbook",
        |r| (r.id, &r.slug, &r.name),
    )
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

/// Resolve an [`Image`] of a specific [`ImageKind`] by exact id, exact or case-insensitive name,
/// or unique id prefix.
///
/// Filtering by `kind` first allows a custom ISO and a saved custom base image to share the same
/// display name (e.g. `"Debian 13"`) without colliding. If no image of `kind` matches, checks the
/// full list so callers receive an actionable kind-mismatch error rather than a generic not-found.
pub fn resolve_image_by_kind<'a>(
    images: &'a [Image],
    query: &str,
    kind: ImageKind,
) -> ClientResult<&'a Image> {
    let matching: Vec<&Image> = images.iter().filter(|i| i.kind == kind).collect();
    if let Ok(id) = query.parse::<Uuid>() {
        if let Some(img) = matching.iter().copied().find(|i| i.id == id) {
            return Ok(img);
        }
        if let Some(other) = images.iter().find(|i| i.id == id) {
            return Err(image_kind_mismatch_err(other, kind));
        }
        return Err(ClientError::local(
            format!("There's no image called '{query}'"),
            Some(LIST_IMAGES_HINT),
        ));
    }
    match resolve_image_refs(&matching, query) {
        Ok(img) => Ok(img),
        Err(err) if err.message().starts_with("There's no image called") => {
            if let Ok(other) = resolve_image(images, query) {
                return Err(image_kind_mismatch_err(other, kind));
            }
            Err(err)
        }
        Err(err) => Err(err),
    }
}

fn image_kind_mismatch_err(found: &Image, expected: ImageKind) -> ClientError {
    match expected {
        ImageKind::Iso => ClientError::local(
            format!("'{}' is a base image, not an ISO image", found.name),
            Some("Specify a ready ISO image (kind 'iso')."),
        ),
        ImageKind::Golden => ClientError::local(
            format!("'{}' is an ISO image, not a base image", found.name),
            Some("Specify a base image (kind 'golden')."),
        ),
    }
}

/// Resolve an [`Image`] by exact id, exact or case-insensitive name, or unique id prefix.
pub fn resolve_image<'a>(images: &'a [Image], query: &str) -> ClientResult<&'a Image> {
    let refs: Vec<&Image> = images.iter().collect();
    resolve_image_refs(&refs, query)
}

fn resolve_image_refs<'a>(images: &[&'a Image], query: &str) -> ClientResult<&'a Image> {
    if let Ok(id) = query.parse::<Uuid>()
        && let Some(img) = images.iter().copied().find(|i| i.id == id)
    {
        return Ok(img);
    }
    let by_name: Vec<&Image> = images.iter().copied().filter(|i| i.name == query).collect();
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
        .copied()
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
            .copied()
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
        Some(LIST_IMAGES_HINT),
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
        Some(LIST_MACHINES_HINT),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_neutral(err: &ClientError) {
        assert!(!err.message().contains("labctl"), "{}", err.message());
        if let Some(hint) = err.hint() {
            assert!(!hint.contains("labctl"), "{hint}");
        }
    }

    #[test]
    fn helper_errors_never_reference_labctl_cli() {
        assert_neutral(&resolve_machine(&[], "missing").unwrap_err());
        assert_neutral(&resolve_image(&[], "missing").unwrap_err());
        assert_neutral(&resolve_pack(&[], "missing").unwrap_err());
        assert_neutral(&resolve_pack_profile(&[], Some("missing")).unwrap_err());
        assert_neutral(&resolve_pack_profile(&[], Some("")).unwrap_err());
        assert_neutral(&resolve_runbook(&[], "missing").unwrap_err());
        assert_neutral(&parse_condition("offline", Some("g".into()), None).unwrap_err());
        assert_neutral(
            &parse_condition(
                "offline",
                None,
                Some(NetShaping {
                    delay_ms: 100,
                    jitter_ms: 0,
                    loss_pct: 0.0,
                    rate_kbit: None,
                }),
            )
            .unwrap_err(),
        );
        assert_neutral(&parse_condition("slow", None, None).unwrap_err());
        assert_neutral(
            &parse_condition(
                "3g",
                None,
                Some(NetShaping {
                    delay_ms: 100,
                    jitter_ms: 0,
                    loss_pct: 0.0,
                    rate_kbit: None,
                }),
            )
            .unwrap_err(),
        );
    }
}
