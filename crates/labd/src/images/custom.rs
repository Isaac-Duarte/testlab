//! WP-21: base images made from machines ("custom" images, ADR-0004).
//!
//! A Windows machine becomes a base image in one job, and survives it:
//!
//! 1. a safety snapshot of the machine ([`SAFETY_SNAPSHOT`]; with its memory if it runs, so
//!    the ControlUp agent installed with ONLYSTARTONBOOT never starts on it),
//! 2. if it was stopped, it is started and the job waits for the guest agent,
//! 3. sysprep `/generalize /oobe /shutdown` with the same answer file catalog golden images
//!    use, so clones get the seed-disc first boot (host name, local account and password,
//!    sign-in, RDP, guest agent) exactly like clones of a catalog image,
//! 4. the shut-down disk is flattened into one independent qcow2 in `images/golden/`
//!    (no backing file: the catalog image it came from can be deleted or rebuilt),
//! 5. the machine goes back to the safety snapshot (running again if it was) and the
//!    snapshot is deleted.
//!
//! A failure or cancel after step 1 puts the machine back the same way and removes the
//! image row and file. If even that fails, the snapshot is kept and the error says so.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use lab_core::{
    AgentState, CustomImageInfo, Image, ImageKind, ImageState, Job, JobKind, LabError, LabResult,
    Machine, MachineState, MakeImageRequest, OsFamily, Provider, StorageKind, User,
};
use uuid::Uuid;

use super::golden::{self, ps};
use super::seed;
use super::store::{self, ImageRecord};
use crate::catalog::InstallMethod;
use crate::db;
use crate::jobs::JobCtx;
use crate::services::machines::{admit, provider_for, refresh_state};
use crate::state::AppState;

/// The snapshot the job takes first and goes back to at the end.
pub const SAFETY_SNAPSHOT: &str = "before-base-image";
const SAFETY_DESCRIPTION: &str =
    "Taken while making a base image; Testlab goes back to it and deletes it when done";
/// First line of the sysprep script (the fake provider shuts down on it).
pub const SYSPREP_MARKER: &str = "# testlab: sysprep for a base image";

pub const MAKE_STEPS: [&str; 6] = [
    "Checking the machine",
    "Taking a safety snapshot",
    "Waiting for Windows",
    "Generalizing Windows with sysprep",
    "Saving the base image",
    "Putting the machine back",
];

/// Rough minutes for the whole job (shown before it starts).
pub const TYPICAL_MINUTES: u32 = 15;

pub fn make_steps() -> Vec<String> {
    MAKE_STEPS.iter().map(|s| (*s).to_owned()).collect()
}

pub fn validate_name(raw: &str) -> LabResult<String> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
        return Err(LabError::invalid(
            format!("\"{name}\" isn't a valid image name"),
            Some("Use 1-64 characters, like \"Win11 + Office\"."),
        ));
    }
    Ok(name.to_owned())
}

pub fn validate_description(raw: &str) -> LabResult<String> {
    let d = raw.trim();
    if d.chars().count() > 500 {
        return Err(LabError::invalid(
            "The description is longer than 500 characters",
            Some("Shorten it."),
        ));
    }
    Ok(d.to_owned())
}

struct Plan {
    image_id: Uuid,
    name: String,
    m: Machine,
    was_running: bool,
    by: User,
    dest: PathBuf,
    timeouts: golden::BuildTimeouts,
    ready_timeout: Duration,
}

