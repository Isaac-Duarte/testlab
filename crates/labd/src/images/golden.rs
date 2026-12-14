//! Golden-image builds. Windows: unattended install from the registered ISO into a
//! `tl-golden-*` VM (q35, UEFI + Secure Boot, TPM 2.0, Hyper-V, virtio, VNC: the normal
//! Windows template), audit mode runs our setup script (virtio drivers, guest agent, RDP,
//! OpenSSH, no sleep), then sysprep /generalize /oobe /shutdown. The VM's disk is copied
//! into `<data_dir>/images/golden/` and made read-only; the VM is deleted.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use lab_core::{
    CreateSpec, ImageState, LabError, LabResult, MachineState, OsFamily, Provider, ProviderKind,
    Resources,
};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use super::seed;
use super::store::{self, ImageRecord};
use crate::catalog::OsEntry;
use crate::jobs::JobCtx;
use crate::state::AppState;

/// Prefix of build VMs (never adopted as machines by the reconciler).
pub const GOLDEN_PREFIX: &str = "tl-golden-";

pub const BUILD_RESOURCES: Resources = Resources {
    vcpus: 4,
    memory_mib: 8192,
    disk_gib: 64,
};

const CMD: &str = r"C:\Windows\System32\cmd.exe";
pub const POWERSHELL: &str = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
const SETUP_DONE: &str = r"C:\Windows\Temp\testlab-setup.done";
const SETUP_LOG: &str = r"C:\Windows\Temp\testlab-setup.log";
/// Non-activating key sent during Step 3 to answer UEFI `cdboot.efi`'s
/// "Press any key to boot from CD or DVD..." prompt (`ConIn->ReadKeyStroke`).
///
/// Do NOT send `ENTER` (28), `SPACE` (57), or `ESC` (1): once Windows 11 Setup
/// advances past `cdboot.efi` into the unattended "Installing Windows" screen,
/// default keyboard focus lands on `[ Cancel ]`, so late `Enter`/`Space`/`Esc`
/// presses abort installation and reboot the build VM before anything is written
/// to disk.
const BOOT_PROMPT_KEY: u32 = lab_core::keymap::code::DOWN;
const BOOT_PROMPT_PRESSES: usize = 20;

/// Timeouts of the slow steps.
#[derive(Debug, Clone)]
pub struct BuildTimeouts {
    pub install: Duration,
    /// The setup script. It gives OpenSSH Server [`SSH_BUDGET_MIN`] minutes, and the rest
    /// takes 5-10 minutes on a busy host.
    pub setup: Duration,
    pub sysprep: Duration,
    pub poll: Duration,
    /// How often a long step says it is still working (in the job log).
    pub heartbeat: Duration,
    /// Delay between repeated key presses to answer "Press any key to boot from CD".
    pub boot_key_interval: Duration,
}

impl Default for BuildTimeouts {
    fn default() -> Self {
        Self {
            install: Duration::from_mins(90),
            setup: Duration::from_hours(1),
            sysprep: Duration::from_mins(30),
            poll: Duration::from_secs(10),
            heartbeat: Duration::from_secs(60),
            boot_key_interval: Duration::from_millis(750),
        }
    }
}

/// Minutes the setup script gives the OpenSSH Server download (`$sshMinutes` in
/// win-setup.ps1) before it gives up on it and carries on.
pub const SSH_BUDGET_MIN: u64 = 30;

/// Due once every `every` (first after `every`): for "still working" lines in long steps.
pub(crate) struct Heartbeat {
    every: Duration,
    last: Instant,
}

impl Heartbeat {
    pub(crate) fn new(every: Duration) -> Self {
        Self {
            every,
            last: Instant::now(),
        }
    }

    pub(crate) fn due(&mut self) -> bool {
        if self.last.elapsed() >= self.every {
            self.last = Instant::now();
            true
        } else {
            false
        }
    }
}

/// The setup script's step still running: the last `BEGIN <step>` without its `OK` or
/// `FAILED` line (see `Step` in win-setup.ps1).
pub(crate) fn current_setup_step(log: &str) -> Option<String> {
    let mut current: Option<String> = None;
    for l in log.lines() {
        if let Some((_, step)) = l.split_once(" BEGIN ") {
            current = Some(step.trim().to_owned());
        } else if let Some(c) = &current
            && (l.contains(&format!(" OK {c}")) || l.contains(&format!(" FAILED {c}")))
        {
            current = None;
        }
    }
    current
}

/// What a setup step is doing, for "Still ...: N min".
fn setup_step_doing(step: &str) -> String {
    match step {
        "OpenSSH Server" => {
            "installing OpenSSH Server (Windows downloads it from Microsoft)".to_owned()
        }
        "virtio drivers" => "installing the virtio drivers".to_owned(),
        "QEMU guest agent" => "installing the QEMU guest agent".to_owned(),
        other => format!("on \"{other}\""),
    }
}

/// The OpenSSH step's `FAILED` reason, if the setup script gave up on it.
pub(crate) fn ssh_failure(log: &str) -> Option<String> {
    log.lines()
        .find_map(|l| l.split_once(" FAILED OpenSSH Server"))
        .map(|(_, why)| why.trim_start_matches([' ', ':']).trim().to_owned())
}

/// The steps of a Windows golden build, as shown on the job (`Job::steps`).
pub const BUILD_STEPS: [&str; 8] = [
    "Writing the answer file",
    "Creating the build machine",
    "Starting the installer",
    "Installing Windows",
    "Installing drivers, guest agent, Remote Desktop and OpenSSH",
    "Generalizing Windows with sysprep",
    "Saving the golden image",
    "Removing the build machine",
];

pub fn build_steps_plan() -> Vec<String> {
    BUILD_STEPS.iter().map(|s| (*s).to_owned()).collect()
}

/// The build's log: every line goes to the job's log (`GET /api/jobs/{id}/log`) and, with
/// the guest's own setup log in full, to `<data_dir>/images/logs/<job>.log`. Never holds
/// secrets (the build VM has no password; clone passwords are made later, per clone).
pub struct BuildLog<'a> {
    path: PathBuf,
    ctx: &'a JobCtx,
}

impl<'a> BuildLog<'a> {
    pub fn new(path: PathBuf, ctx: &'a JobCtx) -> Self {
        BuildLog { path, ctx }
    }

    /// One line (or several) to both logs.
    pub async fn line(&self, msg: impl AsRef<str>) {
        for l in msg.as_ref().lines() {
            let _ = self.ctx.log(l).await;
        }
        self.file(msg).await;
    }

    /// Only to the file (long dumps such as the guest's setup log).
    pub async fn file(&self, msg: impl AsRef<str>) {
        let ts = crate::db::fmt_ts(crate::db::now());
        let mut text = String::new();
        for l in msg.as_ref().lines() {
            let _ = std::fmt::Write::write_fmt(&mut text, format_args!("{ts} {l}\n"));
        }
        if let Some(d) = self.path.parent() {
            let _ = tokio::fs::create_dir_all(d).await;
        }
        if let Ok(mut f) = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .await
        {
            let _ = f.write_all(text.as_bytes()).await;
        }
    }
}

/// Moves through a fixed step list with `JobCtx::step`, with progress inside a step.
pub(crate) struct Steps<'a, const N: usize> {
    pub(crate) ctx: &'a JobCtx,
    log: &'a BuildLog<'a>,
    titles: &'static [&'static str; N],
    index: usize,
}

