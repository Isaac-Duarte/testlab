//! Machine creation validation, user quota checks, and host RAM/disk admission control.

use std::sync::Arc;

use lab_core::{
    CreateMachineRequest, LabError, LabResult, Machine, MachineState, OsFamily, Provider,
    ProviderKind, Resources, Role, User,
};
use uuid::Uuid;

use super::node_for_provider;
use crate::auth::CurrentUser;
use crate::capacity::{admit_memory, gib};
use crate::db;
use crate::state::AppState;

/// Validate and trim a user-supplied machine name.
pub fn validate_name(raw: &str) -> LabResult<String> {
    let name = raw.trim();
    let ok_chars = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    if name.is_empty()
        || name.len() > 48
        || !ok_chars
        || !name.starts_with(|c: char| c.is_ascii_alphanumeric())
    {
        return Err(LabError::invalid(
            format!("\"{name}\" isn't a valid machine name"),
            Some(
                "Use up to 48 letters, numbers, dots, dashes or underscores, starting with a letter or number, like win11-test.",
            ),
        ));
    }
    Ok(name.to_owned())
}

fn validate_variant(v: &str) -> LabResult<()> {
    if v.is_empty()
        || v.len() > 64
        || !v
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    {
        return Err(LabError::invalid(
            format!("\"{v}\" isn't a valid OS variant"),
            Some("Pick an operating system from the list."),
        ));
    }
    Ok(())
}

fn resolve_resources(req: &CreateMachineRequest) -> LabResult<Resources> {
    let r = match (&req.resources, Resources::preset(&req.size, &req.os)) {
        (Some(r), _) => r.clone(),
        (None, Some(p)) => p,
        (None, None) => {
            return Err(LabError::invalid(
                "A custom size needs CPU, memory and disk values",
                Some("Fill in the custom size fields, or pick Small, Medium or Large."),
            ));
        }
    };
    if !(1..=64).contains(&r.vcpus) {
        return Err(LabError::invalid("vCPUs must be between 1 and 64", None));
    }
    if !(512..=262_144).contains(&r.memory_mib) {
        return Err(LabError::invalid(
            "Memory must be between 512 MiB and 256 GiB",
            None,
        ));
    }
    if !(8..=4096).contains(&r.disk_gib) {
        return Err(LabError::invalid(
            "Disk must be between 8 GiB and 4 TiB",
            None,
        ));
    }
    Ok(r)
}

/// Enforce the catalog's minimum resource requirements (`min` in `catalog.toml`).
pub fn check_minimum(os_variant: &str, r: &Resources) -> LabResult<()> {
    let Some(entry) = crate::catalog::Catalog::embedded().os_entry(os_variant) else {
        return Ok(());
    };
    let min = &entry.min;
    if r.vcpus >= min.vcpus && r.memory_mib >= min.memory_mib && r.disk_gib >= min.disk_gib {
        return Ok(());
    }
    let plural = |n: u32| if n == 1 { "" } else { "s" };
    Err(LabError::invalid(
        format!(
            "{} needs at least {} vCPU{}, {} of memory and {} GiB of disk (asked for {} vCPU{}, {} and {} GiB)",
            entry.name,
            min.vcpus,
            plural(min.vcpus),
            gib(min.memory_mib),
            min.disk_gib,
            r.vcpus,
            plural(r.vcpus),
            gib(r.memory_mib),
            r.disk_gib
        ),
        Some("Pick a bigger size, or raise the custom size to at least the minimum."),
    ))
}

/// Backend provider kind for a given OS family.
fn provider_kind_for(os: OsFamily) -> ProviderKind {
    match os {
        OsFamily::MacOs => ProviderKind::Tart,
        _ => ProviderKind::Libvirt,
    }
}

/// States that hold (or are about to hold) host RAM and count against `max_running`.
pub fn is_active(s: &MachineState) -> bool {
    matches!(
        s,
        MachineState::Running
            | MachineState::Starting
            | MachineState::Paused
            | MachineState::Creating
    )
}

/// Quotas belong to a machine's owner; admins are exempt from quotas (though host RAM
/// admission control still applies to everyone).
pub fn quota_applies(owner: &User, actor: &CurrentUser) -> bool {
    owner.role != Role::Admin && !actor.is_admin()
}

