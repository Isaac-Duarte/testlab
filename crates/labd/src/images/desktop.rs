//! Golden images built on a Linux cloud image (catalog `install: cloud_build`):
//! Ubuntu Desktop 24.04 is the Ubuntu Server cloud image plus `ubuntu-desktop-minimal`.
//!
//! A `tl-golden-*` build VM (the normal Linux template: UEFI, virtio, VNC) is a linked clone
//! of the cloud image with a cloud-init seed that installs the guest agent and runs
//! `templates/linux-desktop-setup.sh` (the desktop, automatic sign-in for the machine's
//! account, no screen lock). labd waits for the script's exit code through the guest agent,
//! runs `templates/linux-generalize.sh` (cloud-init clean, empty machine-id, no SSH host
//! keys; it powers the VM off), then flattens the disk into `<data_dir>/images/golden/`
//! (read-only) and deletes the VM. Clones get the usual NoCloud seed (host name, account,
//! password), so cloud-init gives each its own identity.
//!
//! Why the cloud image and not the Desktop ISO's autoinstall: it reuses the download Testlab
//! already verifies (SHA256SUMS) and the clone path Ubuntu Server uses, needs no 6 GB ISO
//! and no installer that asks for confirmation on the console. The cost: the build needs
//! the Ubuntu archive (the desktop's packages; the golden image is about 5.4 GB).

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lab_core::{
    CreateSpec, ImageState, LabError, LabResult, MachineState, OsFamily, Provider, Resources,
};
use uuid::Uuid;

use super::golden::{
    BuildLog, BuildTimeouts, Steps, build_vm_name_with, fail_image_before_node, finalize_build_vm,
    image_ref_for_record, remote_flatten_golden, resolve_build_node, save_golden,
};
use super::seed;
use super::store::{self, ImageRecord};
use crate::catalog::OsEntry;
use crate::jobs::JobCtx;
use crate::state::AppState;

/// The steps of a cloud-image build, as shown on the job.
pub const STEPS: [&str; 6] = [
    "Writing the setup seed",
    "Creating the build machine",
    "Installing the desktop",
    "Preparing the image for clones",
    "Saving the golden image",
    "Removing the build machine",
];

pub fn steps_plan() -> Vec<String> {
    STEPS.iter().map(|s| (*s).to_owned()).collect()
}

/// The build VM: enough memory for apt and GNOME's first start. The disk is the entry's
/// minimum, so every allowed machine size fits on the golden.
pub fn build_resources(o: &OsEntry) -> Resources {
    Resources {
        vcpus: 4,
        memory_mib: 4096,
        disk_gib: o.min.disk_gib.max(16),
    }
}

/// Usual length of the setup step, for the progress bar.
const EXPECT_SETUP: Duration = Duration::from_mins(25);
const CAT: &str = "/bin/cat";
const SH: &str = "/bin/sh";

pub struct CloudBuild {
    pub entry: OsEntry,
    /// The cloud image it's built on (a ready golden of the `needs` entry).
    pub base: ImageRecord,
    /// The pending golden image row to fill in.
    pub golden_id: Uuid,
    /// The compute node admitted by `start_cloud_build`.
    pub node_id: String,
    pub keep_vm_on_failure: bool,
    pub timeouts: BuildTimeouts,
    pub vm_prefix: String,
}

/// Runs in its own task, like the Windows build: a cancelled job still cleans up.
pub async fn run(st: AppState, ctx: JobCtx, b: CloudBuild) -> LabResult<()> {
    tokio::spawn(task(st, ctx, b))
        .await
        .map_err(|e| LabError::backend(format!("the build task stopped unexpectedly: {e}"), None))?
}