/// Check everything, add the pending image row and submit the job. The caller checked that
/// `by` may manage `m` (its owner or an admin).
pub async fn start(
    st: &AppState,
    by: &User,
    m: Machine,
    req: &MakeImageRequest,
) -> LabResult<(Image, Job)> {
    let lib = st.images.library().ok_or_else(|| {
        LabError::unsupported("Making base images (this labd runs without an image library)")
    })?;
    crate::services::machines::not_archived(&m)?;
    if m.os != OsFamily::Windows {
        return Err(LabError::invalid(
            format!("{} machines can't become base images yet", os_name(m.os)),
            Some("Only Windows machines can, for now."),
        ));
    }
    let entry = lib
        .catalog_def()
        .os_entry(&m.os_variant)
        .filter(|o| o.install == InstallMethod::Autounattend)
        .ok_or_else(|| {
            LabError::invalid(
                format!("{} wasn't made from a Windows base image in Testlab", m.name),
                Some("Only machines created from a Windows catalog or custom image can become base images."),
            )
        })?;
    let was_running = match m.state {
        MachineState::Running => true,
        MachineState::Stopped => false,
        other => {
            return Err(LabError::conflict(
                format!("{} is {}", m.name, db::enc(&other)?),
                Some("Start or stop it first, then try again."),
            ));
        }
    };
    st.jobs.ensure_idle(m.id)?;
    let name = validate_name(&req.name)?;
    let description = validate_description(&req.description)?;
    if store::custom_name_taken(&st.db, &name, None).await? {
        return Err(LabError::invalid(
            format!("There's already a base image called \"{name}\""),
            Some("Pick a different name."),
        ));
    }
    let provider = provider_for(st, &m.provider)?;
    if provider
        .snapshots(&m.backend_ref)
        .await?
        .iter()
        .any(|s| s.name == SAFETY_SNAPSHOT)
    {
        return Err(LabError::conflict(
            format!(
                "{} still has the \"{SAFETY_SNAPSHOT}\" snapshot from an earlier attempt",
                m.name
            ),
            Some(
                "Go back to it if the machine doesn't work as before, or delete it; then try again.",
            ),
        ));
    }
    // Room for the flattened image, plus the machine's memory in the safety snapshot.
    let image_bytes = provider.export_size(&m.backend_ref).await?;
    let memory = if was_running {
        m.resources.memory_mib << 20
    } else {
        0
    };
    st.storage.require_space(
        StorageKind::Data,
        image_bytes + memory,
        &format!("Making the base image \"{name}\""),
    )?;
    if !was_running {
        admit(st, m.resources.memory_mib, Some(m.id)).await?;
    }

    let image_id = Uuid::new_v4();
    let dest = lib
        .images_dir()
        .join("golden")
        .join(format!("custom-{image_id}.qcow2"));
    let agent = (m.agent_state == AgentState::Installed).then_some(());
    // Installed with Start on first boot and not restarted since: clones register as their
    // own devices. Otherwise the agent already started (registered) on this machine. A
    // stopped machine boots for sysprep, and the agent starts then.
    let first_boot = match agent {
        Some(()) => Some(was_running && crate::agent::start_on_boot(&st.db, m.id).await?),
        None => None,
    };
    let image = Image {
        id: image_id,
        catalog_id: entry.id.clone(),
        kind: ImageKind::Golden,
        name: name.clone(),
        path: dest.to_string_lossy().into_owned(),
        state: ImageState::Pending,
        size_bytes: None,
        sha256: None,
        managed: true,
        used_by: 0,
        used_by_names: vec![],
        job_id: None,
        error: None,
        created_at: db::now(),
        custom: Some(CustomImageInfo {
            description,
            os: m.os,
            created_by: by.id,
            created_by_login: by.login.clone(),
            source_machine_id: m.id,
            source_machine_name: m.name.clone(),
            disk_gib: m.resources.disk_gib,
            agent_profile_id: agent.and(m.agent_profile_id),
            agent_version: agent.and(m.agent_version.clone()),
            agent_first_boot: first_boot,
        }),
    };
    store::insert_image(
        &st.db,
        &ImageRecord {
            image: image.clone(),
            source_url: None,
            built_from: None,
        },
    )
    .await?;
    let plan = Plan {
        image_id,
        name: name.clone(),
        m: m.clone(),
        was_running,
        by: by.clone(),
        dest,
        timeouts: lib.timeouts.clone(),
        ready_timeout: Duration::from_secs(st.config.ready_timeout_secs),
    };
    let st2 = st.clone();
    let job = st
        .jobs
        .submit_with_steps(
            JobKind::MakeImage,
            Some(m.id),
            by.id,
            format!("Waiting to make the base image \"{name}\""),
            make_steps(),
            move |ctx| async move {
                tokio::spawn(run(st2, ctx, plan)).await.map_err(|e| {
                    LabError::backend(format!("the job stopped unexpectedly: {e}"), None)
                })?
            },
        )
        .await;
    let job = match job {
        Ok(j) => j,
        Err(e) => {
            store::delete_image(&st.db, image_id).await?;
            return Err(e);
        }
    };
    store::set_image_job(&st.db, image_id, job.id).await?;
    // The image as accepted (pending), not re-read: the job may already have moved it on.
    let mut image = image;
    image.job_id = Some(job.id);
    Ok((image, job))
}