/// Possessive phrasing for quota error messages.
fn whose(owner: &User, actor: &CurrentUser) -> (String, String) {
    if owner.id == actor.0.id {
        ("your".into(), "your".into())
    } else {
        (format!("{}'s", owner.login), "their".into())
    }
}

/// Disk quota (counts every non-archived machine, running or stopped) for a new machine.
pub fn check_disk_quota(
    owner: &User,
    actor: &CurrentUser,
    owned: &[Machine],
    new: &Resources,
) -> LabResult<()> {
    if !quota_applies(owner, actor) {
        return Ok(());
    }
    // Archived machines live in the archive, not on the data disk, so they don't count.
    let disk: u64 = owned
        .iter()
        .filter(|m| m.state != MachineState::Archived)
        .map(|m| m.resources.disk_gib)
        .sum::<u64>()
        + new.disk_gib;
    let max = owner.quota.max_disk_gib;
    if disk > max {
        let (who, _) = whose(owner, actor);
        return Err(LabError::Capacity {
            message: format!(
                "this would go over {who} quota: {disk} GiB of {max} GiB disk allowed (every machine counts, running or not)"
            ),
            hint: Some(
                "Delete a machine you no longer need, pick a smaller disk, or ask an admin to raise your quota.".into(),
            ),
        });
    }
    Ok(())
}

/// Running quotas (vCPUs, RAM, and `max_running`) for starting one machine needing `need`;
/// `except` excludes that machine if it already exists.
pub fn check_running_quota(
    owner: &User,
    actor: &CurrentUser,
    owned: &[Machine],
    except: Option<Uuid>,
    need: &Resources,
) -> LabResult<()> {
    check_running_quota_n(owner, actor, owned, except, need, 1)
}

/// [`check_running_quota`] generalized to `n` new machines that each need `need` (bulk create).
pub fn check_running_quota_n(
    owner: &User,
    actor: &CurrentUser,
    owned: &[Machine],
    except: Option<Uuid>,
    need: &Resources,
    n: u32,
) -> LabResult<()> {
    if !quota_applies(owner, actor) {
        return Ok(());
    }
    let q = &owner.quota;
    let active: Vec<&Machine> = owned
        .iter()
        .filter(|m| Some(m.id) != except && is_active(&m.state))
        .collect();
    let (who, their) = whose(owner, actor);
    let stop_hint = if their == "your" {
        "Stop one of your running machines first, or ask an admin to raise your quota.".to_owned()
    } else {
        format!(
            "Ask {} to stop one of their running machines, or ask an admin to raise their quota.",
            owner.login
        )
    };
    let over = |what: String| LabError::Capacity {
        message: format!("this would go over {who} quota: {what}"),
        hint: Some(stop_hint.clone()),
    };
    if n > 1 && active.len() as u32 + n > q.max_running {
        return Err(over(format!(
            "{} running machines of {} allowed",
            active.len() as u32 + n,
            q.max_running
        )));
    }
    if active.len() as u32 >= q.max_running {
        return Err(LabError::Capacity {
            message: format!(
                "{} already {} {} running machine(s), the limit is {}",
                if their == "your" {
                    "you".to_owned()
                } else {
                    owner.login.clone()
                },
                if their == "your" { "have" } else { "has" },
                active.len(),
                q.max_running
            ),
            hint: Some(stop_hint.clone()),
        });
    }
    let n = u64::from(n);
    let cpu: u64 = active
        .iter()
        .map(|m| u64::from(m.resources.vcpus))
        .sum::<u64>()
        + u64::from(need.vcpus) * n;
    if cpu > u64::from(q.max_vcpus) {
        return Err(over(format!(
            "{cpu} vCPUs running of {} allowed",
            q.max_vcpus
        )));
    }
    let mem: u64 = active.iter().map(|m| m.resources.memory_mib).sum::<u64>() + need.memory_mib * n;
    if mem > q.max_memory_mib {
        return Err(over(format!(
            "{} of memory running of {} allowed",
            gib(mem),
            gib(q.max_memory_mib)
        )));
    }
    Ok(())
}