impl<'a, const N: usize> Steps<'a, N> {
    pub(crate) fn new(
        ctx: &'a JobCtx,
        log: &'a BuildLog<'a>,
        titles: &'static [&'static str; N],
    ) -> Self {
        Self {
            ctx,
            log,
            titles,
            index: 0,
        }
    }

    pub(crate) async fn begin(&mut self, title: &str) -> LabResult<()> {
        let i = self
            .titles
            .iter()
            .position(|s| *s == title)
            .ok_or_else(|| LabError::Other(format!("unknown build step: {title}").into()))?;
        self.index = i;
        self.log
            .file(format!("== Step {} of {N}: {title}", i + 1))
            .await;
        self.ctx.step(i, None).await
    }

    /// Progress inside the current step (0..1), with an optional detail.
    pub(crate) async fn within(&self, frac: f32, detail: Option<&str>) -> LabResult<()> {
        let n = N as f32;
        let overall = (self.index as f32 + frac.clamp(0.0, 0.99)) / n;
        let title = self.titles[self.index];
        let msg = match detail {
            Some(d) => format!("{title} ({d})"),
            None => title.to_owned(),
        };
        self.ctx.update(msg, Some(overall)).await
    }
}

/// Shared post-build cleanup for golden and Linux desktop image builds: clears active-build
/// tracking, marks failed images, and stops/deletes (or keeps) the temporary build VM.
#[expect(
    clippy::too_many_arguments,
    reason = "build cleanup needs state, node, provider, VM identity, options, log, and outcome"
)]
pub(crate) async fn finalize_build_vm(
    st: &AppState,
    node: &Arc<crate::providers::NodeHandle>,
    provider: &Arc<dyn Provider>,
    vm: &str,
    golden_id: Uuid,
    created: bool,
    keep_vm_on_failure: bool,
    log: &BuildLog<'_>,
    result: &LabResult<()>,
) {
    match result {
        Ok(()) => {
            let _ = crate::db::clear_active_build_vm(&st.db, &node.id, vm).await;
            log.line("Build finished").await;
        }
        Err(e) => {
            log.line(format!("BUILD FAILED: {e}")).await;
            if let Some(h) = e.hint() {
                log.line(format!("Hint: {h}")).await;
            }
            store::set_image_result(
                &st.db,
                golden_id,
                ImageState::Failed,
                None,
                None,
                Some(&e.to_string()),
            )
            .await
            .ok();
            if created {
                let _ = provider.stop(vm, true).await;
                if keep_vm_on_failure {
                    let _ = crate::db::clear_active_build_vm(&st.db, &node.id, vm).await;
                    log.line(format!(
                        "Kept the stopped build VM {vm} for inspection (delete it with `virsh undefine` when done)"
                    ))
                    .await;
                } else if provider.delete(vm).await.is_ok() {
                    let _ = crate::db::clear_active_build_vm(&st.db, &node.id, vm).await;
                    log.line(format!("Deleted the build VM {vm}")).await;
                } else {
                    log.line(format!(
                        "Could not delete build VM {vm} immediately; it will be reaped when node {} reconnects",
                        node.id
                    ))
                    .await;
                }
            } else {
                let _ = crate::db::clear_active_build_vm(&st.db, &node.id, vm).await;
            }
        }
    }
}

fn mins(d: Duration) -> u64 {
    d.as_secs() / 60
}

pub(crate) fn encoded(script: &str) -> String {
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64::engine::general_purpose::STANDARD.encode(utf16)
}

pub(crate) async fn ps(
    provider: &Arc<dyn Provider>,
    vm: &str,
    script: &str,
    timeout: Duration,
) -> LabResult<lab_core::ExecOutput> {
    provider
        .require_guest()?
        .exec(
            vm,
            POWERSHELL,
            &[
                "-NoProfile".into(),
                "-ExecutionPolicy".into(),
                "Bypass".into(),
                "-EncodedCommand".into(),
                encoded(script),
            ],
            Some(timeout),
        )
        .await
}

pub(crate) async fn win_guest_file(
    provider: &Arc<dyn Provider>,
    vm: &str,
    path: &str,
) -> Option<String> {
    let out = provider
        .as_guest()?
        .exec(
            vm,
            CMD,
            &["/c".into(), "type".into(), path.into()],
            Some(Duration::from_secs(30)),
        )
        .await
        .ok()?;
    (out.exit_code == 0).then_some(out.stdout)
}

const PRE_SYSPREP: &str = r#"
$ErrorActionPreference = 'SilentlyContinue'
Stop-Process -Name sysprep -Force
Start-Sleep -Seconds 2
# The install's own answer file is cached here; clones get theirs from their seed disc,
# through the small answer file setup.ps1 put next to sysprep (Windows doesn't search
# removable media after sysprep).
Remove-Item -Force -Path 'C:\Windows\Panther\unattend.xml', 'C:\Windows\Panther\autounattend.xml', 'C:\Windows\Panther\Unattend\*', 'C:\Windows\System32\Sysprep\unattend.xml'
Remove-Item -Force -Path 'C:\Windows\System32\Sysprep\Panther\setupact.log', 'C:\Windows\System32\Sysprep\Panther\setuperr.log'
Remove-Item -Force -Path 'C:\Windows\Temp\testlab-setup.done'
$answer = 'C:\Windows\System32\Sysprep\testlab-generalize.xml'
if (-not (Test-Path $answer) -or -not (Test-Path 'C:\Windows\Setup\Scripts\testlab-specialize.ps1')) {
    'missing the clone first-boot files'
    exit 3
}
try {
    Start-Process -FilePath 'C:\Windows\System32\Sysprep\sysprep.exe' -ArgumentList '/generalize', '/oobe', '/shutdown', '/quiet', '/mode:vm', "/unattend:$answer" -ErrorAction Stop
} catch {
    Write-Output "sysprep launch failed: $($_.Exception.Message)"
    exit 5
}
'sysprep started'
"#;

pub struct WindowsBuild {
    pub entry: OsEntry,
    pub iso: ImageRecord,
    pub virtio: ImageRecord,
    /// The pending golden image row to fill in.
    pub golden_id: Uuid,
    /// The compute node admitted by `start_build`.
    pub node_id: String,
    pub keep_vm_on_failure: bool,
    pub timeouts: BuildTimeouts,
    /// Name prefix of the build VM (see [`build_vm_name_with`]).
    pub vm_prefix: String,
}

/// After a restart that interrupted builds: delete the build VMs still running (nothing builds
/// while labd starts). Stopped ones are kept: a failed build left them on purpose
/// (`keep_vm_on_failure`). Only this labd's own build VMs: another labd on the same host may
/// be building right now. Returns the names deleted.
pub async fn remove_interrupted_builds(
    provider: &Arc<dyn Provider>,
    data_dir: &Path,
) -> Vec<String> {
    let mut removed = vec![];
    let Ok(list) = provider.list().await else {
        return removed;
    };
    for m in list {
        if !m.backend_ref.starts_with(GOLDEN_PREFIX)
            || m.state == MachineState::Stopped
            || m.ownership != lab_core::Ownership::Ours
        {
            continue;
        }
        let _ = provider.stop(&m.backend_ref, true).await;
        match provider.delete(&m.backend_ref).await {
            Ok(()) => {
                let _ = tokio::fs::remove_dir_all(
                    data_dir.join("images").join("build").join(&m.backend_ref),
                )
                .await;
                removed.push(m.backend_ref);
            }
            Err(e) => {
                tracing::warn!(vm = %m.backend_ref, error = %e, "couldn't delete an interrupted build VM");
            }
        }
    }
    removed
}

pub fn build_vm_name(catalog_id: &str) -> String {
    build_vm_name_with(GOLDEN_PREFIX, catalog_id)
}