fn os_name(os: OsFamily) -> &'static str {
    match os {
        OsFamily::Windows => "Windows",
        OsFamily::Linux => "Linux",
        OsFamily::ChromeOs => "ChromeOS",
        OsFamily::MacOs => "macOS",
    }
}

fn cancelled() -> LabError {
    LabError::conflict("Making the base image was cancelled", None)
}

/// Where the job got to, for cleanup.
#[derive(Default)]
struct Progress {
    snapshot: bool,
}

async fn run(st: AppState, ctx: JobCtx, p: Plan) -> LabResult<()> {
    let provider = provider_for(&st, &p.m.provider)?;
    let mut prog = Progress::default();
    let started = Instant::now();
    let result = make(&st, &ctx, &provider, &p, &mut prog).await;
    match result {
        Ok(()) => {
            ctx.log(format!(
                "Base image \"{}\" ready after {} min",
                p.name,
                started.elapsed().as_secs().div_ceil(60)
            ))
            .await?;
            db::audit(
                &st.db,
                Some(&p.by),
                "image.create_from_machine.done",
                "image",
                Some(p.image_id.to_string()),
                serde_json::json!({ "name": p.name, "machine": p.m.name }),
            )
            .await?;
            Ok(())
        }
        Err(e) => {
            let _ = ctx.log(format!("FAILED: {e}")).await;
            let _ = tokio::fs::remove_file(part_path(&p.dest)).await;
            remove_image_file(&p.dest).await;
            let _ = store::delete_image(&st.db, p.image_id).await;
            let e = if prog.snapshot {
                match put_back(&st, &ctx, &provider, &p).await {
                    Ok(()) => e,
                    Err(e2) => LabError::backend(
                        format!("{e}. Putting {} back failed too: {e2}", p.m.name),
                        Some(&format!(
                            "Go back to its \"{SAFETY_SNAPSHOT}\" snapshot on the Snapshots tab, then delete that snapshot."
                        )),
                    ),
                }
            } else {
                e
            };
            let _ = refresh_state(&st, &provider, &p.m, MachineState::Unknown).await;
            Err(e)
        }
    }
}

fn part_path(dest: &Path) -> PathBuf {
    dest.with_extension("qcow2.part")
}

async fn remove_image_file(dest: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = tokio::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o644)).await;
    let _ = tokio::fs::remove_file(dest).await;
}

