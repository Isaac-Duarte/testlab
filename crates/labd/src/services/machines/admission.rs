//! Machine creation validation, user quota checks, and host RAM/disk admission control.

use lab_core::{
    CreateMachineRequest, DiskBus, ImageKind, ImageState, LabError, LabResult, Machine,
    MachineHardwareConfig, MachineState, MachineVisibility, OsFamily, ProviderKind, Resources,
    Role, User, validate_machine_tags, validate_node_labels,
};
use uuid::Uuid;

use super::node_for_machine;
use super::scheduler::{self, PlacedNode, PlacementRequest};
use crate::auth::CurrentUser;
use crate::capacity::gib;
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

/// Optional group-level disk quota check (counts every non-archived machine in `group_id`).
pub async fn check_group_disk_quota(
    db: &db::Db,
    group_id: Uuid,
    additional_disk_gib: u64,
    except: Option<Uuid>,
) -> LabResult<()> {
    let Some(group) = db::get_group(db, group_id).await? else {
        return Ok(());
    };
    let Some(max_disk) = group.quota.as_ref().and_then(|q| q.max_disk_gib) else {
        return Ok(());
    };
    let machines = db::list_group_machines(db, group_id).await?;
    let used: u64 = machines
        .iter()
        .filter(|m| Some(m.id) != except && m.state != MachineState::Archived)
        .map(|m| m.resources.disk_gib)
        .sum::<u64>()
        + additional_disk_gib;
    if used > max_disk {
        return Err(LabError::Capacity {
            message: format!(
                "this would go over group '{}' disk quota: {used} GiB of {max_disk} GiB allowed",
                group.name
            ),
            hint: Some(
                "Delete a machine in this group, pick a smaller disk, or ask an admin to raise the group's quota.".into(),
            ),
        });
    }
    Ok(())
}

/// Optional group-level running quota check (vCPUs, RAM, and `max_running`) for `n` machines.
pub async fn check_group_running_quota_n(
    db: &db::Db,
    group_id: Uuid,
    except: Option<Uuid>,
    need: &Resources,
    n: u32,
) -> LabResult<()> {
    let Some(group) = db::get_group(db, group_id).await? else {
        return Ok(());
    };
    let Some(q) = group.quota.as_ref() else {
        return Ok(());
    };
    if q.max_running.is_none() && q.max_vcpus.is_none() && q.max_memory_mib.is_none() {
        return Ok(());
    }
    let machines = db::list_group_machines(db, group_id).await?;
    let active: Vec<&Machine> = machines
        .iter()
        .filter(|m| Some(m.id) != except && is_active(&m.state))
        .collect();
    let over = |what: String| LabError::Capacity {
        message: format!("this would go over group '{}' quota: {what}", group.name),
        hint: Some(
            "Stop a running machine in this group or ask an admin to raise the group's quota."
                .into(),
        ),
    };
    if let Some(max_running) = q.max_running {
        let total = active.len() as u32 + n;
        if total > max_running {
            return Err(over(format!(
                "{total} running machine(s) of {max_running} allowed"
            )));
        }
    }
    let n64 = u64::from(n);
    if let Some(max_vcpus) = q.max_vcpus {
        let cpu: u64 = active
            .iter()
            .map(|m| u64::from(m.resources.vcpus))
            .sum::<u64>()
            + u64::from(need.vcpus) * n64;
        if cpu > u64::from(max_vcpus) {
            return Err(over(format!("{cpu} vCPUs running of {max_vcpus} allowed")));
        }
    }
    if let Some(max_mem) = q.max_memory_mib {
        let mem: u64 =
            active.iter().map(|m| m.resources.memory_mib).sum::<u64>() + need.memory_mib * n64;
        if mem > max_mem {
            return Err(over(format!(
                "{} of memory running of {} allowed",
                gib(mem),
                gib(max_mem)
            )));
        }
    }
    Ok(())
}

