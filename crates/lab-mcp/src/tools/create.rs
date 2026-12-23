//! VM provisioning MCP tool handlers (`create_machine`, `create_machines`).

use std::collections::BTreeMap;

use lab_core::{
    CreateMachineRequest, CreateMachineResponse, CreateMachinesRequest, DiskBus, ImageKind,
    JobState, MachinePackInstallSpec, MachineVisibility, OsFamily, Resources, SizePreset,
    validate_machine_tags, validate_node_labels,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::battery::parse_create_battery_args;
use super::network::parse_network_condition_value;
use super::packs::resolve_optional_profile;
use super::polling::{emit_progress, poll_job};
use super::thermal::parse_create_thermal_value;
use super::{
    DEFAULT_WAIT_SECS, ToolErr, ToolResult, check_create_prefix, default_true, parse_args,
    trim_opt, wait_timeout,
};
use crate::McpConfig;
use crate::helpers::{default_size_for, default_size_for_min, resolve_image_by_kind, resolve_pack};
use crate::protocol::{CallToolResult, ProgressSink};
use crate::transport::{ApiClient, ApiTransport};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PackInstallArg {
    pack: String,
    profile: Option<String>,
    #[serde(default)]
    options: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateMachineArgs {
    name: String,
    os_variant: Option<String>,
    os: Option<OsFamily>,
    base_image_id: Option<String>,
    iso_image_id: Option<String>,
    disk_bus: Option<DiskBus>,
    secure_boot: Option<bool>,
    tpm: Option<bool>,
    attach_virtio_win: Option<bool>,
    size: Option<SizePreset>,
    vcpus: Option<u32>,
    memory_mib: Option<u64>,
    disk_gib: Option<u64>,
    #[serde(default)]
    packs: Vec<PackInstallArg>,
    #[serde(default = "default_true")]
    take_clean_snapshot: bool,
    expires_in_days: Option<u32>,
    node_id: Option<String>,
    #[serde(default)]
    node_labels: Vec<String>,
    #[serde(default)]
    tags: Vec<String>,
    group_id: Option<Uuid>,
    visibility: Option<MachineVisibility>,
    network_condition: Option<Value>,
    thermal: Option<Value>,
    battery: Option<Value>,
    battery_preset: Option<String>,
    wifi: Option<bool>,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

struct ResolvedCreateTarget {
    os: OsFamily,
    os_variant: String,
    base_image_id: Option<Uuid>,
    iso_image_id: Option<Uuid>,
    default_size: SizePreset,
}

async fn resolve_create_target<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    os_variant: Option<&str>,
    explicit_os: Option<OsFamily>,
    base_image_query: Option<&str>,
    iso_image_query: Option<&str>,
) -> Result<ResolvedCreateTarget, ToolErr> {
    if base_image_query.is_some() && iso_image_query.is_some() {
        return Err(ToolErr::msg(
            "Specify either base_image_id or iso_image_id, not both.",
        ));
    }
    let clean_variant = trim_opt(os_variant);

    if let Some(q) = iso_image_query {
        if explicit_os == Some(OsFamily::MacOs) {
            return Err(ToolErr::msg(
                "ISO boot is only supported for 'linux' and 'windows' machines.",
            ));
        }
        let images = client.images().await?;
        let iso = resolve_image_by_kind(&images, q, ImageKind::Iso)?;
        let resolved_os = if let Some(os) = explicit_os {
            os
        } else if let Some(ci) = &iso.custom_iso {
            ci.os
        } else {
            let catalog = client.catalog().await?;
            catalog
                .os
                .iter()
                .find(|o| o.id == iso.catalog_id)
                .map(|o| o.os)
                .ok_or_else(|| {
                    ToolErr::msg(format!(
                        "Could not infer OS family for ISO '{}'; pass os='linux' or os='windows'.",
                        iso.name
                    ))
                })?
        };
        if resolved_os == OsFamily::MacOs {
            return Err(ToolErr::msg(
                "ISO boot is only supported for 'linux' and 'windows' machines.",
            ));
        }
        return Ok(ResolvedCreateTarget {
            os: resolved_os,
            os_variant: clean_variant.unwrap_or_else(|| "custom-iso".to_owned()),
            base_image_id: None,
            iso_image_id: Some(iso.id),
            default_size: SizePreset::Small,
        });
    }

    let base_image = match base_image_query {
        Some(q) => {
            let images = client.images().await?;
            Some(resolve_image_by_kind(&images, q, ImageKind::Golden)?.clone())
        }
        None => None,
    };

    let variant = match (clean_variant, &base_image) {
        (Some(v), _) => v,
        (None, Some(img)) => img.catalog_id.clone(),
        (None, None) => {
            return Err(ToolErr::msg(
                "Specify os_variant (see list_catalog), base_image_id, or iso_image_id (see list_images).",
            ));
        }
    };

    let catalog = client.catalog().await?;
    if let Some(entry) = catalog.os.iter().find(|o| o.id == variant) {
        let mut default_size = default_size_for(&catalog, entry);
        if let Some(custom) = base_image.as_ref().and_then(|img| img.custom.as_ref()) {
            let min_disk = Resources {
                vcpus: 1,
                memory_mib: 512,
                disk_gib: custom.disk_gib,
            };
            default_size = max_preset(
                default_size,
                default_size_for_min(&catalog, entry.os, &min_disk),
            );
        }
        return Ok(ResolvedCreateTarget {
            os: entry.os,
            os_variant: variant,
            base_image_id: base_image.map(|i| i.id),
            iso_image_id: None,
            default_size,
        });
    }

    if let Some(img) = &base_image
        && let Some(custom) = &img.custom
    {
        let os = explicit_os.unwrap_or(custom.os);
        let min = Resources {
            vcpus: 1,
            memory_mib: 512,
            disk_gib: custom.disk_gib,
        };
        return Ok(ResolvedCreateTarget {
            os,
            os_variant: variant,
            base_image_id: Some(img.id),
            iso_image_id: None,
            default_size: default_size_for_min(&catalog, os, &min),
        });
    }

    Err(ToolErr::msg(format!(
        "Unknown os_variant '{variant}'. Call list_catalog to see valid catalog IDs."
    )))
}

const fn preset_rank(p: SizePreset) -> u8 {
    match p {
        SizePreset::Small => 0,
        SizePreset::Medium => 1,
        SizePreset::Large => 2,
        SizePreset::Custom => 3,
    }
}

const fn max_preset(a: SizePreset, b: SizePreset) -> SizePreset {
    if preset_rank(a) >= preset_rank(b) {
        a
    } else {
        b
    }
}

async fn build_create_machine_request<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    args: CreateMachineArgs,
) -> Result<CreateMachineRequest, ToolErr> {
    let network_condition = match args.network_condition {
        Some(v) => match parse_network_condition_value(v)? {
            c if c.is_normal() => None,
            c => Some(c),
        },
        None => None,
    };
    let thermal = args.thermal.map(parse_create_thermal_value).transpose()?;
    let battery = parse_create_battery_args(args.battery, args.battery_preset.as_deref())?;
    if args.iso_image_id.is_some() && !args.packs.is_empty() {
        return Err(ToolErr::msg(
            "Software packs cannot be installed automatically when booting from an ISO.",
        ));
    }

    let target = resolve_create_target(
        client,
        args.os_variant.as_deref(),
        args.os,
        args.base_image_id.as_deref(),
        args.iso_image_id.as_deref(),
    )
    .await?;

    let any_custom = args.vcpus.is_some() || args.memory_mib.is_some() || args.disk_gib.is_some();
    let (size, resources) = if any_custom {
        match (args.vcpus, args.memory_mib, args.disk_gib) {
            (Some(vcpus), Some(memory_mib), Some(disk_gib)) => (
                SizePreset::Custom,
                Some(Resources {
                    vcpus,
                    memory_mib,
                    disk_gib,
                }),
            ),
            _ => {
                return Err(ToolErr::msg(
                    "Custom resources require all three fields: vcpus, memory_mib, and disk_gib.",
                ));
            }
        }
    } else {
        let size = args.size.unwrap_or(target.default_size);
        if size == SizePreset::Custom {
            return Err(ToolErr::msg(
                "size='custom' requires vcpus, memory_mib, and disk_gib.",
            ));
        }
        (size, None)
    };

    let mut resolved_packs = Vec::with_capacity(args.packs.len());
    if !args.packs.is_empty() {
        let all_packs = client.packs().await?;
        for spec in args.packs {
            let p = resolve_pack(&all_packs, &spec.pack)?;
            let profile_id =
                resolve_optional_profile(client, p.id, spec.profile.as_deref()).await?;
            resolved_packs.push(MachinePackInstallSpec {
                pack_id: p.id,
                profile_id,
                options: spec.options,
            });
        }
    }

    let node_labels =
        validate_node_labels(&args.node_labels).map_err(|e| ToolErr::msg(e.to_string()))?;
    let tags = validate_machine_tags(&args.tags).map_err(|e| ToolErr::msg(e.to_string()))?;

    Ok(CreateMachineRequest {
        name: args.name,
        os: target.os,
        os_variant: target.os_variant,
        size,
        resources,
        packs: resolved_packs,
        take_clean_snapshot: args.take_clean_snapshot,
        network: None,
        expires_in_days: args.expires_in_days,
        base_image_id: target.base_image_id,
        network_condition,
        thermal,
        battery,
        wifi: args.wifi,
        node_id: args.node_id,
        iso_image_id: target.iso_image_id,
        disk_bus: args.disk_bus,
        secure_boot: args.secure_boot,
        tpm: args.tpm,
        attach_virtio_win: args.attach_virtio_win,
        node_labels,
        tags,
        group_id: args.group_id,
        visibility: args.visibility,
    })
}

pub(super) async fn create_machine<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> ToolResult {
    let args: CreateMachineArgs = parse_args(args)?;
    check_create_prefix(config, &args.name)?;
    let timeout = wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS)?;
    let wait = args.wait;
    let req = build_create_machine_request(client, args).await?;
    let created = client.create_machine(&req).await?;
    if !wait {
        return Ok(CallToolResult::json(&created));
    }
    let (job, logs) = poll_job(client, created.job.id, timeout, progress).await?;
    let failed = job.state != JobState::Succeeded;
    let machine = client
        .machine(created.machine.id)
        .await
        .unwrap_or(created.machine);
    Ok(CallToolResult::json_with_error(
        &json!({ "machine": machine, "job": job, "logs": logs }),
        failed,
    ))
}

