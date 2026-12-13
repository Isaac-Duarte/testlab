//! VM provisioning MCP tool handlers (`create_machine`, `create_machines`).

use std::collections::BTreeMap;

use lab_core::{
    CreateMachineRequest, CreateMachinesRequest, DiskBus, ImageKind, JobState,
    MachinePackInstallSpec, MachineVisibility, OsFamily, Resources, SizePreset,
    validate_machine_tags, validate_node_labels,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::network::parse_network_condition_value;
use super::packs::resolve_optional_profile;
use super::polling::{emit_progress, poll_job};
use super::{DEFAULT_WAIT_SECS, check_create_prefix, default_true, parse_args, wait_timeout};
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
) -> Result<ResolvedCreateTarget, CallToolResult> {
    if base_image_query.is_some() && iso_image_query.is_some() {
        return Err(CallToolResult::error(
            "Specify either base_image_id or iso_image_id, not both.",
        ));
    }
    let clean_variant = os_variant
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if let Some(q) = iso_image_query {
        if explicit_os == Some(OsFamily::MacOs) {
            return Err(CallToolResult::error(
                "ISO boot is only supported for 'linux' and 'windows' machines.",
            ));
        }
        let images = client
            .images()
            .await
            .map_err(|e| CallToolResult::from_client_error(&e))?;
        let iso = resolve_image_by_kind(&images, q, ImageKind::Iso)
            .map_err(|e| CallToolResult::from_client_error(&e))?;
        let resolved_os = if let Some(os) = explicit_os {
            os
        } else if let Some(ci) = &iso.custom_iso {
            ci.os
        } else {
            let catalog = client
                .catalog()
                .await
                .map_err(|e| CallToolResult::from_client_error(&e))?;
            catalog
                .os
                .iter()
                .find(|o| o.id == iso.catalog_id)
                .map(|o| o.os)
                .ok_or_else(|| {
                    CallToolResult::error(format!(
                        "Could not infer OS family for ISO '{}'; pass os='linux' or os='windows'.",
                        iso.name
                    ))
                })?
        };
        if resolved_os == OsFamily::MacOs {
            return Err(CallToolResult::error(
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
            let images = client
                .images()
                .await
                .map_err(|e| CallToolResult::from_client_error(&e))?;
            let img = resolve_image_by_kind(&images, q, ImageKind::Golden)
                .map_err(|e| CallToolResult::from_client_error(&e))?;
            Some(img.clone())
        }
        None => None,
    };

    let variant = match (clean_variant, &base_image) {
        (Some(v), _) => v,
        (None, Some(img)) => img.catalog_id.clone(),
        (None, None) => {
            return Err(CallToolResult::error(
                "Specify os_variant (see list_catalog), base_image_id, or iso_image_id (see list_images).",
            ));
        }
    };

    let catalog = client
        .catalog()
        .await
        .map_err(|e| CallToolResult::from_client_error(&e))?;
    if let Some(entry) = catalog.os.iter().find(|o| o.id == variant) {
        let mut default_size = default_size_for(&catalog, entry);
        if let Some(custom) = base_image.as_ref().and_then(|img| img.custom.as_ref()) {
            let min_disk = Resources {
                vcpus: 1,
                memory_mib: 512,
                disk_gib: custom.disk_gib,
            };
            let disk_size = default_size_for_min(&catalog, entry.os, &min_disk);
            default_size = max_preset(default_size, disk_size);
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

    Err(CallToolResult::error(format!(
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
) -> Result<CreateMachineRequest, CallToolResult> {
    let network_condition = match args.network_condition {
        Some(v) => match parse_network_condition_value(v)? {
            c if c.is_normal() => None,
            c => Some(c),
        },
        None => None,
    };

    if args.iso_image_id.is_some() && !args.packs.is_empty() {
        return Err(CallToolResult::error(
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
                return Err(CallToolResult::error(
                    "Custom resources require all three fields: vcpus, memory_mib, and disk_gib.",
                ));
            }
        }
    } else {
        let size = args.size.unwrap_or(target.default_size);
        if size == SizePreset::Custom {
            return Err(CallToolResult::error(
                "size='custom' requires vcpus, memory_mib, and disk_gib.",
            ));
        }
        (size, None)
    };

    let mut resolved_packs = Vec::with_capacity(args.packs.len());
    if !args.packs.is_empty() {
        let all_packs = client
            .packs()
            .await
            .map_err(|e| CallToolResult::from_client_error(&e))?;
        for spec in args.packs {
            let p = resolve_pack(&all_packs, &spec.pack)
                .map_err(|e| CallToolResult::from_client_error(&e))?;
            let profile_id =
                resolve_optional_profile(client, p.id, spec.profile.as_deref()).await?;
            resolved_packs.push(MachinePackInstallSpec {
                pack_id: p.id,
                profile_id,
                options: spec.options,
            });
        }
    }

    let node_labels = validate_node_labels(&args.node_labels)
        .map_err(|e| CallToolResult::error(e.to_string()))?;
    let tags =
        validate_machine_tags(&args.tags).map_err(|e| CallToolResult::error(e.to_string()))?;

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
) -> CallToolResult {
    let args: CreateMachineArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    if let Err(r) = check_create_prefix(config, &args.name) {
        return r;
    }
    let timeout = match wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let wait = args.wait;
    let req = match build_create_machine_request(client, args).await {
        Ok(r) => r,
        Err(r) => return r,
    };

    let created = match client.create_machine(&req).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };

    if !wait {
        return CallToolResult::json(&created);
    }

    match poll_job(client, created.job.id, timeout, progress).await {
        Ok((job, logs)) => {
            let failed = job.state != JobState::Succeeded;
            let machine = client
                .machine(created.machine.id)
                .await
                .unwrap_or(created.machine);
            CallToolResult::json_with_error(
                &json!({ "machine": machine, "job": job, "logs": logs }),
                failed,
            )
        }
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateMachinesArgs {
    name: String,
    count: u32,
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
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

pub(super) async fn create_machines<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: CreateMachinesArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    if !(2..=10).contains(&args.count) {
        return CallToolResult::error(format!(
            "count must be between 2 and 10 (got {}).",
            args.count
        ));
    }
    if let Err(r) = check_create_prefix(config, &args.name) {
        return r;
    }
    let timeout = match wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let count = args.count;
    let wait = args.wait;
    let base_req = match build_create_machine_request(
        client,
        CreateMachineArgs {
            name: args.name,
            os_variant: args.os_variant,
            os: args.os,
            base_image_id: args.base_image_id,
            iso_image_id: args.iso_image_id,
            disk_bus: args.disk_bus,
            secure_boot: args.secure_boot,
            tpm: args.tpm,
            attach_virtio_win: args.attach_virtio_win,
            size: args.size,
            vcpus: args.vcpus,
            memory_mib: args.memory_mib,
            disk_gib: args.disk_gib,
            packs: args.packs,
            take_clean_snapshot: args.take_clean_snapshot,
            expires_in_days: args.expires_in_days,
            node_id: args.node_id,
            node_labels: args.node_labels,
            tags: args.tags,
            group_id: args.group_id,
            visibility: args.visibility,
            network_condition: args.network_condition,
            wait,
            timeout_secs: args.timeout_secs,
        },
    )
    .await
    {
        Ok(r) => r,
        Err(r) => return r,
    };

    let batch = match client
        .create_machines(&CreateMachinesRequest {
            machine: base_req,
            count,
        })
        .await
    {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };

    if !wait {
        return CallToolResult::json(&batch);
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
            let error = format!(
                "Timed out after {}s waiting for batch machine {} of {total} ('{}').",
                timeout.as_secs(),
                idx + 1,
                item.machine.name
            );
            let pending: Vec<Value> = std::iter::once(item)
                .chain(iter.map(|(_, p)| p))
                .map(|p| json!({ "machine": p.machine, "job": p.job }))
                .collect();
            return CallToolResult::json_with_error(
                &json!({
                    "error": error,
                    "count": results.len(),
                    "all_succeeded": false,
                    "machines": results,
                    "pending": pending,
                }),
                true,
            );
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
                if job.state != JobState::Succeeded {
                    any_failed = true;
                }
                let machine = client
                    .machine(item.machine.id)
                    .await
                    .unwrap_or(item.machine);
                results.push(json!({
                    "machine": machine,
                    "job": job,
                    "logs": logs,
                }));
            }
            Err(e) => {
                let pending: Vec<Value> = std::iter::once(item)
                    .chain(iter.map(|(_, p)| p))
                    .map(|p| json!({ "machine": p.machine, "job": p.job }))
                    .collect();
                return CallToolResult::json_with_error(
                    &json!({
                        "error": e.message(),
                        "hint": e.hint(),
                        "count": results.len(),
                        "all_succeeded": false,
                        "machines": results,
                        "pending": pending,
                    }),
                    true,
                );
            }
        }
    }

    CallToolResult::json_with_error(
        &json!({
            "count": results.len(),
            "all_succeeded": !any_failed,
            "machines": results,
        }),
        any_failed,
    )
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

        let single = create_machine(
            &client,
            &cfg,
            json!({
                "name": "net-test",
                "os_variant": "ubuntu-24.04-server",
                "network_condition": {
                    "mode": "slow",
                    "preset": "slow_wan",
                    "shaping": { "delay_ms": 100 }
                }
            }),
            None,
        )
        .await;
        assert!(single.is_error, "{single:?}");
        let ContentBlock::Text { text } = &single.content[0] else {
            panic!("expected text error");
        };
        assert!(
            text.contains("Specify either 'preset' or custom shaping parameters, not both."),
            "{text}"
        );

        let batch = create_machines(
            &client,
            &cfg,
            json!({
                "name": "net-batch",
                "count": 2,
                "os_variant": "ubuntu-24.04-server",
                "network_condition": {
                    "mode": "slow",
                    "preset": "slow_wan",
                    "shaping": { "delay_ms": 100 }
                }
            }),
            None,
        )
        .await;
        assert!(batch.is_error, "{batch:?}");
        let ContentBlock::Text { text } = &batch.content[0] else {
            panic!("expected text error");
        };
        assert!(
            text.contains("Specify either 'preset' or custom shaping parameters, not both."),
            "{text}"
        );
    }
}