async fn make(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    p: &Plan,
    prog: &mut Progress,
) -> LabResult<()> {
    let vm = p.m.backend_ref.as_str();
    let token = ctx.cancellation().clone();
    let check = || {
        if token.is_cancelled() {
            Err(cancelled())
        } else {
            Ok(())
        }
    };

    // 0. The machine is still as it was when the job was asked for.
    ctx.time_as(crate::estimates::MAKE_IMAGE, p.m.os_variant.clone());
    ctx.step(0, None).await?;
    let state = provider.state(vm).await?;
    if state != MachineState::Running && state != MachineState::Stopped {
        return Err(LabError::conflict(
            format!("{} is {}", p.m.name, db::enc(&state)?),
            Some("Start or stop it, then try again."),
        ));
    }
    let running = state == MachineState::Running;
    ctx.log(format!(
        "{} is {}: {}",
        p.m.name,
        if running { "running" } else { "stopped" },
        if running {
            "the safety snapshot keeps its memory, so it comes back running"
        } else {
            "it is started for sysprep and stopped again afterwards"
        }
    ))
    .await?;
    if running != p.was_running {
        ctx.log("(its state changed since the request; going by the current one)")
            .await?;
    }
    check()?;

    // 1. Safety snapshot.
    ctx.step(1, None).await?;
    provider
        .snapshot(vm, SAFETY_SNAPSHOT, SAFETY_DESCRIPTION)
        .await?;
    prog.snapshot = true;
    db::record_snapshot(&st.db, p.m.id, SAFETY_SNAPSHOT, &p.by.login).await?;
    check()?;

    // 2. Windows running, guest agent answering.
    ctx.step(2, None).await?;
    if !running {
        provider.start(vm).await?;
        let _ = refresh_state(st, provider, &p.m, MachineState::Running).await;
    }
    let started = Instant::now();
    loop {
        // Ready once the guest agent answers and Windows setup has finished: a machine
        // created moments ago may still be in its own first-boot setup, and sysprep must not
        // run then.
        let query = [
            "/c".to_owned(),
            r"reg query HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Setup\State /v ImageState"
                .to_owned(),
        ];
        let answer = provider
            .exec(
                vm,
                r"C:\Windows\System32\cmd.exe",
                &query,
                Some(Duration::from_secs(20)),
            )
            .await;
        if answer.is_ok_and(|out| setup_finished(&out.stdout)) {
            break;
        }
        if started.elapsed() > p.ready_timeout {
            return Err(LabError::backend(
                format!(
                    "Windows didn't finish starting up (guest agent and setup) within {} minutes",
                    p.ready_timeout.as_secs() / 60
                ),
                Some("Open the machine's console to see where it is stuck, then try again."),
            ));
        }
        check()?;
        tokio::time::sleep(p.timeouts.poll).await;
    }
    check()?;

    // 3. sysprep.
    ctx.step(3, None).await?;
    let out = ps(
        provider,
        vm,
        &sysprep_script(),
        Duration::from_secs(10 * 60),
    )
    .await?;
    for l in out.stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        ctx.log(l.to_owned()).await?;
    }
    match out.exit_code {
        0 => {}
        4 => {
            return Err(LabError::conflict(
                "Windows has updates waiting for a restart, so sysprep can't run",
                Some("Restart the machine, let the updates finish, then try again."),
            ));
        }
        c => {
            return Err(LabError::backend(
                format!("sysprep couldn't start (exit {c}): {}", out.stdout.trim()),
                Some("Read the job log; check the machine was made from a Testlab base image."),
            ));
        }
    }
    let started = Instant::now();
    let mut gone = 0;
    loop {
        if provider.state(vm).await? == MachineState::Stopped {
            break;
        }
        // sysprep stops on an error without shutting down (and may stay open): its log says
        // so. Notice that early and say why.
        if started.elapsed() > Duration::from_secs(20)
            && let Some(why) = sysprep_failure(provider, vm).await
        {
            log_sysprep_errors(ctx, provider, vm).await;
            return Err(LabError::backend(
                format!("sysprep stopped with an error instead of shutting Windows down: {why}"),
                Some(
                    "Read the sysprep log lines in the job log. Fix that in the machine (it is put back as it was), then try again.",
                ),
            ));
        }
        if started.elapsed() > Duration::from_secs(60) {
            let tl = [
                "/c".to_owned(),
                r#"tasklist /NH /FI "IMAGENAME eq sysprep.exe""#.to_owned(),
            ];
            match provider
                .exec(
                    vm,
                    r"C:\Windows\System32\cmd.exe",
                    &tl,
                    Some(Duration::from_secs(20)),
                )
                .await
            {
                Ok(o)
                    if o.exit_code == 0
                        && !o.stdout.to_ascii_lowercase().contains("sysprep.exe") =>
                {
                    gone += 1
                }
                _ => gone = 0,
            }
            if gone >= 3 {
                log_sysprep_errors(ctx, provider, vm).await;
                return Err(LabError::backend(
                    "sysprep stopped with an error instead of shutting Windows down",
                    Some(
                        "Read the sysprep log lines in the job log. A common cause is a Store app installed or updated for one user only.",
                    ),
                ));
            }
        }
        if started.elapsed() > p.timeouts.sysprep {
            log_sysprep_errors(ctx, provider, vm).await;
            return Err(LabError::backend(
                format!(
                    "sysprep didn't shut Windows down within {} minutes",
                    p.timeouts.sysprep.as_secs() / 60
                ),
                Some("Read the sysprep log lines in the job log."),
            ));
        }
        let frac = (started.elapsed().as_secs_f32() / 300.0).min(0.95);
        ctx.update(
            format!(
                "{} ({} min so far, usually 2-5)",
                MAKE_STEPS[3],
                started.elapsed().as_secs() / 60
            ),
            Some((3.0 + frac) / MAKE_STEPS.len() as f32),
        )
        .await?;
        check()?;
        tokio::time::sleep(p.timeouts.poll).await;
    }
    ctx.log(format!(
        "sysprep shut Windows down after {} min",
        started.elapsed().as_secs().div_ceil(60)
    ))
    .await?;
    check()?;

    // 4. Flatten into an independent image (not cancellable midway: the copy runs to the end).
    ctx.step(4, None).await?;
    let part = part_path(&p.dest);
    let _ = tokio::fs::remove_file(&part).await;
    let (report, reporting) = crate::services::archive::reporter(ctx, 4, MAKE_STEPS.len());
    let flattened = provider.flatten_disk(vm, &part, &report).await;
    reporting.finish().await;
    let size = flattened?;
    tokio::fs::rename(&part, &p.dest)
        .await
        .map_err(|e| LabError::backend(format!("can't move the image into place: {e}"), None))?;
    golden::make_read_only(&p.dest).await?;
    // The host path goes to the journal only: the job log is for people.
    tracing::info!(image = %p.image_id, path = %p.dest.display(), bytes = size, "base image saved");
    ctx.log(format!(
        "Saved the base image ({:.1} GB)",
        size as f64 / 1e9
    ))
    .await?;
    check()?;

    // 5. The machine back as it was.
    ctx.step(5, None).await?;
    put_back(st, ctx, provider, p).await?;
    prog.snapshot = false;
    store::set_image_result(
        &st.db,
        p.image_id,
        ImageState::Ready,
        Some(size),
        None,
        None,
    )
    .await?;
    ctx.update(format!("Base image \"{}\" is ready", p.name), Some(1.0))
        .await
}