fn batch_error_result(
    error: &str,
    hint: Option<&str>,
    results: &[Value],
    current: CreateMachineResponse,
    rest: impl Iterator<Item = CreateMachineResponse>,
) -> CallToolResult {
    let pending: Vec<Value> = std::iter::once(current)
        .chain(rest)
        .map(|p| json!({ "machine": p.machine, "job": p.job }))
        .collect();
    let mut payload = json!({
        "error": error,
        "count": results.len(),
        "all_succeeded": false,
        "machines": results,
        "pending": pending,
    });
    if let Some(h) = hint {
        payload["hint"] = json!(h);
    }
    CallToolResult::json_with_error(&payload, true)
}

pub(super) async fn create_machines<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    mut args: Value,
    progress: Option<&ProgressSink>,
) -> ToolResult {
    let count_val = args
        .as_object_mut()
        .and_then(|m| m.remove("count"))
        .ok_or_else(|| ToolErr::msg("Invalid arguments: missing field `count`"))?;
    let count: u32 = serde_json::from_value(count_val)
        .map_err(|e| ToolErr::msg(format!("Invalid arguments: {e}")))?;
    let args: CreateMachineArgs = parse_args(args)?;
    if !(2..=10).contains(&count) {
        return Err(ToolErr::msg(format!(
            "count must be between 2 and 10 (got {count})."
        )));
    }
    check_create_prefix(config, &args.name)?;
    let timeout = wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS)?;
    let wait = args.wait;
    let base_req = build_create_machine_request(client, args).await?;
    let batch = client
        .create_machines(&CreateMachinesRequest {
            machine: base_req,
            count,
        })
        .await?;
    if !wait {
        return Ok(CallToolResult::json(&batch));
    }

    let deadline = tokio::time::Instant::now() + timeout;
    let total = batch.machines.len();
    emit_progress(
        progress,
        None,
        format!("Queued {total} machine creation jobs"),
    );

    let mut results = Vec::with_capacity(total);
    let mut any_failed = false;
    let mut iter = batch.machines.into_iter().enumerate();
    while let Some((idx, item)) = iter.next() {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Ok(batch_error_result(
                &format!(
                    "Timed out after {}s waiting for batch machine {} of {total} ('{}').",
                    timeout.as_secs(),
                    idx + 1,
                    item.machine.name
                ),
                None,
                &results,
                item,
                iter.map(|(_, p)| p),
            ));
        }
        emit_progress(
            progress,
            None,
            format!(
                "Waiting for machine {} of {total}: '{}'",
                idx + 1,
                item.machine.name
            ),
        );
        match poll_job(client, item.job.id, remaining, progress).await {
            Ok((job, logs)) => {
                any_failed |= job.state != JobState::Succeeded;
                let machine = client
                    .machine(item.machine.id)
                    .await
                    .unwrap_or(item.machine);
                results.push(json!({ "machine": machine, "job": job, "logs": logs }));
            }
            Err(e) => {
                return Ok(batch_error_result(
                    &e.message(),
                    e.hint().as_deref(),
                    &results,
                    item,
                    iter.map(|(_, p)| p),
                ));
            }
        }
    }

    Ok(CallToolResult::json_with_error(
        &json!({ "count": results.len(), "all_succeeded": !any_failed, "machines": results }),
        any_failed,
    ))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::{Value, json};

    use super::{create_machine, create_machines};
    use crate::McpConfig;
    use crate::error::ClientResult;
    use crate::protocol::ContentBlock;
    use crate::transport::{ApiClient, ApiTransport, HttpMethod};

    struct NoopTransport;

    #[async_trait::async_trait]
    impl ApiTransport for NoopTransport {
        async fn request_json(
            &self,
            method: HttpMethod,
            path: &str,
            _body: Option<Value>,
            _timeout: Option<Duration>,
        ) -> ClientResult<Value> {
            panic!("unexpected API call before network_condition validation: {method:?} {path}");
        }

        async fn get_bytes(
            &self,
            _path: &str,
            _timeout: Option<Duration>,
        ) -> ClientResult<Vec<u8>> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn create_machine_and_create_machines_reject_preset_with_custom_shaping() {
        let transport = NoopTransport;
        let client = ApiClient::new(&transport);
        let cfg = McpConfig::default();

        let bad_net = json!({
            "mode": "slow",
            "preset": "slow_wan",
            "shaping": { "delay_ms": 100 }
        });
        let single = create_machine(
            &client,
            &cfg,
            json!({ "name": "net-test", "os_variant": "ubuntu-24.04-server", "network_condition": bad_net }),
            None,
        )
        .await
        .unwrap_or_else(|e| e.0);
        let batch = create_machines(
            &client,
            &cfg,
            json!({ "name": "net-batch", "count": 2, "os_variant": "ubuntu-24.04-server", "network_condition": bad_net }),
            None,
        )
        .await
        .unwrap_or_else(|e| e.0);

        for res in [single, batch] {
            assert!(res.is_error, "{res:?}");
            let ContentBlock::Text { text } = &res.content[0] else {
                panic!("expected text error");
            };
            assert!(
                text.contains("Specify either 'preset' or custom shaping parameters, not both."),
                "{text}"
            );
        }
    }
}