/// Like [`build_vm_name`] with another prefix ([`super::ImageLibrary::build_prefix`]; live
/// tests use `tl-test-golden-` so they only ever create `tl-test-*` domains).
pub fn build_vm_name_with(prefix: &str, catalog_id: &str) -> String {
    let clean: String = catalog_id
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(24)
        .collect();
    format!(
        "{prefix}{}-{}",
        clean.trim_matches('-'),
        &Uuid::new_v4().simple().to_string()[..4]
    )
}

/// Look up the admitted build node by id (falling back to the first Libvirt node only when
/// `node_id` is empty) and require it to be online.
pub(crate) fn resolve_build_node(
    st: &AppState,
    node_id: &str,
) -> LabResult<Arc<crate::providers::NodeHandle>> {
    let handle = if node_id.is_empty() {
        st.nodes.first_for_provider(ProviderKind::Libvirt)
    } else {
        st.nodes.get(node_id)
    };
    handle.filter(|n| n.is_online()).ok_or_else(|| {
        let msg = if node_id.is_empty() {
            "the libvirt backend isn't available, so images can't be built".to_owned()
        } else {
            format!(
                "the admitted build node \"{node_id}\" is offline or unavailable, so images can't be built"
            )
        };
        LabError::backend(
            msg,
            Some("Ensure a Linux KVM node is online (`lab-node doctor` / Nodes page), then start the build again."),
        )
    })
}

/// Mark a pending golden image `Failed` when a build fails before acquiring its node/VM.
pub(crate) async fn fail_image_before_node(
    st: &AppState,
    golden_id: Uuid,
    log: &BuildLog<'_>,
    err: &LabError,
) {
    log.line(format!("BUILD FAILED: {err}")).await;
    if let Some(h) = err.hint() {
        log.line(format!("Hint: {h}")).await;
    }
    store::set_image_result(
        &st.db,
        golden_id,
        ImageState::Failed,
        None,
        None,
        Some(&err.to_string()),
    )
    .await
    .ok();
}

/// Shared inputs for a golden build task (Windows unattended or Linux cloud-build).
pub(crate) struct GoldenTaskMeta<'a> {
    pub entry_id: &'a str,
    pub vm_prefix: &'a str,
    pub node_id: &'a str,
    pub golden_id: Uuid,
    pub keep_vm_on_failure: bool,
    pub banner: String,
}

/// Shared runtime handles passed into a golden build body.
pub(crate) struct GoldenBuildCtx<'a> {
    pub st: &'a AppState,
    pub node: &'a Arc<crate::providers::NodeHandle>,
    pub provider: &'a Arc<dyn Provider>,
    pub vm: &'a str,
    pub work: &'a Path,
    pub log: &'a BuildLog<'a>,
}

/// Shared outer build-VM task wrapper for Windows unattended and Linux cloud-build golden images.
pub(crate) async fn run_golden_build_task<const N: usize, B, F>(
    st: AppState,
    ctx: JobCtx,
    meta: GoldenTaskMeta<'_>,
    titles: &'static [&'static str; N],
    payload: &B,
    run_body: F,
) -> LabResult<()>
where
    F: for<'a> FnOnce(
        &'a GoldenBuildCtx<'a>,
        &'a B,
        &'a mut Steps<'a, N>,
        &'a mut bool,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = LabResult<()>> + Send + 'a>,
    >,
{
    let token = ctx.cancellation().clone();
    let images = st.config.data_dir.join("images");
    let log = BuildLog::new(images.join("logs").join(format!("{}.log", ctx.id())), &ctx);
    let vm = build_vm_name_with(meta.vm_prefix, meta.entry_id);
    let work = images.join("build").join(&vm);
    let node = match resolve_build_node(&st, meta.node_id) {
        Ok(node) => node,
        Err(e) => {
            fail_image_before_node(&st, meta.golden_id, &log, &e).await;
            return Err(e);
        }
    };
    let provider = node.provider();
    let _ = crate::db::register_active_build_vm(&st.db, &node.id, &vm, Some(ctx.id())).await;
    log.line(format!("{} in VM {vm}", meta.banner)).await;
    let mut steps = Steps::new(&ctx, &log, titles);
    let mut created = false;
    let run = GoldenBuildCtx {
        st: &st,
        node: &node,
        provider: &provider,
        vm: &vm,
        work: &work,
        log: &log,
    };
    let result = tokio::select! {
        r = run_body(&run, payload, &mut steps, &mut created) => r,
        () = token.cancelled() => Err(LabError::conflict(
            "the build was cancelled",
            Some("Start the build again."),
        )),
    };
    let _ = tokio::fs::remove_dir_all(&work).await;
    finalize_build_vm(
        &st,
        &node,
        &provider,
        &vm,
        meta.golden_id,
        created,
        meta.keep_vm_on_failure,
        &log,
        &result,
    )
    .await;
    result
}

/// Spec for provisioning a temporary build VM (remote Protocol v2 worker or local `FakeProvider`).
pub(crate) struct BuildVmCreate<'a> {
    pub os: OsFamily,
    pub os_variant: &'a str,
    pub resources: Resources,
    pub base_image: Option<&'a ImageRecord>,
    pub install_media: &'a [&'a ImageRecord],
    pub seed_label: &'a str,
    pub seed_files: &'a [(&'a str, String)],
    pub step_index: usize,
    pub total_steps: usize,
}

/// Write a local seed ISO (when non-remote) and create the build VM on either a remote worker
/// (`RemoteCreateSpec` + in-memory `SeedSpec`) or a local `FakeProvider`.
pub(crate) async fn create_build_vm(
    run: &GoldenBuildCtx<'_>,
    ctx: &JobCtx,
    spec: BuildVmCreate<'_>,
) -> LabResult<()> {
    let remote_session = run.node.v2_session();
    if let Some(session) = remote_session {
        let remote_spec = lab_node::RemoteCreateSpec {
            backend_name: run.vm.to_owned(),
            os: spec.os,
            os_variant: spec.os_variant.to_owned(),
            resources: spec.resources,
            base_image: spec.base_image.map(image_ref_for_record),
            install_media: spec
                .install_media
                .iter()
                .map(|r| image_ref_for_record(r))
                .collect(),
            seed: Some(lab_node::SeedSpec {
                volume_label: spec.seed_label.to_owned(),
                files: spec
                    .seed_files
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), v.as_bytes().to_vec()))
                    .collect(),
            }),
            network: run.st.config.network.clone(),
            hardware: lab_core::MachineHardwareConfig::default(),
        };
        let remote =
            lab_node::RemoteProvider::new(session, run.node.kind, run.st.config.stop_timeout_secs);
        let bridge = crate::artifacts::JobRpcBridge::start(ctx, spec.step_index, spec.total_steps);
        let res = remote.create_remote(remote_spec, bridge.options()).await;
        bridge.finish().await;
        res.map(|_| ())
    } else {
        let seed_iso = run.work.join("seed.iso");
        seed::write_iso(&seed_iso, spec.seed_label, spec.seed_files).await?;
        let mut media: Vec<String> = spec
            .install_media
            .iter()
            .map(|r| r.image.path.clone())
            .collect();
        media.push(seed_iso.to_string_lossy().into_owned());
        let local_spec = CreateSpec {
            backend_name: run.vm.to_owned(),
            os: spec.os,
            os_variant: spec.os_variant.to_owned(),
            resources: spec.resources,
            base_image: spec.base_image.map(|r| r.image.path.clone()),
            install_media: media,
            network: run.st.config.network.clone(),
            hardware: lab_core::MachineHardwareConfig::default(),
        };
        run.provider.create(&local_spec).await.map(|_| ())
    }
}