/// Go back to the safety snapshot (running again if it was taken running) and delete it.
async fn put_back(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    p: &Plan,
) -> LabResult<()> {
    let vm = p.m.backend_ref.as_str();
    if provider.state(vm).await.ok() == Some(MachineState::Running) {
        let _ = provider.stop(vm, true).await;
    }
    provider.revert(vm, SAFETY_SNAPSHOT).await?;
    provider.delete_snapshot(vm, SAFETY_SNAPSHOT).await?;
    db::forget_snapshot(&st.db, p.m.id, SAFETY_SNAPSHOT).await?;
    let m = refresh_state(st, provider, &p.m, MachineState::Unknown).await?;
    // WP-15: the safety snapshot's definition has the network it was taken with.
    crate::netcond::after_boot(st, p.m.id, Some(ctx), true).await;
    let _ = ctx
        .log(format!(
            "{} is back as it was ({})",
            p.m.name,
            db::enc(&m.state)?
        ))
        .await;
    if m.state == MachineState::Running {
        // Its clock stood still while it was away.
        let args = ["/resync".to_owned(), "/nowait".to_owned()];
        let _ = provider
            .exec(
                vm,
                r"C:\Windows\System32\w32tm.exe",
                &args,
                Some(Duration::from_secs(20)),
            )
            .await;
    }
    Ok(())
}

/// sysprep's log says it gave up: the first error worth showing, else a generic reason.
async fn sysprep_failure(provider: &Arc<dyn Provider>, vm: &str) -> Option<String> {
    let args = [
        "/c".to_owned(),
        r"type C:\Windows\System32\Sysprep\Panther\setupact.log".to_owned(),
    ];
    let o = provider
        .exec(
            vm,
            r"C:\Windows\System32\cmd.exe",
            &args,
            Some(Duration::from_secs(30)),
        )
        .await
        .ok()?;
    sysprep_failure_in(&o.stdout)
}

fn sysprep_failure_in(log: &str) -> Option<String> {
    let failed = log.lines().any(|l| {
        l.contains("SYSPRP")
            && (l.contains("halting sysprep execution") || l.contains("Hit failure"))
    });
    if !failed {
        return None;
    }
    let first = log
        .lines()
        .filter(|l| l.contains(", Error") && l.contains("SYSPRP"))
        .map(|l| l.split("SYSPRP").nth(1).unwrap_or(l).trim().to_owned())
        .next()
        .unwrap_or_else(|| "see the job log".to_owned());
    Some(first)
}