async fn task(st: AppState, ctx: JobCtx, b: CloudBuild) -> LabResult<()> {
    let token = ctx.cancellation().clone();
    let images = st.config.data_dir.join("images");
    let log = BuildLog::new(images.join("logs").join(format!("{}.log", ctx.id())), &ctx);
    let vm = build_vm_name_with(&b.vm_prefix, &b.entry.id);
    let work = images.join("build").join(&vm);
    let node = match resolve_build_node(&st, &b.node_id) {
        Ok(node) => node,
        Err(e) => {
            fail_image_before_node(&st, b.golden_id, &log, &e).await;
            return Err(e);
        }
    };
    let provider = node.provider();
    let _ = crate::db::register_active_build_vm(&st.db, &node.id, &vm, Some(ctx.id())).await;
    log.line(format!(
        "Building the golden image for {} ({}) on {} in VM {vm}",
        b.entry.name, b.entry.id, b.base.image.name
    ))
    .await;
    let mut steps = Steps::new(&ctx, &log, &STEPS);
    let mut created = false;
    let run = BuildRun {
        st: &st,
        node: &node,
        provider: &provider,
        b: &b,
        vm: &vm,
        work: &work,
        log: &log,
    };
    let result = tokio::select! {
        r = build(&run, &mut steps, &mut created) => r,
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
        b.golden_id,
        created,
        b.keep_vm_on_failure,
        &log,
        &result,
    )
    .await;
    result
}

/// A file's contents in the guest (`None` until the guest agent answers or if it's missing).
async fn guest_file(provider: &Arc<dyn Provider>, vm: &str, path: &str) -> Option<String> {
    let out = provider
        .as_guest()?
        .exec(vm, CAT, &[path.to_owned()], Some(Duration::from_secs(30)))
        .await
        .ok()?;
    (out.exit_code == 0).then_some(out.stdout)
}

async fn setup_log_tail(provider: &Arc<dyn Provider>, vm: &str) -> Option<String> {
    let out = provider
        .as_guest()?
        .exec(
            vm,
            "/usr/bin/tail",
            &["-n".into(), "80".into(), seed::LINUX_SETUP_LOG.into()],
            Some(Duration::from_secs(30)),
        )
        .await
        .ok()?;
    (out.exit_code == 0).then_some(out.stdout)
}

struct BuildRun<'a> {
    st: &'a AppState,
    node: &'a Arc<crate::providers::NodeHandle>,
    provider: &'a Arc<dyn Provider>,
    b: &'a CloudBuild,
    vm: &'a str,
    work: &'a Path,
    log: &'a BuildLog<'a>,
}

