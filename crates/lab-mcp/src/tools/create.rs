//! VM provisioning MCP tool handlers (`create_machine`, `create_machines`).

use std::collections::BTreeMap;

use lab_core::{
    CreateMachineRequest, CreateMachinesRequest, JobState, MachinePackInstallSpec, Resources,
    SizePreset,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::network::parse_network_condition_value;
use super::packs::resolve_optional_profile;
use super::polling::{emit_progress, poll_job};
use super::{DEFAULT_WAIT_SECS, check_create_prefix, default_true, parse_args, wait_timeout};
use crate::McpConfig;
use crate::helpers::{default_size_for, resolve_image, resolve_pack};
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
    base_image_id: Option<String>,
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
    network_condition: Option<Value>,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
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

    let base_image = match &args.base_image_id {
        Some(q) => {
            let images = client
                .images()
                .await
                .map_err(|e| CallToolResult::from_client_error(&e))?;
            let img =
                resolve_image(&images, q).map_err(|e| CallToolResult::from_client_error(&e))?;
            Some(img.clone())
        }
        None => None,
    };

    let variant = match (&args.os_variant, &base_image) {
        (Some(v), _) => v.clone(),
        (None, Some(img)) => img.catalog_id.clone(),
        (None, None) => {
            return Err(CallToolResult::error(
                "Specify os_variant (see list_catalog) or base_image_id (see list_images).",
            ));
        }
    };

    let catalog = client
        .catalog()
        .await
        .map_err(|e| CallToolResult::from_client_error(&e))?;
    let Some(entry) = catalog.os.iter().find(|o| o.id == variant) else {
        return Err(CallToolResult::error(format!(
            "Unknown os_variant '{variant}'. Call list_catalog to see valid catalog IDs."
        )));
    };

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
        let size = args
            .size
            .unwrap_or_else(|| default_size_for(&catalog, entry));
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

    Ok(CreateMachineRequest {
        name: args.name,
        os: entry.os,
        os_variant: variant,
        size,
        resources,
        packs: resolved_packs,
        take_clean_snapshot: args.take_clean_snapshot,
        network: None,
        expires_in_days: args.expires_in_days,
        base_image_id: base_image.map(|i| i.id),
        network_condition,
        node_id: args.node_id,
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
    base_image_id: Option<String>,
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
            base_image_id: args.base_image_id,
            size: args.size,
            vcpus: args.vcpus,
            memory_mib: args.memory_mib,
            disk_gib: args.disk_gib,
            packs: args.packs,
            take_clean_snapshot: args.take_clean_snapshot,
            expires_in_days: args.expires_in_days,
            node_id: args.node_id,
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
