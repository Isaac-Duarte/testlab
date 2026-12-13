//! `lab-node run`: connects outbound to `labd` over Protocol v2 WebSocket and serves
//! platform-native KVM/libvirt (Linux) or Tart (macOS) RPCs and SSRF-safe console streams.
//!
//! Secret-scrubbing invariant (§8.2): never logs bearer tokens, exec args/env/payloads,
//! file-transfer payloads, or `SeedSpec` contents.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use async_trait::async_trait;
use lab_core::{
    ApplyUpdateAck, CdromSlot, EvictCacheResponse, MachineExport, NodeCapabilities, NodeCapacity,
    NodeDoctorResponse, OsFamily, Provider, StagedUpdateInfo, WorkerUpdateBootReport,
};
use lab_node_proto::protocol::{
    ArtifactRef, ImageRef, RemoteCreateSpec, RpcError, UploadGrant, UploadedArtifact,
};
use lab_node_proto::{ConsoleDialer, NodeHooks, NodeMetricsProbe, RpcContext, WelcomeInfo};
use lab_node_worker::artifacts::{ArtifactNodeHooks, BackingScanner, sweep_orphaned_staging};
use lab_node_worker::cache::{
    ArtifactCacheConfig, ArtifactClientConfig, ArtifactHttpClients, NodeArtifactCache,
    sha256_file_blocking,
};
use lab_node_worker::client::{NodeClient, NodeClientConfig};
use semver::Version;
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::config::{WorkerConfig, write_atomic_file};
use crate::service::probe_remote_update_capable;
use crate::upgrade::{
    ApplyAction, ApplyRequest, CURRENT_VERSION, EMBEDDED_RELEASE_PUBLIC_KEYS,
    OFFICIAL_RELEASE_ORIGIN, StageProgressSink, StageReleaseParams, UpdateLastResult,
    UpdateResultOutcome, apply_request_path, clear_failed_version, confirmed_verdict_path,
    host_target_triple, load_last_result, load_pending_verify, load_update_state,
    pending_verify_path, prev_binary_path, ready_verdict_path, release_asset_filename,
    rollback_verdict_path, save_last_result, stage_release_update, staging_dir, updates_dir,
};

const DEFAULT_TRANSIENT_READY_GRACE: Duration = Duration::from_secs(30);
const MAX_RESTART_DELAY_MS: u64 = 10_000;
const POST_WATCH_SETTLE_DELAY: Duration = Duration::from_millis(350);

/// [`NodeMetricsProbe`] wrapper that populates [`NodeCapabilities::remote_update`] dynamically
/// based on `WorkerConfig::auto_update` and OS updater readiness.
pub struct UpdateCapabilitiesProbe {
    inner: Arc<dyn NodeMetricsProbe>,
    auto_update: bool,
}

impl UpdateCapabilitiesProbe {
    /// Wrap `inner` with dynamic `remote_update` capability probing.
    pub fn new(inner: Arc<dyn NodeMetricsProbe>, auto_update: bool) -> Self {
        Self { inner, auto_update }
    }
}

#[async_trait]
impl NodeMetricsProbe for UpdateCapabilitiesProbe {
    async fn sample_capacity(&self, effective_max_vms: Option<u32>) -> NodeCapacity {
        self.inner.sample_capacity(effective_max_vms).await
    }

    async fn probe_capabilities(&self) -> NodeCapabilities {
        let mut caps = self.inner.probe_capabilities().await;
        caps.remote_update = probe_remote_update_capable(self.auto_update).await;
        caps
    }
}

/// [`NodeHooks`] wrapper that serves `NodeRpcOp::Doctor` by running this binary's platform
/// diagnostic suite ([`crate::doctor::collect_checks`]) while delegating all other hooks to
/// `inner`.
pub struct DoctorNodeHooks {
    inner: Arc<dyn NodeHooks>,
    node_id: String,
    data_dir: PathBuf,
}

impl DoctorNodeHooks {
    /// Wrap `inner` with live `lab-node doctor` execution for `node_id` rooted at `data_dir`.
    pub fn new(
        inner: Arc<dyn NodeHooks>,
        node_id: impl Into<String>,
        data_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            inner,
            node_id: node_id.into(),
            data_dir: data_dir.into(),
        }
    }
}

#[async_trait]
impl NodeHooks for DoctorNodeHooks {
    async fn on_welcome(&self, welcome: &WelcomeInfo) -> Result<(), RpcError> {
        self.inner.on_welcome(welcome).await
    }

    async fn on_welcome_update_only(
        &self,
        protocol_version: u32,
        controller_version: Option<&str>,
    ) -> Result<(), RpcError> {
        self.inner
            .on_welcome_update_only(protocol_version, controller_version)
            .await
    }

    async fn create_remote(
        &self,
        spec: &RemoteCreateSpec,
        ctx: &RpcContext,
    ) -> Result<Option<String>, RpcError> {
        self.inner.create_remote(spec, ctx).await
    }

    async fn attach_media_remote(
        &self,
        backend_ref: &str,
        media: &ImageRef,
        target_dev: Option<&str>,
        ctx: &RpcContext,
    ) -> Result<Option<CdromSlot>, RpcError> {
        self.inner
            .attach_media_remote(backend_ref, media, target_dev, ctx)
            .await
    }

    async fn ensure_image(&self, image: &ImageRef, ctx: &RpcContext) -> Result<(), RpcError> {
        self.inner.ensure_image(image, ctx).await
    }

    async fn evict_image(&self, sha256: &str, ctx: &RpcContext) -> Result<bool, RpcError> {
        self.inner.evict_image(sha256, ctx).await
    }

    async fn doctor(&self, _ctx: &RpcContext) -> Result<NodeDoctorResponse, RpcError> {
        let checks = crate::doctor::collect_checks(&self.data_dir).await;
        Ok(NodeDoctorResponse::from_checks(
            &self.node_id,
            checks,
            OffsetDateTime::now_utc(),
        ))
    }