/// Flatten/upload the build VM disk into the central golden store, delete the build VM, and
/// mark the image row `Ready`.
pub(crate) async fn save_and_finish_golden<const N: usize>(
    run: &GoldenBuildCtx<'_>,
    steps: &mut Steps<'_, N>,
    created: &mut bool,
    golden_id: Uuid,
    entry_id: &str,
    save_step_idx: usize,
    done_message: String,
) -> LabResult<()> {
    steps.begin("Saving the golden image").await?;
    let (stored_path, size, sha) = if run.node.is_remote() {
        remote_flatten_golden(run.st, steps.ctx, run.node, run.vm, save_step_idx, N).await?
    } else {
        let src = run
            .st
            .config
            .data_dir
            .join("machines")
            .join(run.vm)
            .join("disk0.qcow2");
        let stamp = crate::db::fmt_ts(crate::db::now())[..16]
            .replace([':', '-'], "")
            .replace('T', "-");
        let dest = run
            .st
            .config
            .data_dir
            .join("images")
            .join("golden")
            .join(format!("{entry_id}-{stamp}.qcow2"));
        let (size, sha) = save_golden(&src, &dest).await?;
        (dest.to_string_lossy().into_owned(), size, sha)
    };
    store::set_image_path(&run.st.db, golden_id, &stored_path).await?;
    run.log.file(format!("Saved {stored_path}")).await;
    run.log
        .line(format!(
            "Saved the golden image ({:.1} GB, sha256 {sha})",
            size as f64 / 1e9
        ))
        .await;

    steps.begin("Removing the build machine").await?;
    run.provider.delete(run.vm).await?;
    *created = false;
    store::set_image_result(
        &run.st.db,
        golden_id,
        ImageState::Ready,
        Some(size),
        Some(&sha),
        None,
    )
    .await?;
    steps.ctx.update(done_message, Some(1.0)).await
}

/// The whole Windows build (runs inside a `BuildGolden` job).
///
/// Runs in its own task: when the job is cancelled the job manager drops this future, but the
/// task notices the cancellation, stops at the next await and still cleans up (build VM,
/// image row) like after a failure.
pub async fn run_windows_build(st: AppState, ctx: JobCtx, b: WindowsBuild) -> LabResult<()> {
    tokio::spawn(async move {
        let meta = GoldenTaskMeta {
            entry_id: &b.entry.id,
            vm_prefix: &b.vm_prefix,
            node_id: &b.node_id,
            golden_id: b.golden_id,
            keep_vm_on_failure: b.keep_vm_on_failure,
            banner: format!(
                "Building the golden image for {} ({})",
                b.entry.name, b.entry.id
            ),
        };
        run_golden_build_task(st, ctx, meta, &BUILD_STEPS, &b, |run, b, steps, created| {
            Box::pin(build_steps(run, b, steps, created))
        })
        .await
    })
    .await
    .map_err(|e| LabError::backend(format!("the build task stopped unexpectedly: {e}"), None))?
}

/// Build a logical [`lab_node::ImageRef`] from an [`ImageRecord`] (`Artifact` when SHA-256 is set,
/// otherwise `LocalPath`).
pub(crate) fn image_ref_for_record(rec: &ImageRecord) -> lab_node::ImageRef {
    if let Some(sha) = rec.image.sha256.as_deref().filter(|s| s.len() == 64) {
        let format = match rec.image.kind {
            lab_core::ImageKind::Golden => "qcow2".to_owned(),
            lab_core::ImageKind::Iso => "iso".to_owned(),
        };
        lab_node::ImageRef::Artifact {
            image_id: rec.image.id,
            sha256: sha.to_ascii_lowercase(),
            size_bytes: rec.image.size_bytes.unwrap_or(0),
            format,
        }
    } else {
        lab_node::ImageRef::LocalPath {
            path: rec.image.path.clone(),
        }
    }
}

struct GrantRevokeGuard<'a> {
    uploads: &'a crate::artifacts::UploadManager,
    grant_id: Option<Uuid>,
}

impl Drop for GrantRevokeGuard<'_> {
    fn drop(&mut self) {
        if let Some(gid) = self.grant_id.take() {
            self.uploads.revoke_grant(gid);
        }
    }
}

/// Flatten `vm` on a remote Protocol v2 worker and upload it via `UploadGrant` + `FlattenAndUpload`.
pub(crate) async fn remote_flatten_golden(
    st: &AppState,
    ctx: &JobCtx,
    node: &Arc<crate::providers::NodeHandle>,
    vm: &str,
    step: usize,
    total_steps: usize,
) -> LabResult<(String, u64, String)> {
    let session = node
        .v2_session()
        .ok_or_else(|| LabError::backend("Node is not a Protocol v2 remote worker", None))?;
    let max_bytes = match node.provider().as_archive() {
        Some(arch) => arch.export_size(vm).await.unwrap_or(64 << 30),
        None => 64 << 30,
    }
    .saturating_mul(2)
    .max(32 << 30);
    let grant = st.uploads.issue_node_grant(
        &node.id,
        Some(ctx.id()),
        lab_core::UploadPurpose::Golden,
        max_bytes,
        time::Duration::hours(6),
        None,
    );
    let grant_guard = GrantRevokeGuard {
        uploads: &st.uploads,
        grant_id: Uuid::parse_str(&grant.grant_id).ok(),
    };
    let remote = lab_node::RemoteProvider::new(session, node.kind, st.config.stop_timeout_secs);
    let bridge = crate::artifacts::JobRpcBridge::start(ctx, step, total_steps);
    let uploaded = remote.flatten_and_upload(vm, grant, bridge.options()).await;
    bridge.finish().await;
    drop(grant_guard);
    let uploaded = uploaded?;
    let sha = crate::artifacts::normalize_sha256(&uploaded.sha256)?;
    let stored_path = Uuid::parse_str(&uploaded.upload_id)
        .ok()
        .and_then(|uid| st.uploads.take_completed(uid))
        .map_or_else(
            || crate::artifacts::golden_key(&sha).unwrap_or_default(),
            |info| {
                info.local_path
                    .map_or(info.object_key, |lp| lp.to_string_lossy().into_owned())
            },
        );
    Ok((stored_path, uploaded.size_bytes, sha))
}