async fn log_sysprep_errors(ctx: &JobCtx, provider: &Arc<dyn Provider>, vm: &str) {
    for f in [
        r"C:\Windows\System32\Sysprep\Panther\setuperr.log",
        r"C:\Windows\System32\Sysprep\Panther\setupact.log",
    ] {
        let args = ["/c".to_owned(), "type".to_owned(), f.to_owned()];
        if let Ok(o) = provider
            .exec(
                vm,
                r"C:\Windows\System32\cmd.exe",
                &args,
                Some(Duration::from_secs(30)),
            )
            .await
            && o.exit_code == 0
        {
            let lines: Vec<&str> = o.stdout.lines().collect();
            let tail = &lines[lines.len().saturating_sub(40)..];
            let _ = ctx.log(format!("--- {f} (last lines) ---")).await;
            for l in tail {
                let _ = ctx.log((*l).to_owned()).await;
            }
        }
    }
}

fn b64(s: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(s.as_bytes())
}

/// Windows has finished its own setup (`ImageState` is `IMAGE_STATE_COMPLETE`). An answer
/// without the value (older builds, the fake provider) counts as finished.
fn setup_finished(reg_query: &str) -> bool {
    !reg_query.contains("IMAGE_STATE_") || reg_query.contains("IMAGE_STATE_COMPLETE")
}