    async fn evict_cache(
        &self,
        sha256s: &[String],
        all_unused: bool,
        ctx: &RpcContext,
    ) -> Result<EvictCacheResponse, RpcError> {
        self.inner.evict_cache(sha256s, all_unused, ctx).await
    }

    async fn flatten_and_upload(
        &self,
        backend_ref: &str,
        upload: &UploadGrant,
        ctx: &RpcContext,
    ) -> Result<UploadedArtifact, RpcError> {
        self.inner
            .flatten_and_upload(backend_ref, upload, ctx)
            .await
    }

    async fn export_and_upload(
        &self,
        backend_ref: &str,
        upload: &UploadGrant,
        ctx: &RpcContext,
    ) -> Result<UploadedArtifact, RpcError> {
        self.inner.export_and_upload(backend_ref, upload, ctx).await
    }

    async fn import_from_artifact(
        &self,
        export: &MachineExport,
        artifact: &ArtifactRef,
        base_image: Option<&ImageRef>,
        ctx: &RpcContext,
    ) -> Result<String, RpcError> {
        self.inner
            .import_from_artifact(export, artifact, base_image, ctx)
            .await
    }
}

/// [`NodeHooks`] wrapper implementing Protocol v2 remote updates (`StageUpdate`, `ApplyUpdate`,
/// `ConfirmUpdate`, `RollbackUpdate`), boot update reporting (`pending-verify.json` /
/// `last-result.json`), and transient controller-restart readiness (`ready.<nonce>`).
pub struct UpdateNodeHooks {
    inner: Arc<dyn NodeHooks>,
    cfg: WorkerConfig,
    config_path: PathBuf,
    http_base: String,
    node_token: Zeroizing<String>,
    cf_service_token: Option<(String, Zeroizing<String>)>,
    current_version: String,
    target_triple: String,
    public_keys: Vec<String>,
    github_origin: String,
    allow_private_github: bool,
    transient_ready_grace: Duration,
    remote_update_capable_override: Option<bool>,
    first_transient_error_at: Mutex<Option<Instant>>,
    ready_written_nonce: Mutex<Option<String>>,
}

impl UpdateNodeHooks {
    /// Wrap `inner` with remote update orchestration backed by `cfg` and `config_path`.
    pub fn new(
        inner: Arc<dyn NodeHooks>,
        cfg: WorkerConfig,
        config_path: PathBuf,
        http_base: String,
        node_token: Zeroizing<String>,
        cf_service_token: Option<(String, Zeroizing<String>)>,
    ) -> Self {
        Self {
            inner,
            cfg,
            config_path,
            http_base,
            node_token,
            cf_service_token,
            current_version: CURRENT_VERSION.to_owned(),
            target_triple: host_target_triple().to_owned(),
            public_keys: EMBEDDED_RELEASE_PUBLIC_KEYS
                .iter()
                .map(|k| (*k).to_owned())
                .collect(),
            github_origin: OFFICIAL_RELEASE_ORIGIN.to_owned(),
            allow_private_github: false,
            transient_ready_grace: DEFAULT_TRANSIENT_READY_GRACE,
            remote_update_capable_override: None,
            first_transient_error_at: Mutex::new(None),
            ready_written_nonce: Mutex::new(None),
        }
    }

    fn reset_transient_tracker(&self) {
        *self
            .first_transient_error_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .ready_written_nonce
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    async fn mark_rollback_reported(&self) {
        let root = updates_dir(&self.cfg.data_dir);
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(Some(mut last)) = load_last_result(&root)
                && last.outcome == UpdateResultOutcome::RolledBack
                && !last.reported
            {
                last.reported = true;
                let _ = save_last_result(&root, &last);
            }
        })
        .await;
    }

    async fn is_remote_update_capable(&self) -> bool {
        if let Some(override_val) = self.remote_update_capable_override {
            return override_val && self.cfg.auto_update;
        }
        probe_remote_update_capable(self.cfg.auto_update).await
    }
}

#[cfg(target_os = "macos")]
fn spawn_detached_launchd_applier(config_path: &Path, action: &str) -> anyhow::Result<()> {
    let exe = std::env::current_exe().context("failed to resolve current lab-node executable")?;
    std::process::Command::new(exe)
        .arg("apply-staged-update")
        .arg("--launchd")
        .arg("--action")
        .arg(action)
        .arg("--config")
        .arg(config_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("failed to spawn detached macOS update watchdog")?;
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the macOS spawn signature returning anyhow::Result<()>"
)]
fn spawn_detached_launchd_applier(_config_path: &Path, _action: &str) -> anyhow::Result<()> {
    Ok(())
}

#[async_trait]
impl NodeHooks for UpdateNodeHooks {
    async fn on_welcome(&self, welcome: &WelcomeInfo) -> Result<(), RpcError> {
        self.reset_transient_tracker();
        self.mark_rollback_reported().await;
        self.inner.on_welcome(welcome).await
    }

    async fn on_welcome_update_only(
        &self,
        protocol_version: u32,
        controller_version: Option<&str>,
    ) -> Result<(), RpcError> {
        self.reset_transient_tracker();
        self.mark_rollback_reported().await;
        self.inner
            .on_welcome_update_only(protocol_version, controller_version)
            .await
    }

    async fn boot_update_report(&self) -> Option<WorkerUpdateBootReport> {
        let root = updates_dir(&self.cfg.data_dir);
        tokio::task::spawn_blocking(move || {
            if let Ok(Some(pending)) = load_pending_verify(&root) {
                return Some(WorkerUpdateBootReport::PendingVerification {
                    update_id: pending.update_id,
                    previous_version: pending.from_version,
                });
            }
            if let Ok(Some(last)) = load_last_result(&root)
                && last.outcome == UpdateResultOutcome::RolledBack
                && !last.reported
            {
                return Some(WorkerUpdateBootReport::RolledBack {
                    update_id: last.update_id,
                    attempted_version: last.attempted_version,
                    reason: last.reason,
                });
            }
            None
        })
        .await
        .ok()
        .flatten()
    }