async fn build_steps(
    run: &GoldenBuildCtx<'_>,
    b: &WindowsBuild,
    steps: &mut Steps<'_, { BUILD_STEPS.len() }>,
    created: &mut bool,
) -> LabResult<()> {
    let GoldenBuildCtx {
        provider, vm, log, ..
    } = *run;
    let win = b.entry.windows.as_ref().ok_or_else(|| {
        LabError::invalid(format!("{} has no Windows settings", b.entry.id), None)
    })?;

    // 1. Answer file + setup script.
    steps.begin("Writing the answer file").await?;
    let seed_files = [
        (
            "autounattend.xml",
            seed::windows_build_unattend(win, "TL-GOLDEN"),
        ),
        ("testlab/setup.ps1", seed::WIN_SETUP_PS1.to_owned()),
        (
            "testlab/generalize.xml",
            seed::WIN_GENERALIZE_UNATTEND.to_owned(),
        ),
        (
            "testlab/specialize-bootstrap.ps1",
            seed::WIN_SPECIALIZE_BOOTSTRAP.to_owned(),
        ),
    ];

    // 2. Build VM.
    steps.begin("Creating the build machine").await?;
    create_build_vm(
        run,
        steps.ctx,
        BuildVmCreate {
            os: OsFamily::Windows,
            os_variant: &b.entry.id,
            resources: BUILD_RESOURCES,
            base_image: None,
            install_media: &[&b.iso, &b.virtio],
            seed_label: "TLSEED",
            seed_files: &seed_files,
            step_index: 1,
            total_steps: BUILD_STEPS.len(),
        },
    )
    .await?;
    *created = true;
    log.line(format!("Created {vm}: 4 vCPUs, 8 GB memory, 64 GB disk"))
        .await;

    // 3. Boot it and answer "Press any key to boot from CD or DVD".
    steps.begin("Starting the installer").await?;
    provider.start(vm).await?;
    if let Some(note) = send_boot_prompt_keys(provider, vm, b.timeouts.boot_key_interval).await {
        log.line(note).await;
    }

    // 4. Windows Setup until the guest agent (installed by our setup script) answers.
    steps.begin("Installing Windows").await?;
    let expect = Duration::from_mins(20);
    let started = Instant::now();
    loop {
        if started.elapsed() > b.timeouts.install {
            return Err(LabError::backend(
                format!(
                    "Windows Setup didn't finish within {} minutes",
                    mins(b.timeouts.install)
                ),
                Some(
                    "Open the build VM's console (keep it with keep_vm_on_failure) to see where it stopped; check that the ISO is the x64 ISO this catalog entry expects (an evaluation ISO for Windows Server), with the edition named in catalog.toml.",
                ),
            ));
        }
        let state = provider.state(vm).await?;
        if state == MachineState::Stopped {
            return Err(LabError::backend(
                "the build VM switched itself off during Windows Setup",
                Some(
                    "Usually the answer file was rejected. Build again with keep_vm_on_failure and look at the VM's console, or check the ISO.",
                ),
            ));
        }
        let ver = ["/c".to_owned(), "ver".to_owned()];
        if state == MachineState::Running
            && let Some(guest) = provider.as_guest()
            && guest
                .exec(vm, CMD, &ver, Some(Duration::from_secs(20)))
                .await
                .is_ok()
        {
            break;
        }
        let frac = started.elapsed().as_secs_f32() / expect.as_secs_f32();
        steps
            .within(
                frac.min(0.95),
                Some(&format!("{} min so far", mins(started.elapsed()))),
            )
            .await?;
        tokio::time::sleep(b.timeouts.poll).await;
    }
    log.line(format!(
        "Guest agent answered after {} min",
        mins(started.elapsed())
    ))
    .await;

    // 5. Our setup script (drivers, agent, RDP, OpenSSH, power) writes a done-marker.
    steps
        .begin("Installing drivers, guest agent, Remote Desktop and OpenSSH")
        .await?;
    let started = Instant::now();
    let mut beat = Heartbeat::new(b.timeouts.heartbeat);
    // The script's step running now, and since when (labd's clock; the guest's may be off).
    let mut current: Option<(String, Instant)> = None;
    loop {
        if win_guest_file(provider, vm, SETUP_DONE).await.is_some() {
            break;
        }
        if beat.due() {
            let log_now = win_guest_file(provider, vm, SETUP_LOG)
                .await
                .unwrap_or_default();
            let step = current_setup_step(&log_now);
            if current.as_ref().map(|(s, _)| s) != step.as_ref() {
                current = step.map(|s| (s, Instant::now()));
            }
            let line = match &current {
                Some((s, since)) => format!(
                    "Still {}: {} min",
                    setup_step_doing(s),
                    mins(since.elapsed()).max(1)
                ),
                None => format!(
                    "Still waiting for the setup script: {} min",
                    mins(started.elapsed()).max(1)
                ),
            };
            log.line(line).await;
        }
        if started.elapsed() > b.timeouts.setup {
            if let Some(l) = win_guest_file(provider, vm, SETUP_LOG).await {
                log.line(format!("--- testlab-setup.log ---\n{l}")).await;
            }
            return Err(LabError::backend(
                format!(
                    "the setup script didn't finish within {} minutes",
                    mins(b.timeouts.setup)
                ),
                Some("See the build log for the script's own log."),
            ));
        }
        let detail = current.as_ref().map(|(s, _)| s.as_str());
        steps
            .within((started.elapsed().as_secs_f32() / 600.0).min(0.95), detail)
            .await?;
        tokio::time::sleep(b.timeouts.poll).await;
    }
    let mut no_ssh = None;
    if let Some(l) = win_guest_file(provider, vm, SETUP_LOG).await {
        log.line(format!("--- testlab-setup.log ---\n{}", l.trim_end()))
            .await;
        no_ssh = ssh_failure(&l);
        if let Some(why) = &no_ssh {
            // Clones work without it: Testlab uses Remote Desktop and the guest agent.
            log.line(format!(
                "Warning: OpenSSH Server isn't in this image ({why}). Remote Desktop and the guest agent are. Add OpenSSH in a machine under Settings > System > Optional features."
            ))
            .await;
        }
        if l.lines()
            .any(|x| x.contains(" FAILED ") && !x.contains(" FAILED OpenSSH Server"))
        {
            log.line("Some setup steps failed (see above); continuing")
                .await;
        }
    }

    // 6. sysprep: generalize, OOBE on next boot, shut down.
    steps.begin("Generalizing Windows with sysprep").await?;
    let out = ps(provider, vm, PRE_SYSPREP, Duration::from_secs(120)).await?;
    log.line(format!(
        "sysprep launch: exit {} {}",
        out.exit_code,
        out.stdout.trim()
    ))
    .await;
    if out.exit_code != 0 {
        return Err(LabError::backend(
            format!(
                "sysprep couldn't start in the build VM: {}",
                out.stdout.trim()
            ),
            Some(
                "The setup script didn't put the clone first-boot files in place; read the build log for its FAILED steps.",
            ),
        ));
    }
    let started = Instant::now();
    let mut beat = Heartbeat::new(b.timeouts.heartbeat);
    loop {
        if provider.state(vm).await? == MachineState::Stopped {
            break;
        }
        if beat.due() {
            log.line(format!(
                "Still generalizing (sysprep): {} min",
                mins(started.elapsed()).max(1)
            ))
            .await;
        }
        if started.elapsed() > b.timeouts.sysprep {
            for f in [
                r"C:\Windows\System32\Sysprep\Panther\setuperr.log",
                r"C:\Windows\System32\Sysprep\Panther\setupact.log",
            ] {
                if let Some(l) = win_guest_file(provider, vm, f).await {
                    let tail: Vec<&str> = l.lines().rev().take(60).collect();
                    let tail: Vec<&str> = tail.into_iter().rev().collect();
                    log.line(format!("--- {f} (last lines) ---\n{}", tail.join("\n")))
                        .await;
                }
            }
            return Err(LabError::backend(
                format!(
                    "sysprep didn't shut Windows down within {} minutes",
                    mins(b.timeouts.sysprep)
                ),
                Some(
                    "See the sysprep logs in the build log. A common cause is a Store app installed for one user only; build again.",
                ),
            ));
        }
        steps
            .within((started.elapsed().as_secs_f32() / 300.0).min(0.95), None)
            .await?;
        tokio::time::sleep(b.timeouts.poll).await;
    }
    log.line(format!(
        "sysprep finished after {} min",
        mins(started.elapsed())
    ))
    .await;

    // 7–8. Save the golden image and remove the build VM.
    let done = match no_ssh {
        Some(_) => format!(
            "{} golden image is ready, without OpenSSH Server",
            b.entry.name
        ),
        None => format!("{} golden image is ready", b.entry.name),
    };
    save_and_finish_golden(run, steps, created, b.golden_id, &b.entry.id, 6, done).await
}