/// Check owner running quotas, optional group quotas, and target node capacity before starting
/// a stopped or hibernated machine (or reverting to a running snapshot).
pub async fn check_can_run(st: &AppState, user: &CurrentUser, m: &Machine) -> LabResult<()> {
    let owner = db::get_user(&st.db, m.owner_id)
        .await?
        .ok_or_else(|| LabError::not_found("The machine's owner"))?;
    let owned = db::list_owned_machines(&st.db, owner.id).await?;
    check_running_quota(&owner, user, &owned, Some(m.id), &m.resources)?;
    if let Some(gid) = m.group_id {
        check_group_running_quota_n(&st.db, gid, Some(m.id), &m.resources, 1).await?;
    }
    let node = node_for_machine(st, m).await?;
    scheduler::admit_node(st, &node, m.resources.memory_mib, 1, 0, Some(m.id)).await
}

/// Uniform RAM/slot admission check on an available node supporting [`ProviderKind::Libvirt`].
pub async fn admit(st: &AppState, need_mib: u64, except: Option<Uuid>) -> LabResult<()> {
    admit_for(st, ProviderKind::Libvirt, need_mib, 1, except).await
}

/// Provider-aware admission control delegating to the unified per-node [`scheduler::admit_node`].
pub async fn admit_for(
    st: &AppState,
    provider: ProviderKind,
    need_mib: u64,
    count: u32,
    except: Option<Uuid>,
) -> LabResult<()> {
    let Some(node) = st.nodes.first_for_provider(provider) else {
        let kind_name = db::enc(&provider)?;
        return Err(LabError::backend(
            format!("No {kind_name} compute node is registered on this controller"),
            Some("Enroll a compatible lab-node worker and try again."),
        ));
    };
    scheduler::admit_node(st, &node, need_mib, count, 0, except).await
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
    /// Resolved `os_variant` (normalized to `"custom-iso"` for ISO boot, or inferred from a
    /// custom base image when omitted).
    pub os_variant: String,
    pub resources: Resources,
    /// Effective KVM hardware configuration (disk bus, Secure Boot, TPM).
    pub hardware: MachineHardwareConfig,
    /// Scheduled target node for each machine in the batch (length == `names.len()`).
    pub placements: Vec<PlacedNode>,
    pub network: String,
    pub expires_at: Option<time::OffsetDateTime>,
    pub custom: Option<crate::images::store::ImageRecord>,
    /// Resolved ready installer ISO when creating via "Boot from ISO".
    pub iso: Option<crate::images::store::ImageRecord>,
    /// Resolved ready `virtio-win` driver ISO when attached alongside an installer ISO.
    pub virtio_win: Option<crate::images::store::ImageRecord>,
    pub packs: Vec<crate::services::packs::ValidatedCreatePack>,
    pub network_condition: lab_core::NetworkCondition,
    pub thermal: Option<lab_core::ThermalConfig>,
    pub battery: Option<lab_core::BatteryConfig>,
    pub visibility: MachineVisibility,
    pub group_id: Option<Uuid>,
    pub group_name: Option<String>,
    pub tags: Vec<String>,
}