    async fn on_connect_error(&self, transient: bool, error: &str) {
        let root = updates_dir(&self.cfg.data_dir);
        let pending = tokio::task::spawn_blocking(move || load_pending_verify(&root))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten();
        let Some(pending) = pending else {
            self.reset_transient_tracker();
            return;
        };

        if !transient {
            // Hard authentication or protocol errors MUST NOT trigger `ready.<nonce>`; allow the
            // OS applier to roll back cleanly.
            self.reset_transient_tracker();
            tracing::warn!(
                update_id = %pending.update_id,
                error,
                "non-transient controller handshake error during pending update verification; holding ready verdict"
            );
            return;
        }

        let elapsed = {
            let mut guard = self
                .first_transient_error_at
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let started = *guard.get_or_insert_with(Instant::now);
            started.elapsed()
        };

        if elapsed < self.transient_ready_grace {
            return;
        }

        let already_written = {
            let guard = self
                .ready_written_nonce
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.as_deref() == Some(pending.nonce.as_str())
        };
        if already_written {
            return;
        }

        let ready_path = ready_verdict_path(&updates_dir(&self.cfg.data_dir), &pending.nonce);
        let nonce = pending.nonce.clone();
        let write_ok =
            tokio::task::spawn_blocking(move || write_atomic_file(&ready_path, b"ready\n", 0o644))
                .await
                .is_ok_and(|r| r.is_ok());
        if write_ok {
            *self
                .ready_written_nonce
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(nonce);
            tracing::info!(
                update_id = %pending.update_id,
                elapsed_secs = elapsed.as_secs(),
                "wrote local readiness verdict during transient controller outage; rollback backup remains armed"
            );
        }
    }

    async fn create_remote(
        &self,
        spec: &RemoteCreateSpec,
        ctx: &RpcContext,
    ) -> Result<Option<String>, RpcError> {
        self.inner.create_remote(spec, ctx).await
    }

    async fn attach_media_remote(
        &self,
        backend_ref: &str,
        media: &ImageRef,
        target_dev: Option<&str>,
        ctx: &RpcContext,
    ) -> Result<Option<CdromSlot>, RpcError> {
        self.inner
            .attach_media_remote(backend_ref, media, target_dev, ctx)
            .await
    }

    async fn ensure_image(&self, image: &ImageRef, ctx: &RpcContext) -> Result<(), RpcError> {
        self.inner.ensure_image(image, ctx).await
    }

    async fn evict_image(&self, sha256: &str, ctx: &RpcContext) -> Result<bool, RpcError> {
        self.inner.evict_image(sha256, ctx).await
    }

    async fn doctor(&self, ctx: &RpcContext) -> Result<NodeDoctorResponse, RpcError> {
        self.inner.doctor(ctx).await
    }

    async fn evict_cache(
        &self,
        sha256s: &[String],
        all_unused: bool,
        ctx: &RpcContext,
    ) -> Result<EvictCacheResponse, RpcError> {
        self.inner.evict_cache(sha256s, all_unused, ctx).await
    }

    async fn flatten_and_upload(
        &self,
        backend_ref: &str,
        upload: &UploadGrant,
        ctx: &RpcContext,
    ) -> Result<UploadedArtifact, RpcError> {
        self.inner
            .flatten_and_upload(backend_ref, upload, ctx)
            .await
    }

    async fn export_and_upload(
        &self,
        backend_ref: &str,
        upload: &UploadGrant,
        ctx: &RpcContext,
    ) -> Result<UploadedArtifact, RpcError> {
        self.inner.export_and_upload(backend_ref, upload, ctx).await
    }

    async fn import_from_artifact(
        &self,
        export: &MachineExport,
        artifact: &ArtifactRef,
        base_image: Option<&ImageRef>,
        ctx: &RpcContext,
    ) -> Result<String, RpcError> {
        self.inner
            .import_from_artifact(export, artifact, base_image, ctx)
            .await
    }