/// Repeatedly press [`BOOT_PROMPT_KEY`] to answer UEFI `cdboot.efi`'s
/// "Press any key to boot from CD or DVD..." prompt.
///
/// Returns an optional single-line note for the job log when keyboard injection is
/// unsupported or when every attempt fails.
async fn send_boot_prompt_keys(
    provider: &Arc<dyn Provider>,
    vm: &str,
    interval: Duration,
) -> Option<String> {
    let mut succeeded = 0usize;
    let mut last_error: Option<String> = None;
    let Some(cua) = provider.as_cua() else {
        return Some(
            "No keyboard access: if the VM waits at 'Press any key', press a key in its console"
                .to_owned(),
        );
    };
    for attempt in 0..BOOT_PROMPT_PRESSES {
        match cua.send_key(vm, &[BOOT_PROMPT_KEY]).await {
            Ok(()) => {
                succeeded += 1;
            }
            Err(e) if e.code() == "unsupported" => {
                return Some(
                    "No keyboard access: if the VM waits at 'Press any key', press a key in its console"
                        .to_owned(),
                );
            }
            Err(e) => {
                tracing::warn!(
                    vm,
                    attempt = attempt + 1,
                    total = BOOT_PROMPT_PRESSES,
                    error = %e,
                    "failed to send boot-prompt key to build VM"
                );
                last_error = Some(e.to_string());
            }
        }
        if !interval.is_zero() {
            tokio::time::sleep(interval).await;
        }
    }
    if succeeded == 0
        && let Some(err) = last_error
    {
        return Some(format!(
            "Warning: could not send boot-prompt key to build VM ({err}); if the VM waits at 'Press any key', press a key in its console"
        ));
    }
    None
}

/// Synchronous RAII guard that removes a temporary `.part` file on error or future cancellation.
struct PartCleanupGuard(Option<PathBuf>);

impl PartCleanupGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for PartCleanupGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// `qemu-img convert` `src` → `dest` (qcow2, via unique sibling `.part`), then make it read-only.
pub async fn save_golden(src: &Path, dest: &Path) -> LabResult<(u64, String)> {
    let parent = dest
        .parent()
        .ok_or_else(|| LabError::backend("golden image path has no parent directory", None))?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|e| LabError::backend(format!("can't create {}: {e}", parent.display()), None))?;
    let nonce = &Uuid::new_v4().simple().to_string()[..12];
    let mut part_name = dest.file_name().map_or_else(
        || std::ffi::OsString::from("golden.qcow2"),
        ToOwned::to_owned,
    );
    part_name.push(format!(".{nonce}.part"));
    let part = parent.join(part_name);
    // Declared before spawning `qemu-img` so cancellation kills the child first, then unlinks `.part`.
    let mut part_guard = PartCleanupGuard::new(part.clone());
    let out = tokio::process::Command::new("qemu-img")
        .kill_on_drop(true)
        .args(["convert", "-O", "qcow2"])
        .arg(src)
        .arg(&part)
        .output()
        .await
        .map_err(|e| {
            LabError::backend(
                format!("could not run qemu-img: {e}"),
                Some("Install qemu-img on the host (Arch: `sudo pacman -S qemu-img`)."),
            )
        })?;
    if !out.status.success() {
        return Err(LabError::backend(
            format!(
                "copying the disk into the golden image failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            Some("Check free disk space in Testlab's data folder, then build again."),
        ));
    }
    tokio::fs::rename(&part, dest).await.map_err(|e| {
        LabError::backend(format!("can't move the golden image into place: {e}"), None)
    })?;
    part_guard.disarm();
    make_read_only(dest).await?;
    super::download::hash_file(None, dest, "the golden image").await
}