async fn build(
    run: &BuildRun<'_>,
    steps: &mut Steps<'_, { STEPS.len() }>,
    created: &mut bool,
) -> LabResult<()> {
    let BuildRun {
        st,
        node,
        provider,
        b,
        vm,
        work,
        log,
    } = *run;
    // 1. The seed: the setup script and the guest agent, run by cloud-init (in-memory SeedSpec
    //    for remote Protocol v2 workers; local ISO for FakeProvider tests).
    steps.begin("Writing the setup seed").await?;
    let seed_files = [
        (
            "user-data",
            seed::desktop_build_user_data("tl-golden", seed::GUEST_USER),
        ),
        (
            "meta-data",
            seed::cloud_init_meta_data(Uuid::new_v4(), "tl-golden"),
        ),
    ];
    let remote_session = node.v2_session();
    let seed_iso = work.join("seed.iso");
    if remote_session.is_none() {
        seed::write_iso(&seed_iso, "cidata", &seed_files).await?;
    }

    // 2. The build VM: a linked clone of the cloud image.
    steps.begin("Creating the build machine").await?;
    let resources = build_resources(&b.entry);
    if let Some(session) = remote_session {
        let remote_spec = lab_node::RemoteCreateSpec {
            backend_name: vm.to_owned(),
            os: OsFamily::Linux,
            os_variant: b.entry.id.clone(),
            resources: resources.clone(),
            base_image: Some(image_ref_for_record(&b.base)),
            install_media: vec![],
            seed: Some(lab_node::SeedSpec {
                volume_label: "cidata".into(),
                files: seed_files
                    .into_iter()
                    .map(|(k, v)| (k.to_owned(), v.into_bytes()))
                    .collect(),
            }),
            network: st.config.network.clone(),
            hardware: lab_core::MachineHardwareConfig::default(),
        };
        let remote = lab_node::RemoteProvider::new(session, node.kind, st.config.stop_timeout_secs);
        let bridge = crate::artifacts::JobRpcBridge::start(steps.ctx, 1, STEPS.len());
        let res = remote.create_remote(remote_spec, bridge.options()).await;
        bridge.finish().await;
        res?;
    } else {
        let spec = CreateSpec {
            backend_name: vm.to_owned(),
            os: OsFamily::Linux,
            os_variant: b.entry.id.clone(),
            resources: resources.clone(),
            base_image: Some(b.base.image.path.clone()),
            install_media: vec![seed_iso.to_string_lossy().into_owned()],
            network: st.config.network.clone(),
            hardware: lab_core::MachineHardwareConfig::default(),
        };
        provider.create(&spec).await?;
    }
    *created = true;
    log.file(format!("Base disk: {}", b.base.image.path)).await;
    log.line(format!(
        "Created {vm}: {} vCPUs, {} GB memory, {} GB disk, on the {} image",
        resources.vcpus,
        resources.memory_mib / 1024,
        resources.disk_gib,
        b.base.image.name
    ))
    .await;
    provider.start(vm).await?;

    // 3. cloud-init installs the guest agent, then the setup script runs.
    steps.begin("Installing the desktop").await?;
    let started = Instant::now();
    let code = loop {
        if started.elapsed() > b.timeouts.install {
            if let Some(l) = setup_log_tail(provider, vm).await {
                log.line(format!("--- testlab-setup.log (last lines) ---\n{l}"))
                    .await;
            }
            return Err(LabError::backend(
                format!(
                    "the desktop install didn't finish within {} minutes",
                    b.timeouts.install.as_secs() / 60
                ),
                Some(
                    "Build again with keep_vm_on_failure and look at /var/log/testlab-setup.log in the build VM; it needs the Ubuntu archive (archive.ubuntu.com) reachable.",
                ),
            ));
        }
        if provider.state(vm).await? == MachineState::Stopped {
            return Err(LabError::backend(
                "the build VM switched itself off during the desktop install",
                Some("Build again with keep_vm_on_failure and look at its console."),
            ));
        }
        if let Some(c) = guest_file(provider, vm, seed::LINUX_SETUP_DONE).await
            && !c.trim().is_empty()
        {
            break c.trim().to_owned();
        }
        let frac = started.elapsed().as_secs_f32() / EXPECT_SETUP.as_secs_f32();
        steps
            .within(
                frac.min(0.95),
                Some(&format!(
                    "{} min so far, usually about {}",
                    started.elapsed().as_secs() / 60,
                    EXPECT_SETUP.as_secs() / 60
                )),
            )
            .await?;
        tokio::time::sleep(b.timeouts.poll).await;
    };
    let tail = setup_log_tail(provider, vm).await.unwrap_or_default();
    log.file(format!("--- testlab-setup.log (last lines) ---\n{tail}"))
        .await;
    log.line(format!(
        "The desktop setup finished after {} min with exit code {code}",
        started.elapsed().as_secs() / 60
    ))
    .await;
    if code != "0" {
        log.line(format!("--- testlab-setup.log (last lines) ---\n{tail}"))
            .await;
        return Err(LabError::backend(
            format!("the desktop setup script failed (exit code {code})"),
            Some(
                "See the build log for the script's last lines. Usually the Ubuntu archive wasn't reachable; build again.",
            ),
        ));
    }

    // 4. A clean identity for clones; the script powers the VM off.
    steps.begin("Preparing the image for clones").await?;
    let out = provider
        .require_guest()?
        .exec(
            vm,
            SH,
            &["-c".into(), seed::LINUX_GENERALIZE.into()],
            Some(Duration::from_secs(300)),
        )
        .await?;
    log.line(format!(
        "generalize: exit {} {}",
        out.exit_code,
        out.stdout.trim()
    ))
    .await;
    if out.exit_code != 0 {
        return Err(LabError::backend(
            format!(
                "preparing the build VM for clones failed: {}",
                out.stderr.trim()
            ),
            Some("Build again; keep the VM (keep_vm_on_failure) to look at it."),
        ));
    }
    let started = Instant::now();
    while provider.state(vm).await? != MachineState::Stopped {
        if started.elapsed() > b.timeouts.sysprep {
            return Err(LabError::backend(
                "the build VM didn't power off after it was prepared",
                Some("Build again; keep the VM (keep_vm_on_failure) to look at its console."),
            ));
        }
        steps
            .within((started.elapsed().as_secs_f32() / 60.0).min(0.95), None)
            .await?;
        tokio::time::sleep(b.timeouts.poll.min(Duration::from_secs(3))).await;
    }

    // 5. Flatten the disk (overlay + cloud image) into an independent golden image.
    steps.begin("Saving the golden image").await?;
    let (stored_path, size, sha) = if node.is_remote() {
        remote_flatten_golden(st, steps.ctx, node, vm, 4, STEPS.len()).await?
    } else {
        let src = st
            .config
            .data_dir
            .join("machines")
            .join(vm)
            .join("disk0.qcow2");
        let stamp = crate::db::fmt_ts(crate::db::now())[..16]
            .replace([':', '-'], "")
            .replace('T', "-");
        let dest = st
            .config
            .data_dir
            .join("images")
            .join("golden")
            .join(format!("{}-{stamp}.qcow2", b.entry.id));
        let (size, sha) = save_golden(&src, &dest).await?;
        (dest.to_string_lossy().into_owned(), size, sha)
    };
    store::set_image_path(&st.db, b.golden_id, &stored_path).await?;
    // Host paths stay out of the job log (people see it); the build's log file has it.
    log.file(format!("Saved {stored_path}")).await;
    log.line(format!(
        "Saved the golden image ({:.1} GB, sha256 {sha})",
        size as f64 / 1e9
    ))
    .await;

    // 6. Remove the build VM.
    steps.begin("Removing the build machine").await?;
    provider.delete(vm).await?;
    *created = false;
    store::set_image_result(
        &st.db,
        b.golden_id,
        ImageState::Ready,
        Some(size),
        Some(&sha),
        None,
    )
    .await?;
    steps
        .ctx
        .update(format!("{} golden image is ready", b.entry.name), Some(1.0))
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cloud_build_marks_failed_when_admitted_node_is_offline() {
        let app = crate::test_support::test_app().await;
        let (owner, _) = crate::db::upsert_user(&app.state.db, "desk@test.local", "Desk")
            .await
            .unwrap();
        let entry = crate::catalog::Catalog::embedded()
            .os_entry("ubuntu-24.04-desktop")
            .unwrap()
            .clone();
        let golden_id = Uuid::new_v4();
        let pending = ImageRecord {
            image: lab_core::Image {
                id: golden_id,
                catalog_id: entry.id.clone(),
                kind: lab_core::ImageKind::Golden,
                name: "Ubuntu Desktop 24.04 base image".to_owned(),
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

        let build = CloudBuild {
            entry,
            base: pending,
            golden_id,
            node_id: "missing-node".to_owned(),
            keep_vm_on_failure: false,
            timeouts: BuildTimeouts::default(),
            vm_prefix: super::super::golden::GOLDEN_PREFIX.to_owned(),
        };
        let st_for_job = app.state.clone();
        let job = app
            .state
            .jobs
            .submit_with_steps(
                lab_core::JobKind::BuildGolden,
                None,
                owner.id,
                "cloud disconnect test",
                steps_plan(),
                move |ctx| run(st_for_job, ctx, build),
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
                "cloud build test timed out: {j:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(final_job.state, lab_core::JobState::Failed);

        let updated = store::get_image(&app.state.db, golden_id)
            .await
            .unwrap()
            .expect("golden row exists");
        assert_eq!(updated.image.state, ImageState::Failed);
    }
}