/// Minimum free disk space (GiB) required on the remote Mac node before creating or starting a Tart VM.
const TART_MIN_DISK_FREE_GIB: u64 = 20;

/// Check owner running quotas and host RAM before starting a stopped machine (or reverting
/// to a running snapshot).
pub async fn check_can_run(st: &AppState, user: &CurrentUser, m: &Machine) -> LabResult<()> {
    let owner = db::get_user(&st.db, m.owner_id)
        .await?
        .ok_or_else(|| LabError::not_found("The machine's owner"))?;
    let owned = db::list_owned_machines(&st.db, owner.id).await?;
    check_running_quota(&owner, user, &owned, Some(m.id), &m.resources)?;
    admit_for(st, m.provider, m.resources.memory_mib, 1, Some(m.id)).await
}

/// Local Linux host RAM admission control (convenience wrapper for [`admit_for`] with `Libvirt`).
pub async fn admit(st: &AppState, need_mib: u64, except: Option<Uuid>) -> LabResult<()> {
    admit_for(st, ProviderKind::Libvirt, need_mib, 1, except).await
}

/// Provider-aware admission control at create, start, or resize-restart time.
///
/// - For [`ProviderKind::Libvirt`]: checks Linux host RAM minus reserve and pending non-Tart VMs.
/// - For [`ProviderKind::Tart`]: checks that the remote Mac node is online, enforces the
///   concurrent VM slot cap (`1..=2`), Mac node available RAM minus reserve and pending Tart VMs,
///   and minimum free disk space (`20 GiB`).
///
/// `count` is the number of *additional* concurrent VM slots needed (`0` for an in-place resize
/// restart of an already-running VM).
pub async fn admit_for(
    st: &AppState,
    provider: ProviderKind,
    need_mib: u64,
    count: u32,
    except: Option<Uuid>,
) -> LabResult<()> {
    match provider {
        ProviderKind::Tart => admit_tart(st, need_mib, count, except).await,
        _ => admit_local_host(st, need_mib, except).await,
    }
}

async fn admit_local_host(st: &AppState, need_mib: u64, except: Option<Uuid>) -> LabResult<()> {
    let cap = crate::api::host::capacity_now(st).await?;
    // Machines being created/started don't show in MemAvailable yet; count local-host ones as taken.
    let pending: u64 = db::list_machines(&st.db)
        .await?
        .iter()
        .filter(|m| m.provider != ProviderKind::Tart && Some(m.id) != except)
        .filter(|m| matches!(m.state, MachineState::Creating | MachineState::Starting))
        .map(|m| m.resources.memory_mib)
        .sum();
    admit_memory(&cap, need_mib, pending)
}