    async fn stage_update(
        &self,
        _update_id: Uuid,
        target_version: &str,
        retry_failed: bool,
        ctx: &RpcContext,
    ) -> Result<StagedUpdateInfo, RpcError> {
        if !self.cfg.auto_update {
            return Err(RpcError::unsupported(
                "Remote updates are disabled by worker configuration (auto_update = false)",
                Some("Set auto_update = true in config.toml to enable remote updates."),
            ));
        }

        let current = Version::parse(self.current_version.trim().trim_start_matches('v'))
            .map_err(|e| RpcError::backend(format!("Invalid worker semver: {e}"), None))?;
        let target =
            Version::parse(target_version.trim().trim_start_matches('v')).map_err(|e| {
                RpcError::invalid(
                    format!("Invalid target version {target_version:?}: {e}"),
                    None,
                )
            })?;

        if target < current {
            return Err(RpcError::invalid(
                format!("Refusing remote downgrade from v{current} to v{target}"),
                Some("Remote updates only allow upgrading to a newer version."),
            ));
        }
        if target == current {
            let cancel = ctx.cancel_token().clone();
            let sha256 = tokio::task::spawn_blocking(move || {
                std::env::current_exe()
                    .ok()
                    .and_then(|p| sha256_file_blocking(&p, &cancel).ok())
                    .map(|(hex, _)| hex)
                    .unwrap_or_default()
            })
            .await
            .unwrap_or_default();
            return Ok(StagedUpdateInfo {
                target_version: target.to_string(),
                target_triple: self.target_triple.clone(),
                sha256,
                already_installed: true,
            });
        }

        // Enforce local failed_versions guard (clearable only via explicit retry_failed = true).
        let upd_root = updates_dir(&self.cfg.data_dir);
        let target_norm = target.to_string();
        let failed_check = tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
            if retry_failed {
                let _ = clear_failed_version(&upd_root, &target_norm)?;
                return Ok(false);
            }
            let state = load_update_state(&upd_root)?;
            Ok(state.failed_versions.iter().any(|v| v == &target_norm))
        })
        .await
        .map_err(|e| RpcError::backend(format!("Update state task panicked: {e}"), None))?
        .map_err(|e| RpcError::backend(format!("Failed to read update state: {e:#}"), None))?;

        if failed_check {
            return Err(RpcError::conflict(
                format!(
                    "Version v{target} previously failed or rolled back on this node; refusing automated retry"
                ),
                Some(
                    "Trigger a manual update with retry_failed enabled after resolving host issues.",
                ),
            ));
        }

        let key_refs: Vec<&str> = self.public_keys.iter().map(String::as_str).collect();
        let sink = StageProgressSink::from_rpc(ctx.clone());
        let staged = stage_release_update(
            &StageReleaseParams {
                update_source: self.cfg.update_source,
                controller_http_base: Some(&self.http_base),
                node_token: Some(&self.node_token),
                cf_service_token: self.cf_service_token.as_ref(),
                ca_cert: self.cfg.ca_cert.as_deref(),
                data_dir: &self.cfg.data_dir,
                current_version: &current,
                target_version: &target,
                target_triple: &self.target_triple,
                public_keys: &key_refs,
                github_origin: &self.github_origin,
                allow_private_github: self.allow_private_github,
                allow_downgrade: false,
                check_magic: true,
                enforce_codesign: cfg!(target_os = "macos"),
            },
            &sink,
            ctx.cancel_token(),
        )
        .await
        .map_err(|e| {
            if ctx.is_cancelled() {
                RpcError::cancelled("Update staging cancelled")
            } else {
                RpcError::backend(format!("Failed to stage v{target}: {e:#}"), None)
            }
        })?;

        Ok(StagedUpdateInfo {
            target_version: target.to_string(),
            target_triple: self.target_triple.clone(),
            sha256: staged.sha256,
            already_installed: false,
        })
    }

    async fn apply_update(
        &self,
        update_id: Uuid,
        target_version: &str,
        expected_sha256: &str,
        restart_delay_ms: u64,
        _ctx: &RpcContext,
    ) -> Result<ApplyUpdateAck, RpcError> {
        if !self.is_remote_update_capable().await {
            return Err(RpcError::unsupported(
                "Remote update applier is not ready on this node",
                Some(
                    "Run `sudo lab-node service install` on Linux or install into ~/.local/share/lab-node/bin on macOS.",
                ),
            ));
        }

        let current = Version::parse(self.current_version.trim().trim_start_matches('v'))
            .map_err(|e| RpcError::backend(format!("Invalid worker semver: {e}"), None))?;
        let target =
            Version::parse(target_version.trim().trim_start_matches('v')).map_err(|e| {
                RpcError::invalid(
                    format!("Invalid target version {target_version:?}: {e}"),
                    None,
                )
            })?;
        if target <= current {
            return Err(RpcError::invalid(
                format!("Refusing apply of v{target} on worker running v{current}"),
                None,
            ));
        }
        let sha = lab_node_proto::normalize_sha256(expected_sha256)
            .map_err(|e| RpcError::invalid(format!("Invalid expected_sha256: {e}"), None))?;

        let filename = release_asset_filename(&target, &self.target_triple);
        let stage_root = staging_dir(&self.cfg.data_dir);
        let staged_bin = stage_root.join(&filename);
        let staged_sig = stage_root.join(format!("{filename}.minisig"));
        if !tokio::fs::try_exists(&staged_bin).await.unwrap_or(false)
            || !tokio::fs::try_exists(&staged_sig).await.unwrap_or(false)
        {
            return Err(RpcError::conflict(
                format!("Staged release files for v{target} are missing"),
                Some("Run StageUpdate before ApplyUpdate."),
            ));
        }

        let req = ApplyRequest {
            action: ApplyAction::Apply,
            update_id,
            target_version: Some(target.to_string()),
            expected_sha256: Some(sha),
            staged_filename: Some(filename),
            reason: None,
        };
        let req_bytes = serde_json::to_vec_pretty(&req).map_err(|e| {
            RpcError::backend(format!("Failed to serialize apply request: {e}"), None)
        })?;
        let req_path = apply_request_path(&updates_dir(&self.cfg.data_dir));
        let delay = Duration::from_millis(restart_delay_ms.min(MAX_RESTART_DELAY_MS));
        let config_path = self.config_path.clone();

        // Delay briefly so `NodeClient` flushes `UpdateApplying` + WebSocket Close before the OS
        // applier restarts `lab-node`.
        tokio::spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            match tokio::task::spawn_blocking(move || {
                write_atomic_file(&req_path, &req_bytes, 0o644)
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(io)) => {
                    tracing::error!(error = %io, "failed to write apply.request");
                    return;
                }
                Err(e) => {
                    tracing::error!(error = %e, "apply.request write task panicked");
                    return;
                }
            }
            if cfg!(target_os = "macos") {
                let cfg_p = config_path.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(e) = spawn_detached_launchd_applier(&cfg_p, "apply") {
                        tracing::error!(error = %e, "failed to spawn macOS apply-staged-update watchdog");
                    }
                })
                .await;
            }
        });

        Ok(ApplyUpdateAck { will_restart: true })
    }

    async fn confirm_update(&self, update_id: Uuid, _ctx: &RpcContext) -> Result<(), RpcError> {
        let upd_root = updates_dir(&self.cfg.data_dir);
        let root_read = upd_root.clone();
        let pending = tokio::task::spawn_blocking(move || load_pending_verify(&root_read))
            .await
            .map_err(|e| RpcError::backend(format!("load_pending_verify panicked: {e}"), None))?
            .map_err(|e| {
                RpcError::backend(format!("Failed to read pending-verify.json: {e:#}"), None)
            })?;
        let Some(pending) = pending else {
            return Ok(());
        };
        if pending.update_id != update_id {
            return Err(RpcError::conflict(
                format!(
                    "ConfirmUpdate update_id {update_id} does not match pending update {}",
                    pending.update_id
                ),
                None,
            ));
        }

        // Write `confirmed.<nonce>` for an active applier watch loop.
        let conf_path = confirmed_verdict_path(&upd_root, &pending.nonce);
        let ready_path = ready_verdict_path(&upd_root, &pending.nonce);
        tokio::task::spawn_blocking(move || write_atomic_file(&conf_path, b"confirmed\n", 0o644))
            .await
            .map_err(|e| RpcError::backend(format!("write confirmed verdict panicked: {e}"), None))?
            .map_err(|e| {
                RpcError::backend(format!("Failed to write confirmed verdict: {e:#}"), None)
            })?;

        let post_watch = tokio::fs::try_exists(&ready_path).await.unwrap_or(false)
            || OffsetDateTime::now_utc().unix_timestamp() > pending.deadline_unix;
        if post_watch {
            tokio::time::sleep(POST_WATCH_SETTLE_DELAY).await;
            if tokio::fs::try_exists(pending_verify_path(&upd_root))
                .await
                .unwrap_or(false)
            {
                if cfg!(target_os = "macos") {
                    // LaunchAgent owns its binary dir on macOS: clean up directly in-process.
                    let root_clean = upd_root.clone();
                    let nonce = pending.nonce.clone();
                    let from_v = pending.from_version.clone();
                    let to_v = pending.to_version.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Ok(exe) = std::env::current_exe() {
                            let _ = std::fs::remove_file(prev_binary_path(&exe));
                        }
                        let _ = std::fs::remove_file(pending_verify_path(&root_clean));
                        let _ = std::fs::remove_file(confirmed_verdict_path(&root_clean, &nonce));
                        let _ = std::fs::remove_file(ready_verdict_path(&root_clean, &nonce));
                        let _ = std::fs::remove_file(rollback_verdict_path(&root_clean, &nonce));
                        let _ = save_last_result(
                            &root_clean,
                            &UpdateLastResult {
                                update_id,
                                outcome: UpdateResultOutcome::Succeeded,
                                from_version: from_v,
                                attempted_version: to_v,
                                reason: "Update confirmed".into(),
                                timestamp_unix: OffsetDateTime::now_utc().unix_timestamp(),
                                reported: true,
                            },
                        );
                    })
                    .await;
                } else {
                    // Linux: trigger post-watch `action: "commit"` via `lab-node-updater.path`.
                    let req = ApplyRequest {
                        action: ApplyAction::Commit,
                        update_id,
                        target_version: None,
                        expected_sha256: None,
                        staged_filename: None,
                        reason: None,
                    };
                    let bytes = serde_json::to_vec_pretty(&req).map_err(|e| {
                        RpcError::backend(format!("Failed to serialize commit request: {e}"), None)
                    })?;
                    let req_path = apply_request_path(&upd_root);
                    tokio::task::spawn_blocking(move || {
                        write_atomic_file(&req_path, &bytes, 0o644)
                    })
                    .await
                    .map_err(|e| {
                        RpcError::backend(format!("write commit request panicked: {e}"), None)
                    })?
                    .map_err(|e| {
                        RpcError::backend(
                            format!("Failed to write commit apply.request: {e:#}"),
                            None,
                        )
                    })?;
                }
            }
        }

        Ok(())
    }

    async fn rollback_update(
        &self,
        update_id: Uuid,
        reason: &str,
        _ctx: &RpcContext,
    ) -> Result<(), RpcError> {
        let upd_root = updates_dir(&self.cfg.data_dir);
        let root_read = upd_root.clone();
        let pending = tokio::task::spawn_blocking(move || load_pending_verify(&root_read))
            .await
            .map_err(|e| RpcError::backend(format!("load_pending_verify panicked: {e}"), None))?
            .map_err(|e| {
                RpcError::backend(format!("Failed to read pending-verify.json: {e:#}"), None)
            })?
            .ok_or_else(|| {
                RpcError::conflict(
                    "No pending update armed for rollback",
                    Some("RollbackUpdate is only valid while an unconfirmed update is pending."),
                )
            })?;
        if pending.update_id != update_id {
            return Err(RpcError::conflict(
                format!(
                    "RollbackUpdate update_id {update_id} does not match pending update {}",
                    pending.update_id
                ),
                None,
            ));
        }

        // Write `rollback.<nonce>` for an active applier watch loop.
        let rb_path = rollback_verdict_path(&upd_root, &pending.nonce);
        let ready_path = ready_verdict_path(&upd_root, &pending.nonce);
        let reason_bytes = reason.as_bytes().to_vec();
        tokio::task::spawn_blocking(move || write_atomic_file(&rb_path, &reason_bytes, 0o644))
            .await
            .map_err(|e| RpcError::backend(format!("write rollback verdict panicked: {e}"), None))?
            .map_err(|e| {
                RpcError::backend(format!("Failed to write rollback verdict: {e:#}"), None)
            })?;

        let post_watch = tokio::fs::try_exists(&ready_path).await.unwrap_or(false)
            || OffsetDateTime::now_utc().unix_timestamp() > pending.deadline_unix;
        if post_watch {
            tokio::time::sleep(POST_WATCH_SETTLE_DELAY).await;
            if tokio::fs::try_exists(pending_verify_path(&upd_root))
                .await
                .unwrap_or(false)
            {
                let req = ApplyRequest {
                    action: ApplyAction::Rollback,
                    update_id,
                    target_version: None,
                    expected_sha256: None,
                    staged_filename: None,
                    reason: Some(reason.to_owned()),
                };
                let bytes = serde_json::to_vec_pretty(&req).map_err(|e| {
                    RpcError::backend(format!("Failed to serialize rollback request: {e}"), None)
                })?;
                let req_path = apply_request_path(&upd_root);
                tokio::task::spawn_blocking(move || write_atomic_file(&req_path, &bytes, 0o644))
                    .await
                    .map_err(|e| {
                        RpcError::backend(format!("write rollback request panicked: {e}"), None)
                    })?
                    .map_err(|e| {
                        RpcError::backend(
                            format!("Failed to write rollback apply.request: {e:#}"),
                            None,
                        )
                    })?;

                if cfg!(target_os = "macos") {
                    let cfg_p = self.config_path.clone();
                    tokio::task::spawn_blocking(move || {
                        spawn_detached_launchd_applier(&cfg_p, "rollback")
                    })
                    .await
                    .map_err(|e| RpcError::backend(format!("spawn rollback panicked: {e}"), None))?
                    .map_err(|e| {
                        RpcError::backend(
                            format!("Failed to launch macOS rollback watchdog: {e:#}"),
                            None,
                        )
                    })?;
                }
            }
        }

        Ok(())
    }
}