pub(crate) fn batch_capacity_error(fit: u32, count: u32, reason: LabError) -> LabError {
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

/// Collect candidate cache keys (SHA-256 hex digest and/or OCI reference) and approximate
/// uncached image size in GiB for scheduler cache-affinity scoring and disk admission.
async fn image_cache_hints(
    st: &AppState,
    os_variant: &str,
    custom: Option<&crate::images::store::ImageRecord>,
    iso: Option<&crate::images::store::ImageRecord>,
    virtio_win: Option<&crate::images::store::ImageRecord>,
) -> (Vec<String>, u64, Vec<String>) {
    let mut keys = Vec::new();
    let mut size_gib = 0u64;
    let mut labels = Vec::new();
    if let Some(iso_rec) = iso {
        for rec in std::iter::once(iso_rec).chain(virtio_win) {
            if let Some(sha) = rec.image.sha256.as_deref().filter(|s| !s.is_empty()) {
                keys.push(sha.to_owned());
            }
            if let Some(bytes) = rec.image.size_bytes {
                size_gib = size_gib.saturating_add(bytes.div_ceil(1 << 30));
            }
            labels.extend(rec.image.required_node_labels.iter().cloned());
        }
        return (keys, size_gib, labels);
    }
    if let Some(rec) = custom {
        if let Some(sha) = rec.image.sha256.as_deref().filter(|s| !s.is_empty()) {
            keys.push(sha.to_owned());
        }
        if let Some(bytes) = rec.image.size_bytes {
            size_gib = bytes.div_ceil(1 << 30);
        }
        labels.extend(rec.image.required_node_labels.iter().cloned());
        return (keys, size_gib, labels);
    }
    if let Some(entry) = crate::catalog::Catalog::embedded().os_entry(os_variant)
        && let Some(ref oci) = entry.source.oci
    {
        keys.push(oci.clone());
    }
    if let Ok(Some(golden)) =
        crate::images::store::find_image(&st.db, os_variant, ImageKind::Golden, ImageState::Ready)
            .await
    {
        if let Some(sha) = golden.image.sha256.as_deref().filter(|s| !s.is_empty()) {
            keys.push(sha.to_owned());
        }
        if let Some(bytes) = golden.image.size_bytes {
            size_gib = bytes.div_ceil(1 << 30);
        }
        labels.extend(golden.image.required_node_labels.iter().cloned());
    }
    (keys, size_gib, labels)
}

fn merge_required_labels(sources: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in sources {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !out.iter().any(|l| l.eq_ignore_ascii_case(trimmed)) {
            out.push(trimmed.to_owned());
        }
    }
    out
}

/// Validate a create request for `names` (single machine or batch), check quotas, image
/// availability, software packs, and schedule placements atomically across compute nodes.
pub async fn check_create(
    st: &AppState,
    user: &CurrentUser,
    req: &CreateMachineRequest,
    names: &[String],
) -> LabResult<CheckedCreate> {
    user.require_not_viewer()?;
    let count = names.len() as u32;
    let tags = validate_machine_tags(&req.tags)?;
    let requested_labels = validate_node_labels(&req.node_labels)?;
    let visibility = req.visibility.unwrap_or(MachineVisibility::Private);
    let (group_id, group_name) = if let Some(gid) = req.group_id {
        let group = db::get_group(&st.db, gid).await?.ok_or_else(|| {
            LabError::invalid(
                "Selected group does not exist",
                Some("Pick an existing group or leave group unset."),
            )
            .on_field("group_id")
        })?;
        if !user.is_admin() && !user.in_group(gid) {
            return Err(LabError::forbidden(
                format!(
                    "You must be a member of group '{}' to assign a machine to it",
                    group.name
                ),
                Some("Ask a group manager or admin to add you to the group."),
            ));
        }
        (Some(gid), Some(group.name))
    } else {
        if visibility == MachineVisibility::Group {
            return Err(LabError::invalid(
                "Group visibility requires selecting a group",
                Some("Pick a group_id or use private or everyone visibility."),
            )
            .on_field("group_id"));
        }
        (None, None)
    };
    if req.iso_image_id.is_some() && req.base_image_id.is_some() {
        return Err(LabError::invalid(
            "Choose either an installer ISO or a base image, not both",
            Some("Omit base_image_id when booting from iso_image_id."),
        )
        .on_field("iso_image_id"));
    }
    if req.iso_image_id.is_some() && req.os == OsFamily::MacOs {
        return Err(LabError::invalid(
            "Booting from an ISO is only supported for Linux and Windows machines",
            Some("Pick Linux or Windows when booting from an ISO."),
        )
        .on_field("os"));
    }
    if req.iso_image_id.is_some() && !req.packs.is_empty() {
        return Err(LabError::invalid(
            "Software packs can't be installed automatically during an interactive ISO boot",
            Some("Install software packs from the machine's Software tab after installing the OS."),
        )
        .on_field("packs"));
    }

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
        Some(c) => lab_core::network::normalize(c).map_err(|e| e.on_field("network_condition"))?,
    };
    let thermal = match &req.thermal {
        None => None,
        Some(t) => {
            let resolved =
                lab_core::thermal::resolve_set_request(&lab_core::ThermalConfig::disabled(), t)
                    .map_err(|e| e.on_field("thermal"))?;
            if resolved.enabled && req.os == OsFamily::MacOs {
                return Err(LabError::unsupported(
                    "Virtual thermal sensors are only supported on Linux KVM machines",
                ));
            }
            resolved.enabled.then_some(resolved)
        }
    };
    let want_thermal = thermal.as_ref().is_some_and(|t| t.enabled).then_some(true);
    let mut battery = crate::battery::resolve_initial_battery(req.os, req.battery.as_ref())?;
    let want_battery = battery.as_ref().is_some_and(|b| b.enabled).then_some(true);
    let require_wifi = crate::wifi::resolve_initial_wifi(req.os, req.wifi)?;

    let mut iso: Option<crate::images::store::ImageRecord> = None;
    let mut virtio_win: Option<crate::images::store::ImageRecord> = None;
    let mut custom: Option<crate::images::store::ImageRecord> = None;
    let os_variant = if let Some(iso_id) = req.iso_image_id {
        let iso_rec = st.images.check_iso(&st.db, iso_id).await?;
        iso = Some(iso_rec);
        let want_virtio = match req.attach_virtio_win {
            Some(v) => Some(v),
            None => (req.os == OsFamily::Windows).then_some(true),
        };
        if want_virtio == Some(true) {
            let ready_vw = crate::images::store::find_image(
                &st.db,
                "virtio-win",
                ImageKind::Iso,
                ImageState::Ready,
            )
            .await?;
            match (ready_vw, req.attach_virtio_win) {
                (Some(vw), _) => virtio_win = Some(vw),
                (None, Some(true)) => {
                    return Err(LabError::invalid(
                        "The VirtIO drivers disc (virtio-win) isn't in the image library yet",
                        Some("Download virtio-win on the Images page, or leave Attach VirtIO drivers unchecked."),
                    )
                    .on_field("attach_virtio_win"));
                }
                (None, _) => {}
            }
        }
        crate::images::CUSTOM_ISO_VARIANT.to_owned()
    } else if let Some(id) = req.base_image_id {
        let rec = st
            .images
            .check_custom(&st.db, &req.os, req.os_variant.trim(), id)
            .await?;
        let resolved_variant = rec.image.catalog_id.clone();
        custom = Some(rec);
        resolved_variant
    } else {
        validate_variant(&req.os_variant)?;
        st.images.check(&st.db, &req.os, &req.os_variant).await?;
        req.os_variant.clone()
    };

    let mut resources = resolve_resources(req)?;
    check_minimum(&os_variant, &resources)?;
    if let Some(c) = custom.as_ref().and_then(|r| r.image.custom.as_ref())
        && resources.disk_gib < c.disk_gib
    {
        resources.disk_gib = c.disk_gib;
    }

    // Resolve effective KVM hardware configuration with sensible OS/mode defaults.
    let hardware = if iso.is_some() {
        let default_bus = if req.os == OsFamily::Windows {
            DiskBus::Sata
        } else {
            DiskBus::Virtio
        };
        let default_win = req.os == OsFamily::Windows;
        MachineHardwareConfig {
            disk_bus: req.disk_bus.unwrap_or(default_bus),
            secure_boot: Some(req.secure_boot.unwrap_or(default_win)),
            tpm: Some(req.tpm.unwrap_or(default_win)),
            thermal_sensors: want_thermal,
            battery: want_battery,
        }
    } else if let Some(base_hw) = custom
        .as_ref()
        .and_then(|r| r.image.custom.as_ref())
        .and_then(|c| c.hardware.as_ref())
    {
        MachineHardwareConfig {
            disk_bus: req.disk_bus.unwrap_or(base_hw.disk_bus),
            secure_boot: req.secure_boot.or(base_hw.secure_boot),
            tpm: req.tpm.or(base_hw.tpm),
            thermal_sensors: want_thermal.or(base_hw.thermal_sensors),
            battery: want_battery.or(base_hw.battery),
        }
    } else {
        MachineHardwareConfig {
            disk_bus: req.disk_bus.unwrap_or(DiskBus::Virtio),
            secure_boot: req.secure_boot,
            tpm: req.tpm,
            thermal_sensors: want_thermal,
            battery: want_battery,
        }
    };
    if hardware.battery == Some(true) && battery.is_none() {
        battery = Some(lab_core::BatteryConfig::default_enabled());
    }

    // 1. Check owner quotas up front (supporting partial batch fit hints).
    let owned = db::list_owned_machines(&st.db, user.0.id).await?;
    let quota_fits = |n: u32| -> LabResult<()> {
        let disk = Resources {
            disk_gib: resources.disk_gib * u64::from(n),
            ..resources.clone()
        };
        check_disk_quota(&user.0, user, &owned, &disk)?;
        check_running_quota_n(&user.0, user, &owned, None, &resources, n)
    };
    if let Err(e) = quota_fits(count) {
        if count == 1 || !matches!(e, LabError::Capacity { .. }) {
            return Err(e);
        }
        let mut fit = 0;
        let mut reason = e;
        for n in (1..count).rev() {
            match quota_fits(n) {
                Ok(()) => {
                    fit = n;
                    break;
                }
                Err(e) => reason = e,
            }
        }
        if fit + 1 < count {
            reason = quota_fits(fit + 1).err().unwrap_or(reason);
        }
        return Err(batch_capacity_error(fit, count, reason));
    }

    if let Some(gid) = group_id {
        check_group_disk_quota(&st.db, gid, resources.disk_gib * u64::from(count), None).await?;
        check_group_running_quota_n(&st.db, gid, None, &resources, count).await?;
    }

    // 2. Validate packs upfront (including visibility for `user`) so their `required_node_labels`
    //    feed into node selection.
    let packs =
        crate::services::packs::check_create_packs_for_user(st, user, req.os, &req.packs).await?;

    // 3. Schedule target node(s) atomically (filtered by OS, draining, schedulable, net_* caps,
    //    required_node_labels, isolated-group pinning, uniform per-node admission, cache affinity,
    //    and batch spread).
    let (image_cache_keys, uncached_image_gib, image_labels) = image_cache_hints(
        st,
        &os_variant,
        custom.as_ref(),
        iso.as_ref(),
        virtio_win.as_ref(),
    )
    .await;
    let pack_labels = packs
        .iter()
        .flat_map(|p| p.pack.required_node_labels.iter().cloned());
    let required_node_labels = merge_required_labels(
        requested_labels
            .into_iter()
            .chain(image_labels)
            .chain(pack_labels),
    );
    let placements = scheduler::select_nodes(
        st,
        &PlacementRequest {
            os: req.os,
            resources: &resources,
            requested_node_id: req.node_id.as_deref(),
            network_condition: &network_condition,
            owner_id: user.0.id,
            image_cache_keys,
            uncached_image_gib,
            required_node_labels,
            require_wifi,
            count,
        },
    )
    .await?;

    // Local fake provider fallback (no remote capacity reported): keep controller disk guard.
    let local_non_tart_count = placements
        .iter()
        .filter(|p| {
            p.kind != ProviderKind::Tart
                && st
                    .nodes
                    .get(&p.node_id)
                    .is_some_and(|h| h.capacity().is_none())
        })
        .count() as u64;
    if local_non_tart_count > 0 {
        let what = if count == 1 {
            format!("A new machine ({})", names[0])
        } else {
            format!("{count} new machines")
        };
        st.storage.require_space_as(
            lab_core::StorageKind::Data,
            crate::storage::CLONE_NEED_BYTES * local_non_tart_count,
            &what,
            user.is_admin(),
        )?;
    }

    Ok(CheckedCreate {
        os_variant,
        resources,
        hardware,
        placements,
        network,
        expires_at,
        custom,
        iso,
        virtio_win,
        packs,
        network_condition,
        thermal,
        battery,
        visibility,
        group_id,
        group_name,
        tags,
    })
}