async fn admit_tart(
    st: &AppState,
    need_mib: u64,
    count: u32,
    except: Option<Uuid>,
) -> LabResult<()> {
    let Some(node) = st.nodes.first_for_provider(ProviderKind::Tart) else {
        return Err(LabError::backend(
            "No tart backend is set up on this host",
            Some("Enable [tart] in labd.toml and connect lab-tart-node from your Mac."),
        ));
    };
    if !node.is_online() {
        return Err(LabError::backend(
            "The Mac node is offline",
            Some("Start lab-tart-node on your Mac and wait a few seconds for it to reconnect."),
        ));
    }
    let Some(node_cap) = node.capacity() else {
        return Err(LabError::backend(
            "The Mac node hasn't reported its capacity yet",
            Some("Wait a few seconds for the Mac node handshake to complete and try again."),
        ));
    };

    let all = db::list_machines(&st.db).await?;
    let mut db_active_tart: u32 = 0;
    let mut pending_tart_mib: u64 = 0;
    for m in &all {
        if m.provider != ProviderKind::Tart || Some(m.id) == except {
            continue;
        }
        if is_active(&m.state) {
            db_active_tart = db_active_tart.saturating_add(1);
        }
        if matches!(m.state, MachineState::Creating | MachineState::Starting) {
            pending_tart_mib = pending_tart_mib.saturating_add(m.resources.memory_mib);
        }
    }

    let max_vms = node
        .max_vms
        .unwrap_or(st.config.tart.max_vms)
        .min(node_cap.max_vms)
        .min(lab_tart::MAX_MACOS_CONCURRENT_VMS);
    let used_slots = db_active_tart.max(node_cap.running_vms);
    if count > 0 && used_slots.saturating_add(count) > max_vms {
        return Err(LabError::Capacity {
            message: format!(
                "the Mac node can run at most {max_vms} macOS machine(s) at a time ({used_slots} already active)"
            ),
            hint: Some(
                "Stop a running macOS machine first (Apple Silicon allows at most 2 concurrent macOS VMs)."
                    .into(),
            ),
        });
    }

    let reserve = node
        .memory_reserve_mib
        .max(st.config.tart.memory_reserve_mib)
        .max(node_cap.memory_reserved_mib);
    let usable = node_cap
        .memory_available_mib
        .saturating_sub(reserve)
        .saturating_sub(pending_tart_mib);
    if usable < need_mib {
        let short = need_mib - usable;
        return Err(LabError::Capacity {
            message: format!(
                "the Mac node can't fit {} of RAM right now (only {} free after the {} reserved for macOS)",
                gib(need_mib),
                gib(usable),
                gib(reserve),
            ),
            hint: Some(format!(
                "Free at least {} of RAM on the Mac node: stop a running macOS machine, or pick a smaller size.",
                gib(short)
            )),
        });
    }

    if node_cap.disk_free_gib < TART_MIN_DISK_FREE_GIB {
        return Err(LabError::Capacity {
            message: format!(
                "the Mac node only has {} GiB of free disk space (needs at least {TART_MIN_DISK_FREE_GIB} GiB)",
                node_cap.disk_free_gib
            ),
            hint: Some(
                "Free disk space on the Mac node or delete unused macOS machines/snapshots.".into(),
            ),
        });
    }

    Ok(())
}

/// Generate the machine names of a batch: `<base>-1` through `<base>-<count>`.
pub fn batch_names(base: &str, count: u32) -> LabResult<Vec<String>> {
    let base = validate_name(base).map_err(|e| e.on_field("machine.name"))?;
    (1..=count)
        .map(|i| {
            let n = format!("{base}-{i}");
            if n.len() > 48 {
                return Err(LabError::invalid(
                    format!("\"{n}\" is too long for a machine name"),
                    Some(&format!(
                        "Use a name of up to {} characters, so \"-{count}\" still fits in 48.",
                        48 - format!("-{count}").len()
                    )),
                )
                .on_field("machine.name"));
            }
            Ok(n)
        })
        .collect()
}

/// Everything validated before creating one or more machines, shared across a batch.
pub struct CheckedCreate {
    pub resources: Resources,
    pub kind: ProviderKind,
    pub node_id: String,
    pub provider: Arc<dyn Provider>,
    pub network: String,
    pub expires_at: Option<time::OffsetDateTime>,
    pub custom: Option<crate::images::store::ImageRecord>,
    pub agent_profile: Option<crate::agent::ProfileRecord>,
    pub network_condition: lab_core::NetworkCondition,
}

fn batch_capacity_error(fit: u32, count: u32, reason: LabError) -> LabError {
    if fit == 0 {
        return reason;
    }
    let (message, hint) = match &reason {
        LabError::Capacity { message, hint } => (message.clone(), hint.clone()),
        other => (other.to_string(), other.hint().map(str::to_owned)),
    };
    LabError::Capacity {
        message: format!("only {fit} of {count} machines fit: {message}"),
        hint: Some(match hint {
            Some(h) => format!("Create {fit} instead. {h}"),
            None => format!("Create {fit} instead."),
        }),
    }
}