/// Runs in the machine: put this labd's clone first-boot files in place (the same ones a
/// catalog golden build bakes in), clear what blocks or confuses sysprep, start
/// `sysprep /generalize /oobe /shutdown`. Exit 4: updates wait for a restart.
pub fn sysprep_script() -> String {
    format!(
        r#"{SYSPREP_MARKER}
$ErrorActionPreference = 'SilentlyContinue'
$ProgressPreference = 'SilentlyContinue'
Stop-Process -Name sysprep -Force
foreach ($k in 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending',
               'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsUpdate\Auto Update\RebootRequired') {{
    if (Test-Path $k) {{ 'Windows has updates waiting for a restart'; exit 4 }}
}}
# The clone first-boot files (see labd's golden build): sysprep's answer file, the script it
# runs early in each clone's first boot, and the script that grows C: at the end of setup.
New-Item -ItemType Directory -Force -Path 'C:\Windows\Setup\Scripts' | Out-Null
[IO.File]::WriteAllBytes('C:\Windows\System32\Sysprep\testlab-generalize.xml', [Convert]::FromBase64String('{generalize}'))
[IO.File]::WriteAllBytes('C:\Windows\Setup\Scripts\testlab-specialize.ps1', [Convert]::FromBase64String('{bootstrap}'))
$grow = 'powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "$s = Get-PartitionSupportedSize -DriveLetter C; if ($s.SizeMax -gt (Get-Partition -DriveLetter C).Size + 1MB) {{ Resize-Partition -DriveLetter C -Size $s.SizeMax }}" > C:\Windows\Temp\testlab-clone.log 2>&1'
Set-Content -Path 'C:\Windows\Setup\Scripts\SetupComplete.cmd' -Value $grow -Encoding Ascii
# Leftovers of this machine's own first boot.
Remove-Item -Force -Path 'C:\Windows\Panther\unattend.xml', 'C:\Windows\Panther\autounattend.xml', 'C:\Windows\Panther\Unattend\*', 'C:\Windows\System32\Sysprep\unattend.xml'
Remove-ItemProperty -Path 'HKLM:\SYSTEM\Setup' -Name UnattendFile
Remove-Item -Force -Path 'C:\Windows\System32\Sysprep\Panther\setupact.log', 'C:\Windows\System32\Sysprep\Panther\setuperr.log'
# Sign everyone out: a Store app can't be removed for a signed-in user (it stays "pending
# removal" and sysprep still refuses it). The safety snapshot brings the session back.
foreach ($line in @(query session 2>$null)) {{
    if ($line -match '\s(\d+)\s+(Active|Disc)') {{
        if ([int]$Matches[1] -gt 0) {{ logoff $Matches[1]; "Signed out session $($Matches[1]) (Store apps can't be removed while it's signed in)" }}
    }}
}}
Start-Sleep -Seconds 10
# Store apps installed or updated for one user but not provisioned for all make sysprep fail.
# Get-AppxProvisionedPackage names bundles (..._neutral_~_..., with a bundle version such as
# Calculator 2021.x for package 11.x), which never equal an installed package's full name:
# comparing those flagged ~40 inbox apps (Notepad, Calculator, Terminal...) and removed them.
# AppxProvisioning.xml lists the provisioned packages' own full names.
$prov = @{{}}
$x = "$env:ProgramData\Microsoft\Windows\AppxProvisioning.xml"
if (Test-Path $x) {{ foreach ($p in ([xml](Get-Content -Raw $x)).AppxProvisionList.Provisioned.Package) {{ $prov[$p.FullName] = 1 }} }}
Get-AppxProvisionedPackage -Online | ForEach-Object {{ $prov["$($_.DisplayName)_$($_.Version)"] = 1 }}
Get-AppxPackage -AllUsers | Where-Object {{
    -not $_.NonRemovable -and -not $_.IsFramework -and $_.SignatureKind -eq 'Store' -and
    -not $prov.ContainsKey($_.PackageFullName) -and -not $prov.ContainsKey("$($_.Name)_$($_.Version)")
}} | ForEach-Object {{
    try {{
        Remove-AppxPackage -Package $_.PackageFullName -AllUsers -ErrorAction Stop
        "Removed Store app $($_.Name) (installed for one user only; sysprep refuses those)"
    }} catch {{
        "Couldn't remove Store app $($_.Name): $($_.Exception.Message)"
    }}
}}
Start-Process -FilePath 'C:\Windows\System32\Sysprep\sysprep.exe' -ArgumentList '/generalize', '/oobe', '/shutdown', '/quiet', '/mode:vm', '/unattend:C:\Windows\System32\Sysprep\testlab-generalize.xml'
'sysprep started'
"#,
        generalize = b64(seed::WIN_GENERALIZE_UNATTEND),
        bootstrap = b64(seed::WIN_SPECIALIZE_BOOTSTRAP),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_state() {
        assert!(setup_finished(""));
        assert!(setup_finished(
            "    ImageState    REG_SZ    IMAGE_STATE_COMPLETE"
        ));
        assert!(!setup_finished(
            "    ImageState    REG_SZ    IMAGE_STATE_UNDEPLOYABLE"
        ));
        assert!(!setup_finished(
            "    ImageState    REG_SZ    IMAGE_STATE_SPECIALIZE_RESEAL_TO_OOBE"
        ));
    }

    #[test]
    fn sysprep_log_failures() {
        assert_eq!(sysprep_failure_in(""), None);
        assert_eq!(
            sysprep_failure_in("2026-12-08 19:24:43, Info  SYSPRP Shutting down SysPrep log"),
            None
        );
        let log = "2026-12-08 19:24:43, Error                 SYSPRP Package Microsoft.RawImageExtension_2.5.24.0_x64__8wekyb3d8bbwe was installed for a user, but not provisioned for all users. This package will not function properly in the sysprep image.\n\
                   2026-12-08 19:24:43, Error      [0x0f0070] SYSPRP RunDlls:An error occurred while running registry sysprep DLLs, halting sysprep execution. dwRet = 0x3cf2";
        let why = sysprep_failure_in(log).unwrap();
        assert!(
            why.starts_with("Package Microsoft.RawImageExtension"),
            "{why}"
        );
    }

    #[test]
    fn names() {
        assert_eq!(
            validate_name("  Win11 + Office ").unwrap(),
            "Win11 + Office"
        );
        assert!(validate_name("").is_err());
        assert!(validate_name(&"x".repeat(65)).is_err());
        assert!(validate_name("a\nb").is_err());
        assert!(validate_description(&"d".repeat(501)).is_err());
    }

    #[test]
    fn sysprep_script_fits_one_command_line() {
        let s = sysprep_script();
        assert!(s.starts_with(SYSPREP_MARKER));
        assert!(s.contains("/generalize"));
        // powershell -EncodedCommand: UTF-16LE + base64, under Windows' 32767-char limit.
        assert!(
            golden::encoded(&s).len() < 30_000,
            "{}",
            golden::encoded(&s).len()
        );
    }
}