pub async fn make_read_only(path: &Path) -> LabResult<()> {
    use std::os::unix::fs::PermissionsExt;
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o444))
        .await
        .map_err(|e| {
            LabError::backend(
                format!("can't make {} read-only: {e}", path.display()),
                None,
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn restart_removes_only_running_build_vms() {
        let fake = Arc::new(crate::fake::FakeProvider::new());
        let r = lab_core::Resources {
            vcpus: 4,
            memory_mib: 8192,
            disk_gib: 64,
        };
        fake.add_ours(
            "tl-golden-win11-24h2-aaaa",
            MachineState::Running,
            r.clone(),
        );
        fake.add_ours(
            "tl-golden-win11-24h2-kept",
            MachineState::Stopped,
            r.clone(),
        );
        // Another labd's build in progress, and one from before instance ids: not ours.
        fake.add_foreign(
            "tl-golden-win11-24h2-othr",
            MachineState::Running,
            r.clone(),
        );
        fake.add_legacy(
            "tl-golden-win11-24h2-legc",
            MachineState::Running,
            r.clone(),
        );
        fake.add_existing("tl-alice-box-1234", MachineState::Running, r);
        let p: Arc<dyn Provider> = fake.clone();
        let dir = tempfile::tempdir().unwrap();
        let removed = remove_interrupted_builds(&p, dir.path()).await;
        assert_eq!(removed, ["tl-golden-win11-24h2-aaaa"]);
        let left: Vec<String> = p
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.backend_ref)
            .collect();
        assert!(left.contains(&"tl-golden-win11-24h2-kept".to_owned()));
        assert!(left.contains(&"tl-golden-win11-24h2-legc".to_owned()));
        assert!(fake.vm("tl-golden-win11-24h2-othr").is_some());
        assert!(left.contains(&"tl-alice-box-1234".to_owned()));
    }

    #[test]
    fn build_vm_names() {
        let n = build_vm_name("win11-24h2");
        assert!(n.starts_with("tl-golden-win11-24h2-"), "{n}");
        assert_eq!(n.len(), "tl-golden-win11-24h2-".len() + 4);
        assert!(build_vm_name("Weird id!").starts_with("tl-golden-weird-id-"));
    }

    #[test]
    fn setup_log_current_step_and_ssh_failure() {
        let log = "2026-12-09 10:00:00Z Testlab setup starting\n\
                   2026-12-09 10:00:01Z BEGIN virtio drivers\n\
                   2026-12-09 10:01:00Z OK virtio drivers\n\
                   2026-12-09 10:01:01Z BEGIN OpenSSH Server\n";
        assert_eq!(current_setup_step(log).as_deref(), Some("OpenSSH Server"));
        assert_eq!(
            setup_step_doing("OpenSSH Server"),
            "installing OpenSSH Server (Windows downloads it from Microsoft)"
        );
        let failed = format!(
            "{log}2026-12-09 10:31:01Z FAILED OpenSSH Server : not installed within 30 minutes (Windows downloads it from Microsoft)\n"
        );
        assert_eq!(current_setup_step(&failed), None);
        assert_eq!(
            ssh_failure(&failed).as_deref(),
            Some("not installed within 30 minutes (Windows downloads it from Microsoft)")
        );
        assert_eq!(ssh_failure(log), None);
        assert_eq!(current_setup_step(""), None);
    }

    #[test]
    fn ssh_gets_a_bounded_budget_last_in_the_setup_script() {
        let s = seed::WIN_SETUP_PS1;
        assert!(
            s.contains(&format!("$sshMinutes = {SSH_BUDGET_MIN}")),
            "win-setup.ps1 and SSH_BUDGET_MIN agree"
        );
        // The script's other steps fit in what is left of the setup timeout.
        assert!(BuildTimeouts::default().setup.as_secs() / 60 >= SSH_BUDGET_MIN + 20);
        // OpenSSH runs after everything clones need (RDP, guest agent, first-boot script).
        let ssh = s.find("Step 'OpenSSH Server'").unwrap();
        for before in [
            "Step 'QEMU guest agent'",
            "Step 'Remote Desktop'",
            "Step 'trailing recovery partition'",
            "Step 'clone first-boot script'",
        ] {
            assert!(s.find(before).unwrap() < ssh, "{before}");
        }
    }

    #[test]
    fn win_setup_removes_trailing_recovery_partition_with_guards() {
        let s = seed::WIN_SETUP_PS1;
        let step_start = s
            .find("Step 'trailing recovery partition'")
            .expect("trailing recovery partition step");
        let clone_start = s
            .find("Step 'clone first-boot script'")
            .expect("clone first-boot script step");
        assert!(step_start < clone_start);
        let step = &s[step_start..clone_start];

        // Strictly gated to a single trailing Recovery partition immediately after C:.
        assert!(step.contains("Where-Object { $_.Offset -gt $p.Offset } | Sort-Object Offset"));
        assert!(step.contains("if ($after.Count -eq 1)"));
        assert!(step.contains("{de94bba4-06d1-4d40-a16a-bfd50179d6ac}"));
        assert!(step.contains("$rec.Type -eq 'Recovery'"));
        assert!(step.contains("reagentc.exe /disable"));
        assert!(step.contains(
            "Remove-Partition -DiskNumber $rec.DiskNumber -PartitionNumber $rec.PartitionNumber -Confirm:$false -ErrorAction Stop"
        ));
        assert!(step.contains("delete partition override"));
        assert!(step.contains("Update-HostStorageCache"));
        assert!(step.contains("Get-PartitionSupportedSize"));
        assert!(step.contains("Resize-Partition"));

        // Clone first-boot SetupComplete.cmd delegates to the guarded testlab-grow-c.ps1 script.
        let clone_step = &s[clone_start..s.find("Step 'OpenSSH Server'").unwrap()];
        assert!(clone_step.contains("C:\\Windows\\Setup\\Scripts\\testlab-grow-c.ps1"));
        assert!(clone_step.contains("{de94bba4-06d1-4d40-a16a-bfd50179d6ac}"));
        assert!(clone_step.contains("$trailing -gt 16MB"));
        assert!(clone_step.contains("if ($after.Count -eq 1)"));
        assert!(clone_step.contains("reagentc.exe /disable"));
        assert!(clone_step.contains("Remove-Partition"));
        assert!(clone_step.contains("Resize-Partition"));
        // PowerShell single-quoted here-string terminator must begin at column 0.
        assert!(clone_step.contains("\n'@\n"));
    }

    #[test]
    fn encoded_command_is_utf16le_base64() {
        // "a" → 61 00 → "YQA="
        assert_eq!(encoded("a"), "YQA=");
    }

    #[tokio::test]
    async fn boot_prompt_sends_down_and_never_activating_keys() {
        let fake = Arc::new(crate::fake::FakeProvider::new());
        let vm = "tl-golden-win11-24h2-boot";
        fake.add_ours(vm, MachineState::Running, BUILD_RESOURCES);
        let provider: Arc<dyn Provider> = fake.clone();

        let note = send_boot_prompt_keys(&provider, vm, Duration::ZERO).await;
        assert_eq!(note, None);

        let sent = fake.sent_keys.lock().unwrap().clone();
        assert_eq!(sent.len(), BOOT_PROMPT_PRESSES);
        for (target, codes) in &sent {
            assert_eq!(target, vm);
            assert_eq!(
                codes.as_slice(),
                &[lab_core::keymap::code::DOWN],
                "Step 3 must press DOWN (108), not an activating key"
            );
            assert!(!codes.contains(&lab_core::keymap::code::ENTER));
            assert!(!codes.contains(&lab_core::keymap::code::SPACE));
            assert!(!codes.contains(&lab_core::keymap::code::ESC));
        }
    }

    #[tokio::test]
    async fn boot_prompt_handles_unsupported_and_non_unsupported_errors() {
        // 1. Unsupported stops immediately and returns a console hint.
        let fake = Arc::new(crate::fake::FakeProvider::new());
        let vm = "tl-golden-win11-24h2-unsup";
        fake.add_ours(vm, MachineState::Running, BUILD_RESOURCES);
        *fake.fail_method_error.lock().unwrap() =
            Some(("send_key".to_owned(), LabError::unsupported("no keyboard")));
        let provider: Arc<dyn Provider> = fake.clone();

        let note = send_boot_prompt_keys(&provider, vm, Duration::ZERO).await;
        assert!(
            note.as_deref()
                .is_some_and(|n| n.contains("No keyboard access")),
            "{note:?}"
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|c| c.starts_with("send_key:"))
                .count(),
            1
        );

        // 2. A transient single error does not spam the job log when later presses succeed.
        let fake = Arc::new(crate::fake::FakeProvider::new());
        let vm = "tl-golden-win11-24h2-transient";
        fake.add_ours(vm, MachineState::Running, BUILD_RESOURCES);
        *fake.fail_method.lock().unwrap() =
            Some(("send_key".to_owned(), "transient monitor error".to_owned()));
        let provider: Arc<dyn Provider> = fake.clone();

        let note = send_boot_prompt_keys(&provider, vm, Duration::ZERO).await;
        assert_eq!(note, None);
        assert_eq!(
            fake.sent_keys.lock().unwrap().len(),
            BOOT_PROMPT_PRESSES - 1
        );

        // 3. If all 20 attempts fail with non-unsupported errors, emit a single warning note.
        let fake = Arc::new(crate::fake::FakeProvider::new());
        let vm = "tl-golden-win11-24h2-stopped";
        fake.add_ours(vm, MachineState::Stopped, BUILD_RESOURCES);
        let provider: Arc<dyn Provider> = fake.clone();

        let note = send_boot_prompt_keys(&provider, vm, Duration::ZERO).await;
        assert!(
            note.as_deref()
                .is_some_and(|n| n.starts_with("Warning: could not send boot-prompt key")
                    && n.contains("is not running")),
            "{note:?}"
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|c| c.starts_with("send_key:"))
                .count(),
            BOOT_PROMPT_PRESSES
        );
    }

    #[test]
    fn win_setup_ps1_never_wipes_existing_hklm_keys_with_unguarded_new_item_force() {
        let script = include_str!("templates/win-setup.ps1");
        assert!(
            script.contains("function Ensure-RegKey($path)"),
            "win-setup.ps1 must define Ensure-RegKey"
        );
        assert!(
            script.contains("if (-not (Test-Path $path)) { New-Item -Path $path -Force"),
            "Ensure-RegKey must guard New-Item -Force with Test-Path"
        );
        for (idx, line) in script.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            assert!(
                !(lower.contains("new-item")
                    && lower.contains("hklm:")
                    && lower.contains("-force")),
                "line {} has unguarded HKLM New-Item -Force (would wipe existing registry values): {trimmed}",
                idx + 1
            );
        }
    }

    #[test]
    fn win_setup_ps1_enforces_strict_step_errors_and_exit_code_checks() {
        let script = seed::WIN_SETUP_PS1;
        let step_fn_start = script
            .find("function Step($name, [scriptblock]$body)")
            .expect("Step function");
        let step_fn_end = script[step_fn_start..]
            .find("function Find-Root")
            .expect("Find-Root after Step");
        let step_fn = &script[step_fn_start..step_fn_start + step_fn_end];
        assert!(
            step_fn.contains("$ErrorActionPreference = 'Stop'"),
            "Step must enforce ErrorActionPreference = 'Stop':\n{step_fn}"
        );
        assert!(
            step_fn.contains("finally"),
            "Step should restore ErrorActionPreference in finally:\n{step_fn}"
        );

        // Both msiexec invocations check exit codes against @(0, 3010).
        let msi_checks = script.matches("$p.ExitCode -notin @(0, 3010)").count();
        assert_eq!(
            msi_checks, 2,
            "expected exit-code check @(0, 3010) on both virtio-win and qemu-ga msiexec calls"
        );

        // $virtio is validated before Join-Path in all virtio steps.
        assert!(
            script.matches("if (-not $virtio) { throw").count() >= 3,
            "all virtio steps must validate $virtio before Join-Path"
        );

        // certutil.exe and tzutil.exe check $LASTEXITCODE.
        assert!(script.contains("certutil.exe failed with exit code $LASTEXITCODE"));
        assert!(script.contains("tzutil.exe failed with exit code $LASTEXITCODE"));
    }

    #[tokio::test]
    async fn multinode_build_selects_admitted_online_node_and_marks_failed_on_disconnect() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().to_owned();
        let mut lib =
            crate::images::ImageLibrary::new(crate::catalog::Catalog::embedded().clone(), &data);
        lib.timeouts.poll = Duration::from_millis(10);
        let data_for_cfg = data.clone();
        let app = crate::test_support::test_app_custom(Arc::new(lib), move |c| {
            c.data_dir = data_for_cfg;
        })
        .await;
        let fs = Arc::new(crate::storage::fs::FakeFs::default());
        fs.mount("/", 1, "/dev/test", "8:1", 2 << 40, 1 << 40);
        fs.dir(&data.to_string_lossy());
        app.state.storage.replace_fs(fs);

        // Replace default node with two Libvirt nodes: node-a (offline) and node-b (online).
        app.state.nodes.remove(crate::db::LOCAL_NODE_ID);
        let fake_a = Arc::new(crate::fake::FakeProvider::new());
        let handle_a = Arc::new(crate::providers::NodeHandle::local(
            "node-a",
            "Node A",
            fake_a.clone(),
            512,
        ));
        if let crate::providers::NodeTransport::Local { online, .. } = &handle_a.transport {
            online.store(false, Ordering::SeqCst);
        }
        let fake_b = Arc::new(crate::fake::FakeProvider::new());
        let handle_b = Arc::new(crate::providers::NodeHandle::local(
            "node-b",
            "Node B",
            fake_b.clone(),
            512,
        ));
        app.state.nodes.register(handle_a);
        app.state.nodes.register(handle_b.clone());

        let (owner, _) = crate::db::upsert_user(&app.state.db, "multi@test.local", "Multi")
            .await
            .unwrap();
        let entry = crate::catalog::Catalog::embedded()
            .os_entry("win11-24h2")
            .unwrap()
            .clone();

        // 1. Admitted online node (node-b) is selected even though node-a sorts first and is offline.
        let resolved = resolve_build_node(&app.state, "node-b").unwrap();
        assert_eq!(resolved.id, "node-b");

        // Run a Windows build targeting node-b whose provider.create fails immediately; confirm
        // node-b (not node-a) received the call and the golden row transitions to Failed.
        if seed::xorriso_available() {
            let iso_path = data.join("images").join("iso").join("win11.iso");
            let virtio_path = data.join("images").join("iso").join("virtio.iso");
            std::fs::create_dir_all(iso_path.parent().unwrap()).unwrap();
            std::fs::write(&iso_path, b"iso").unwrap();
            std::fs::write(&virtio_path, b"virtio").unwrap();

            let mk_iso = |catalog_id: &str, path: &Path| ImageRecord {
                image: lab_core::Image {
                    id: Uuid::new_v4(),
                    catalog_id: catalog_id.to_owned(),
                    kind: lab_core::ImageKind::Iso,
                    name: catalog_id.to_owned(),
                    path: path.to_string_lossy().into_owned(),
                    state: ImageState::Ready,
                    size_bytes: Some(4),
                    sha256: None,
                    managed: true,
                    used_by: 0,
                    used_by_names: vec![],
                    job_id: None,
                    error: None,
                    created_at: crate::db::now(),
                    custom: None,
                    custom_iso: None,
                    baked_packs: vec![],
                    required_node_labels: vec![],
                },
                source_url: None,
                built_from: None,
            };
            let iso = mk_iso("win11-24h2", &iso_path);
            let virtio = mk_iso("virtio-win", &virtio_path);
            store::insert_image(&app.state.db, &iso).await.unwrap();
            store::insert_image(&app.state.db, &virtio).await.unwrap();

            *fake_b.fail_next.lock().unwrap() = Some("stop after create on node-b".into());
            let job = app
                .state
                .images
                .library()
                .unwrap()
                .start_build(&app.state, owner.id, "win11-24h2", false)
                .await
                .unwrap();

            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let j = crate::db::get_job(&app.state.db, job.id)
                    .await
                    .unwrap()
                    .unwrap();
                if matches!(j.state, lab_core::JobState::Failed) {
                    break;
                }
                assert!(Instant::now() < deadline, "build job timed out: {j:?}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(
                fake_a.calls().is_empty(),
                "offline node-a must never be touched: {:?}",
                fake_a.calls()
            );
            assert!(
                fake_b.calls().iter().any(|c| c.starts_with("create:")),
                "admitted node-b must receive the build create call: {:?}",
                fake_b.calls()
            );
        }

        // 2. If the admitted node disconnects before build_task starts, the pending golden row
        //    must be marked ImageState::Failed (never stranded as Pending).
        if let crate::providers::NodeTransport::Local { online, .. } = &handle_b.transport {
            online.store(false, Ordering::SeqCst);
        }
        let golden_id = Uuid::new_v4();
        let pending = ImageRecord {
            image: lab_core::Image {
                id: golden_id,
                catalog_id: "win11-24h2".to_owned(),
                kind: lab_core::ImageKind::Golden,
                name: "Windows 11 base image".to_owned(),
                path: String::new(),
                state: ImageState::Pending,
                size_bytes: None,
                sha256: None,
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: crate::db::now(),
                custom: None,
                custom_iso: None,
                baked_packs: vec![],
                required_node_labels: vec![],
            },
            source_url: None,
            built_from: None,
        };
        store::insert_image(&app.state.db, &pending).await.unwrap();

        let dummy_rec = pending.clone();
        let build = WindowsBuild {
            entry,
            iso: dummy_rec.clone(),
            virtio: dummy_rec,
            golden_id,
            node_id: "node-b".to_owned(),
            keep_vm_on_failure: false,
            timeouts: BuildTimeouts::default(),
            vm_prefix: GOLDEN_PREFIX.to_owned(),
        };
        let st_for_job = app.state.clone();
        let job = app
            .state
            .jobs
            .submit_with_steps(
                lab_core::JobKind::BuildGolden,
                None,
                owner.id,
                "disconnect test",
                build_steps_plan(),
                move |ctx| run_windows_build(st_for_job, ctx, build),
            )
            .await
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let final_job = loop {
            let j = crate::db::get_job(&app.state.db, job.id)
                .await
                .unwrap()
                .unwrap();
            if matches!(
                j.state,
                lab_core::JobState::Succeeded
                    | lab_core::JobState::Failed
                    | lab_core::JobState::Cancelled
            ) {
                break j;
            }
            assert!(
                Instant::now() < deadline,
                "disconnect test timed out: {j:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(final_job.state, lab_core::JobState::Failed);

        let updated = store::get_image(&app.state.db, golden_id)
            .await
            .unwrap()
            .expect("golden row exists");
        assert_eq!(
            updated.image.state,
            ImageState::Failed,
            "disconnected build node must mark golden Failed instead of leaking Pending"
        );
        assert!(
            updated
                .image
                .error
                .as_deref()
                .is_some_and(|e| e.contains("node-b")),
            "error should name disconnected admitted node: {:?}",
            updated.image.error
        );
    }
}