/// Platform-specific worker runtime components wired into [`NodeClient`].
pub struct PlatformRuntime {
    pub provider: Arc<dyn Provider>,
    pub metrics: Arc<dyn NodeMetricsProbe>,
    pub console_dialer: Arc<dyn ConsoleDialer>,
    pub hooks: Arc<dyn NodeHooks>,
    pub backing_scanner: BackingScanner,
    pub supported_os: Vec<OsFamily>,
}

/// Construct the platform-native provider, metrics probe, SSRF-safe console dialer, and
/// ADR-0003 `Welcome` gating hooks for this host OS.
pub fn build_platform_runtime(cfg: &WorkerConfig) -> PlatformRuntime {
    #[cfg(target_os = "linux")]
    {
        let mut lv_cfg = lab_libvirt::LibvirtConfig::new(cfg.data_dir.join("machines"));
        lv_cfg.default_network.clone_from(&cfg.default_network);
        lv_cfg.name_prefix.clone_from(&cfg.name_prefix);
        lv_cfg.tc_command.clone_from(&cfg.tc_command);
        lv_cfg.secure_boot_keys_dir = Some(cfg.data_dir.join("firmware"));
        // ADR-0003: instance_id remains empty until Welcome delivers labd_instance_id.

        let gated = Arc::new(lab_libvirt::GatedLibvirtProvider::new(
            &cfg.libvirt_uri,
            lv_cfg,
        ));
        let metrics = Arc::new(
            lab_libvirt::LinuxNodeMetricsProbe::new(&cfg.data_dir, cfg.memory_reserve_mib)
                .with_provider(gated.clone())
                .with_tc_command(cfg.tc_command.clone()),
        );
        let dialer = Arc::new(lab_libvirt::LibvirtConsoleDialer::new(gated.clone()));
        let hooks = Arc::new(lab_libvirt::LibvirtWelcomeHooks::new(
            gated.clone(),
            Some(metrics.clone()),
        ));
        let backing_scanner =
            backing_scanner_with_media(cfg.data_dir.join("machines"), gated.clone());

        PlatformRuntime {
            provider: gated,
            metrics,
            console_dialer: dialer,
            hooks,
            backing_scanner,
            supported_os: vec![OsFamily::Windows, OsFamily::Linux],
        }
    }

    #[cfg(target_os = "macos")]
    {
        let max_vms = cfg.max_vms.unwrap_or(1).clamp(1, 2);
        let tart_cfg = lab_tart::node::NodeConfig {
            tart_bin: cfg.tart_bin.clone(),
            data_dir: cfg.data_dir.clone(),
            display: cfg.display.clone(),
            suspendable: cfg.suspendable,
            memory_reserve_mib: cfg.memory_reserve_mib,
            max_vms,
            ..lab_tart::node::NodeConfig::default()
        };
        let runner = Arc::new(lab_tart::node::RealTartRunner::new(&tart_cfg));
        let provider = Arc::new(lab_tart::LocalTartProvider::new(runner.clone(), max_vms));
        let host_metrics = Arc::new(lab_tart::node::MacOsMetrics::new(cfg.memory_reserve_mib));
        let metrics = Arc::new(lab_tart::MacNodeMetricsProbe::new(
            runner,
            host_metrics,
            max_vms,
            cfg.suspendable,
        ));
        let dialer = Arc::new(lab_tart::TartConsoleDialer::new(provider.clone()));
        let hooks = Arc::new(lab_tart::TartWelcomeHooks::new(
            provider.clone(),
            Some(metrics.clone()),
        ));
        let backing_scanner = default_backing_scanner(cfg.data_dir.join("machines"));

        PlatformRuntime {
            provider,
            metrics,
            console_dialer: dialer,
            hooks,
            backing_scanner,
            supported_os: vec![OsFamily::MacOs],
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        compile_error!("lab-node only supports Linux (KVM/libvirt) and macOS (Tart)");
    }
}

/// Platform backing-file + mounted-CD-ROM scanner for safe cache LRU eviction on Linux KVM.
#[cfg(target_os = "linux")]
fn backing_scanner_with_media(
    machines_dir: PathBuf,
    provider: Arc<lab_libvirt::GatedLibvirtProvider>,
) -> BackingScanner {
    Arc::new(move || {
        let (mut paths, mut shas) = lab_libvirt::storage::scan_active_backing_refs(&machines_dir);
        lab_libvirt::storage::merge_media_refs(
            &mut paths,
            &mut shas,
            provider.attached_media_paths(),
        );
        Ok((paths, shas))
    })
}

/// Default platform backing-file scanner for safe cache LRU eviction.
pub fn default_backing_scanner(machines_dir: PathBuf) -> BackingScanner {
    #[cfg(target_os = "linux")]
    {
        Arc::new(move || {
            Ok(lab_libvirt::storage::scan_active_backing_refs(
                &machines_dir,
            ))
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = machines_dir;
        Arc::new(|| {
            Ok((
                std::collections::HashSet::new(),
                std::collections::HashSet::new(),
            ))
        })
    }
}

/// Load credentials from `cfg`, build [`NodeClient`], and run until `shutdown` is cancelled.
pub async fn run_worker(
    cfg: WorkerConfig,
    config_path: &Path,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    let token = cfg
        .load_token()
        .context("failed to load persistent node token (run `lab-node join` first)")?;
    let cf_service_token = cfg.load_cf_service_token()?;
    let ws_url = cfg.ws_url()?;
    let http_base = cfg.http_base_url()?;

    std::fs::create_dir_all(&cfg.data_dir)
        .with_context(|| format!("failed to create data_dir {}", cfg.data_dir.display()))?;

    let staging = cfg.data_dir.join("staging");
    sweep_orphaned_staging(&staging);

    let runtime = build_platform_runtime(&cfg);
    let metrics = Arc::new(UpdateCapabilitiesProbe::new(
        runtime.metrics,
        cfg.auto_update,
    ));

    let mut artifact_http_cfg = ArtifactClientConfig::new(&http_base, token.as_str());
    artifact_http_cfg
        .cf_service_token
        .clone_from(&cf_service_token);
    artifact_http_cfg.ca_cert.clone_from(&cfg.ca_cert);
    artifact_http_cfg.insecure_http = cfg.insecure_http;
    artifact_http_cfg
        .allow_storage_origin
        .clone_from(&cfg.allow_storage_origin);
    let artifact_clients = Arc::new(
        ArtifactHttpClients::new(artifact_http_cfg)
            .map_err(|e| anyhow::anyhow!("failed to configure artifact HTTP clients: {e}"))?,
    );

    let mut cache_cfg = ArtifactCacheConfig::new(&cfg.data_dir);
    cache_cfg
        .local_artifact_dir
        .clone_from(&cfg.local_artifact_dir);
    let cache = Arc::new(NodeArtifactCache::new(cache_cfg));
    let machines_dir = cfg.data_dir.join("machines");
    let max_cache_bytes = cfg
        .max_cache_gib
        .map(|g| g.saturating_mul(1024 * 1024 * 1024));
    let artifact_hooks = Arc::new(ArtifactNodeHooks::new(
        runtime.hooks,
        runtime.provider.clone(),
        artifact_clients,
        cache,
        machines_dir,
        staging,
        max_cache_bytes,
        runtime.backing_scanner,
    ));
    let doctor_hooks = Arc::new(DoctorNodeHooks::new(
        artifact_hooks,
        cfg.node_id.clone(),
        cfg.data_dir.clone(),
    ));
    let worker_hooks = Arc::new(UpdateNodeHooks::new(
        doctor_hooks,
        cfg.clone(),
        config_path.to_path_buf(),
        http_base,
        token.clone(),
        cf_service_token.clone(),
    ));

    let mut client_cfg = NodeClientConfig::new(
        ws_url,
        cfg.node_id.clone(),
        cfg.node_name.clone(),
        token.as_str(),
        runtime.supported_os,
    );
    env!("CARGO_PKG_VERSION").clone_into(&mut client_cfg.node_version);
    client_cfg.ca_cert = cfg.ca_cert.clone();
    client_cfg.cf_service_token = cf_service_token;
    client_cfg.max_vms = cfg.max_vms;
    client_cfg.staging_dir = cfg.data_dir.join("xfer");

    tracing::info!(
        node_id = %client_cfg.node_id,
        node_name = %client_cfg.node_name,
        provider = ?runtime.provider.kind(),
        data_dir = %cfg.data_dir.display(),
        auto_update = cfg.auto_update,
        update_source = %cfg.update_source,
        "starting lab-node worker daemon"
    );

    let client = NodeClient::new(
        client_cfg,
        runtime.provider,
        metrics,
        runtime.console_dialer,
    )
    .with_hooks(worker_hooks);

    client
        .run_forever(shutdown)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lab_node_proto::DefaultNodeHooks;

    use crate::upgrade::{PendingVerify, record_failed_version};

    #[tokio::test]
    async fn doctor_node_hooks_executes_platform_checks() {
        let tmp = tempfile::tempdir().unwrap();
        let hooks = DoctorNodeHooks::new(Arc::new(DefaultNodeHooks), "node-doc-1", tmp.path());
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let ctx = RpcContext::new(42, tx, CancellationToken::new());

        let resp = hooks.doctor(&ctx).await.unwrap();
        assert_eq!(resp.node_id, "node-doc-1");
        assert!(!resp.checks.is_empty());
        assert!(!resp.summary.is_empty());
        assert!((0..=2).contains(&resp.exit_code));
    }

    #[tokio::test]
    async fn update_node_hooks_reports_pending_and_rolled_back_and_writes_ready_after_transient_grace()
     {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = WorkerConfig {
            server_url: "http://127.0.0.1:1".into(),
            node_id: "kvm-1".into(),
            node_name: "KVM 1".into(),
            data_dir: tmp.path().to_path_buf(),
            update_source: crate::config::UpdateSource::Controller,
            ..WorkerConfig::default()
        };
        let mut hooks = UpdateNodeHooks::new(
            Arc::new(DefaultNodeHooks),
            cfg,
            tmp.path().join("config.toml"),
            "http://127.0.0.1:1".into(),
            Zeroizing::new("labnode_tok".into()),
            None,
        );
        hooks.transient_ready_grace = Duration::from_millis(25);
        hooks.current_version = "0.3.0".into();

        // No files -> None.
        assert!(hooks.boot_update_report().await.is_none());

        // PendingVerification reported when pending-verify.json exists.
        let uid = Uuid::new_v4();
        let upd_root = updates_dir(tmp.path());
        let pv = PendingVerify {
            update_id: uid,
            from_version: "0.2.0".into(),
            to_version: "0.3.0".into(),
            nonce: "abc123".into(),
            deadline_unix: OffsetDateTime::now_utc().unix_timestamp() + 60,
        };
        write_atomic_file(
            &pending_verify_path(&upd_root),
            &serde_json::to_vec(&pv).unwrap(),
            0o644,
        )
        .unwrap();
        assert_eq!(
            hooks.boot_update_report().await,
            Some(WorkerUpdateBootReport::PendingVerification {
                update_id: uid,
                previous_version: "0.2.0".into(),
            })
        );

        // Non-transient error must NOT write `ready.<nonce>`.
        hooks.on_connect_error(false, "HTTP 401").await;
        tokio::time::sleep(Duration::from_millis(35)).await;
        hooks.on_connect_error(false, "HTTP 401").await;
        assert!(!ready_verdict_path(&upd_root, "abc123").exists());

        // Strictly transient errors spanning >= grace write `ready.<nonce>`.
        hooks.on_connect_error(true, "connection refused").await;
        assert!(!ready_verdict_path(&upd_root, "abc123").exists());
        tokio::time::sleep(Duration::from_millis(35)).await;
        hooks.on_connect_error(true, "HTTP 503").await;
        assert!(ready_verdict_path(&upd_root, "abc123").exists());

        // ConfirmUpdate writes confirmed.<nonce> and (since ready.<nonce> exists) emits post-watch commit.
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let ctx = RpcContext::new(1, tx, CancellationToken::new());
        hooks.confirm_update(uid, &ctx).await.unwrap();
        #[cfg(not(target_os = "macos"))]
        {
            assert!(confirmed_verdict_path(&upd_root, "abc123").exists());
            let req_text = std::fs::read_to_string(apply_request_path(&upd_root)).unwrap();
            let req: ApplyRequest = serde_json::from_str(&req_text).unwrap();
            assert_eq!(req.action, ApplyAction::Commit);
            assert_eq!(req.update_id, uid);
        }

        // Remove pending-verify.json and verify RolledBack boot report + one-shot acknowledgment.
        let _ = std::fs::remove_file(pending_verify_path(&upd_root));
        let rb_id = Uuid::new_v4();
        save_last_result(
            &upd_root,
            &UpdateLastResult {
                update_id: rb_id,
                outcome: UpdateResultOutcome::RolledBack,
                from_version: "0.2.0".into(),
                attempted_version: "0.3.0".into(),
                reason: "crash on boot".into(),
                timestamp_unix: OffsetDateTime::now_utc().unix_timestamp(),
                reported: false,
            },
        )
        .unwrap();
        assert_eq!(
            hooks.boot_update_report().await,
            Some(WorkerUpdateBootReport::RolledBack {
                update_id: rb_id,
                attempted_version: "0.3.0".into(),
                reason: "crash on boot".into(),
            })
        );
        // After Welcome succeeds, last-result.json is marked reported so subsequent boots don't repeat it.
        hooks
            .on_welcome(&WelcomeInfo {
                labd_instance_id: "inst-1".into(),
                effective_max_vms: None,
                memory_reserve_mib: 0,
                artifact_chunk_bytes: 1024,
                artifact_storage_origin: None,
            })
            .await
            .unwrap();
        assert!(hooks.boot_update_report().await.is_none());
    }

    #[tokio::test]
    async fn update_node_hooks_stage_enforces_already_installed_downgrade_and_failed_versions() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = WorkerConfig {
            server_url: "http://127.0.0.1:1".into(),
            node_id: "kvm-1".into(),
            node_name: "KVM 1".into(),
            data_dir: tmp.path().to_path_buf(),
            update_source: crate::config::UpdateSource::Controller,
            ..WorkerConfig::default()
        };
        let mut hooks = UpdateNodeHooks::new(
            Arc::new(DefaultNodeHooks),
            cfg,
            tmp.path().join("config.toml"),
            "http://127.0.0.1:1".into(),
            Zeroizing::new("labnode_tok".into()),
            None,
        );
        hooks.current_version = "0.3.0".into();

        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let ctx = RpcContext::new(2, tx, CancellationToken::new());

        // Downgrade rejected.
        let err = hooks
            .stage_update(Uuid::new_v4(), "0.2.0", false, &ctx)
            .await
            .unwrap_err();
        assert!(err.message.contains("downgrade"), "{err:?}");

        // Same version returns already_installed = true.
        let same = hooks
            .stage_update(Uuid::new_v4(), "0.3.0", false, &ctx)
            .await
            .unwrap();
        assert!(same.already_installed);
        assert_eq!(same.target_version, "0.3.0");

        // Failed version blocked unless retry_failed == true.
        record_failed_version(&updates_dir(tmp.path()), "0.4.0").unwrap();
        let blocked = hooks
            .stage_update(Uuid::new_v4(), "0.4.0", false, &ctx)
            .await
            .unwrap_err();
        assert!(blocked.message.contains("previously failed"), "{blocked:?}");

        // Passing retry_failed == true clears `0.4.0` from `failed_versions` before attempting fetch.
        let _ = hooks
            .stage_update(Uuid::new_v4(), "0.4.0", true, &ctx)
            .await;
        assert!(
            load_update_state(&updates_dir(tmp.path()))
                .unwrap()
                .failed_versions
                .is_empty()
        );
    }
}