/// Validate a create request for `names` (single machine or batch) and check quotas, host
/// RAM, image availability, agent profile, and data disk space up front.
pub async fn check_create(
    st: &AppState,
    user: &CurrentUser,
    req: &CreateMachineRequest,
    names: &[String],
) -> LabResult<CheckedCreate> {
    let count = names.len() as u32;
    validate_variant(&req.os_variant)?;
    let resources = resolve_resources(req)?;
    check_minimum(&req.os_variant, &resources)?;
    let kind = provider_kind_for(req.os);
    let node = node_for_provider(st, kind)?;
    let node_id = node.id.clone();
    let provider = node.provider();
    let mut taken = Vec::new();
    for name in names {
        if db::machine_name_taken(&st.db, user.0.id, name).await? {
            taken.push(name.clone());
        }
    }
    match taken.as_slice() {
        [] => {}
        [one] => {
            return Err(LabError::invalid(
                format!("You already have a machine called \"{one}\""),
                Some("Pick a different name."),
            )
            .on_field(if count > 1 { "machine.name" } else { "name" }));
        }
        many => {
            return Err(LabError::invalid(
                format!("You already have machines called {}", many.join(", ")),
                Some("Pick a different name."),
            )
            .on_field("machine.name"));
        }
    }
    let network = match req.network.as_deref().map(str::trim) {
        None | Some("" | "lab") => st.config.network.clone(),
        Some(other) => {
            return Err(LabError::invalid(
                format!(
                    "There's no \"{other}\" network; machines can only use the \"lab\" network for now"
                ),
                Some(
                    "Use \"lab\" (the private lab network), or leave the network out. Other networks, like the office LAN, come in a later release.",
                ),
            ));
        }
    };
    let expires_at = match req.expires_in_days {
        None => None,
        Some(d @ 1..=365) => Some(db::now() + time::Duration::days(d.into())),
        Some(_) => {
            return Err(LabError::invalid(
                "Automatic deletion must be between 1 and 365 days away",
                Some(
                    "Pick a number of days from 1 to 365, or leave it off to keep the machine until you delete it.",
                ),
            ));
        }
    };
    let network_condition = match &req.network_condition {
        None => lab_core::NetworkCondition::normal(),
        Some(c) => {
            let c = lab_core::network::normalize(c).map_err(|e| e.on_field("network_condition"))?;
            crate::netcond::check_available_for(st, kind, &c)?;
            c
        }
    };
    let custom = if let Some(id) = req.base_image_id {
        Some(
            st.images
                .check_custom(&st.db, &req.os, &req.os_variant, id)
                .await?,
        )
    } else {
        st.images.check(&st.db, &req.os, &req.os_variant).await?;
        None
    };
    let mut resources = resources;
    if let Some(c) = custom.as_ref().and_then(|r| r.image.custom.as_ref())
        && resources.disk_gib < c.disk_gib
    {
        resources.disk_gib = c.disk_gib;
    }
    // Creating also starts the machine, so both disk and running quotas + RAM admission apply.
    let owned = db::list_owned_machines(&st.db, user.0.id).await?;
    let fits = async |n: u32| -> LabResult<()> {
        let disk = Resources {
            disk_gib: resources.disk_gib * u64::from(n),
            ..resources.clone()
        };
        check_disk_quota(&user.0, user, &owned, &disk)?;
        check_running_quota_n(&user.0, user, &owned, None, &resources, n)?;
        admit_for(st, kind, resources.memory_mib * u64::from(n), n, None).await
    };
    if let Err(e) = fits(count).await {
        if count == 1 || !matches!(e, LabError::Capacity { .. }) {
            return Err(e);
        }
        let mut fit = 0;
        let mut reason = e;
        for n in (1..count).rev() {
            match fits(n).await {
                Ok(()) => {
                    fit = n;
                    break;
                }
                Err(e) => reason = e,
            }
        }
        if fit + 1 < count {
            reason = fits(fit + 1).await.err().unwrap_or(reason);
        }
        return Err(batch_capacity_error(fit, count, reason));
    }
    let agent_profile = match req.agent_profile_id {
        Some(pid) => Some(crate::services::agent::check_create_choice(st, &req.os, pid).await?),
        None => None,
    };
    if kind != ProviderKind::Tart {
        let what = if count == 1 {
            format!("A new machine ({})", names[0])
        } else {
            format!("{count} new machines")
        };
        st.storage.require_space_as(
            lab_core::StorageKind::Data,
            crate::storage::CLONE_NEED_BYTES * u64::from(count),
            &what,
            user.is_admin(),
        )?;
    }
    Ok(CheckedCreate {
        resources,
        kind,
        node_id,
        provider,
        network,
        expires_at,
        custom,
        agent_profile,
        network_condition,
    })
}
