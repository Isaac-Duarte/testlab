//! Worker-side [`NodeHooks`] implementation wiring [`crate`] artifact cache, dual-client
//! SSRF downloader, 64 MiB resumable uploader, node-local `SeedSpec` ISO builder, and cross-node
//! `.tar` archive pack/unpack into `lab-node` RPCs (`EnsureImage`, `Create`, `FlattenAndUpload`,
//! `ExportAndUpload`, `ImportFromArtifact`).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use lab_core::node::UploadPurpose;
use lab_core::{
    ApplyUpdateAck, CdromSlot, CreateSpec, EvictCacheResponse, LabError, LabResult, MachineExport,
    NodeDoctorResponse, Provider, StagedUpdateInfo, WorkerUpdateBootReport,
};
use lab_node_proto::fsutil::part_path_for;
use lab_node_proto::protocol::{
    ArtifactRef, ImageRef, RemoteCreateSpec, RpcError, UploadGrant, UploadedArtifact,
};
use lab_node_proto::{NodeHooks, RpcContext, WelcomeInfo};
use uuid::Uuid;

use crate::archive::{pack_archive_dir, unpack_archive_tar};
use crate::cache::{
    ArtifactHttpClients, EvictionReport, NodeArtifactCache, TransferObserver, normalize_sha256,
    sha256_file,
};
use crate::seed::{IsoBuilder, XorrisoIsoBuilder, build_seed_iso_with};
use crate::upload::{UploadSpec, upload_artifact};

/// Scanner callback returning `(active_backing_paths, active_backing_sha256s)` for race-free
/// LRU cache eviction.
pub type BackingScanner =
    Arc<dyn Fn() -> LabResult<(HashSet<PathBuf>, HashSet<String>)> + Send + Sync>;

/// Composite [`NodeHooks`] delegating `Welcome` initialization to the platform hook
/// (`LibvirtWelcomeHooks` / `TartWelcomeHooks`) while serving all Phase 3 distributed artifact
/// RPCs end-to-end.
pub struct ArtifactNodeHooks {
    inner: Arc<dyn NodeHooks>,
    provider: Arc<dyn Provider>,
    clients: Arc<ArtifactHttpClients>,
    cache: Arc<NodeArtifactCache>,
    iso_builder: Arc<dyn IsoBuilder>,
    machines_dir: PathBuf,
    staging_dir: PathBuf,
    max_cache_bytes: Option<u64>,
    backing_scanner: BackingScanner,
}

impl ArtifactNodeHooks {
    /// Construct a new [`ArtifactNodeHooks`] with default [`XorrisoIsoBuilder`].
    #[expect(
        clippy::too_many_arguments,
        reason = "artifact hooks constructor wires provider, cache, clients, dirs, and eviction scanner explicitly"
    )]
    pub fn new(
        inner: Arc<dyn NodeHooks>,
        provider: Arc<dyn Provider>,
        clients: Arc<ArtifactHttpClients>,
        cache: Arc<NodeArtifactCache>,
        machines_dir: PathBuf,
        staging_dir: PathBuf,
        max_cache_bytes: Option<u64>,
        backing_scanner: BackingScanner,
    ) -> Self {
        Self {
            inner,
            provider,
            clients,
            cache,
            iso_builder: Arc::new(XorrisoIsoBuilder),
            machines_dir,
            staging_dir,
            max_cache_bytes,
            backing_scanner,
        }
    }

    /// Override the [`IsoBuilder`] implementation (used by tests to avoid requiring `xorriso`).
    #[must_use]
    pub fn with_iso_builder(mut self, builder: Arc<dyn IsoBuilder>) -> Self {
        self.iso_builder = builder;
        self
    }

    /// Access the underlying [`NodeArtifactCache`].
    pub fn cache(&self) -> &Arc<NodeArtifactCache> {
        &self.cache
    }

    /// Access the underlying [`ArtifactHttpClients`].
    pub fn clients(&self) -> &Arc<ArtifactHttpClients> {
        &self.clients
    }

    /// Trigger race-free LRU cache eviction against `max_bytes` using the configured backing
    /// scanner.
    pub async fn evict_cache(&self, max_bytes: u64) -> LabResult<EvictionReport> {
        let scanner = self.backing_scanner.clone();
        self.cache.evict_lru(max_bytes, move || scanner()).await
    }

    async fn maybe_evict(&self) {
        if let Some(max_bytes) = self.max_cache_bytes {
            match self.evict_cache(max_bytes).await {
                Ok(rep) if !rep.evicted_files.is_empty() => {
                    tracing::info!(
                        evicted = rep.evicted_files.len(),
                        freed_mib = rep.freed_bytes / (1024 * 1024),
                        skipped_referenced = rep.skipped_referenced,
                        "evicted unreferenced cache entries"
                    );
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "cache LRU eviction failed");
                }
            }
        }
    }
}

struct StagingCleanup {
    paths: Vec<PathBuf>,
}

impl StagingCleanup {
    fn new() -> Self {
        Self { paths: Vec::new() }
    }

    fn track(&mut self, path: PathBuf) {
        self.paths.push(path);
    }
}

impl Drop for StagingCleanup {
    fn drop(&mut self) {
        for p in self.paths.iter().rev() {
            if let Ok(meta) = std::fs::symlink_metadata(p) {
                if meta.file_type().is_dir() {
                    let _ = std::fs::remove_dir_all(p);
                } else {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
    }
}

fn validate_backend_dir_name(name: &str) -> Result<(), RpcError> {
    if name.is_empty()
        || name.len() > 128
        || name.starts_with(['.', '-'])
        || name.contains("..")
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(RpcError::invalid(
            format!("Unsafe backend_name {name:?}"),
            None,
        ));
    }
    Ok(())
}

fn parse_grant_uuid(upload: &UploadGrant) -> Result<Uuid, RpcError> {
    Uuid::parse_str(upload.grant_id.trim()).map_err(|_| {
        RpcError::invalid(
            format!("Invalid UploadGrant grant_id {:?}", upload.grant_id),
            None,
        )
    })
}

async fn cleanup_seed_iso(created_seed_iso: Option<&(PathBuf, bool)>) {
    if let Some((seed_iso, remove_vm_dir)) = created_seed_iso {
        let _ = tokio::fs::remove_file(seed_iso).await;
        if *remove_vm_dir && let Some(vm_dir) = seed_iso.parent() {
            let _ = tokio::fs::remove_dir(vm_dir).await;
        }
    }
}

#[async_trait]
impl NodeHooks for ArtifactNodeHooks {
    async fn on_welcome(&self, welcome: &WelcomeInfo) -> Result<(), RpcError> {
        self.inner.on_welcome(welcome).await?;
        self.clients.apply_welcome(welcome);
        Ok(())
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

    async fn boot_update_report(&self) -> Option<WorkerUpdateBootReport> {
        self.inner.boot_update_report().await
    }

    async fn on_connect_error(&self, transient: bool, error: &str) {
        self.inner.on_connect_error(transient, error).await;
    }

    async fn ensure_image(&self, image: &ImageRef, ctx: &RpcContext) -> Result<(), RpcError> {
        match image {
            ImageRef::Artifact {
                sha256,
                size_bytes,
                format,
                ..
            } => {
                let observer = TransferObserver::from_rpc_ctx(ctx);
                self.cache
                    .ensure_artifact(
                        &self.clients,
                        sha256,
                        format,
                        *size_bytes,
                        &observer,
                        ctx.cancel_token(),
                    )
                    .await
                    .map_err(RpcError::from)?;
                self.maybe_evict().await;
                Ok(())
            }
            ImageRef::Oci { .. } | ImageRef::LocalPath { .. } => Ok(()),
        }
    }

    async fn evict_image(&self, sha256: &str, _ctx: &RpcContext) -> Result<bool, RpcError> {
        let scanner = self.backing_scanner.clone();
        let res = self
            .cache
            .evict_sha256(sha256, move || scanner())
            .await
            .map_err(RpcError::from)?;
        if !res.evicted_files.is_empty() {
            tracing::info!(
                sha256,
                evicted = res.evicted_files.len(),
                freed_mib = res.freed_bytes / (1024 * 1024),
                "evicted deleted image from local artifact cache"
            );
        } else if res.skipped_referenced || res.skipped_busy {
            tracing::debug!(
                sha256,
                skipped_referenced = res.skipped_referenced,
                skipped_busy = res.skipped_busy,
                "skipped targeted image cache eviction"
            );
        }
        Ok(res.absent_after())
    }

    async fn doctor(&self, ctx: &RpcContext) -> Result<NodeDoctorResponse, RpcError> {
        self.inner.doctor(ctx).await
    }

    async fn evict_cache(
        &self,
        sha256s: &[String],
        all_unused: bool,
        _ctx: &RpcContext,
    ) -> Result<EvictCacheResponse, RpcError> {
        let scanner = self.backing_scanner.clone();
        let res = self
            .cache
            .evict_entries(sha256s, all_unused, move || scanner())
            .await
            .map_err(RpcError::from)?;
        if !res.evicted.is_empty() || !res.skipped_in_use.is_empty() {
            tracing::info!(
                evicted = res.evicted.len(),
                skipped_in_use = res.skipped_in_use.len(),
                freed_mib = res.freed_bytes / (1024 * 1024),
                all_unused,
                "completed remote artifact cache eviction"
            );
        }
        Ok(res)
    }

    async fn create_remote(
        &self,
        spec: &RemoteCreateSpec,
        ctx: &RpcContext,
    ) -> Result<Option<String>, RpcError> {
        let observer = TransferObserver::from_rpc_ctx(ctx);

        // 0. Collect and deduplicate every referenced artifact SHA-256 into a canonically sorted
        //    BTreeSet, then acquire each single-flight lock ONCE in sorted order and hold all
        //    guards across both cache ensures and `provider.create`. This eliminates:
        //    - self-deadlock when the same SHA appears in both `base_image` and `install_media`
        //      (or twice in `install_media`);
        //    - ABBA deadlocks across concurrent creates referencing `{A, B}` vs `{B, A}`;
        //    - lock-drop TOCTOU races where `evict_lru` could unlink a freshly downloaded file
        //      before `provider.create` builds the overlay.
        let mut unique_shas = BTreeSet::new();
        if let Some(ImageRef::Artifact { sha256, .. }) = &spec.base_image {
            unique_shas.insert(normalize_sha256(sha256).map_err(RpcError::from)?);
        }
        for media in &spec.install_media {
            if let ImageRef::Artifact { sha256, .. } = media {
                unique_shas.insert(normalize_sha256(sha256).map_err(RpcError::from)?);
            }
        }
        let mut held_locks = BTreeMap::new();
        for sha in unique_shas {
            let guard = self.cache.lock_sha256(&sha).await.map_err(RpcError::from)?;
            held_locks.insert(sha, guard);
        }

        // 1. Resolve base_image under its already-held single-flight lock.
        let base_image = match &spec.base_image {
            None => None,
            Some(ImageRef::Oci { reference }) => Some(reference.clone()),
            Some(ImageRef::LocalPath { path }) => Some(path.clone()),
            Some(ImageRef::Artifact {
                sha256,
                size_bytes,
                format,
                ..
            }) => {
                let norm = normalize_sha256(sha256).map_err(RpcError::from)?;
                let lock = &held_locks[&norm];
                let path = self
                    .cache
                    .ensure_artifact_with_lock(
                        lock,
                        &self.clients,
                        &norm,
                        format,
                        *size_bytes,
                        &observer.scaled(0.0, 0.5),
                        ctx.cancel_token(),
                    )
                    .await
                    .map_err(RpcError::from)?;
                Some(path.to_string_lossy().into_owned())
            }
        };

        // 2. Resolve install_media (ISOs / driver images) under their already-held locks.
        let mut install_media = Vec::with_capacity(spec.install_media.len() + 1);
        let media_count = spec.install_media.len().max(1) as f32;
        for (idx, media) in spec.install_media.iter().enumerate() {
            match media {
                ImageRef::LocalPath { path } => install_media.push(path.clone()),
                ImageRef::Oci { reference } => install_media.push(reference.clone()),
                ImageRef::Artifact {
                    sha256,
                    size_bytes,
                    format,
                    ..
                } => {
                    let norm = normalize_sha256(sha256).map_err(RpcError::from)?;
                    let lock = &held_locks[&norm];
                    let start = 0.5 + (idx as f32 / media_count) * 0.3;
                    let end = 0.5 + ((idx + 1) as f32 / media_count) * 0.3;
                    let path = self
                        .cache
                        .ensure_artifact_with_lock(
                            lock,
                            &self.clients,
                            &norm,
                            format,
                            *size_bytes,
                            &observer.scaled(start, end),
                            ctx.cancel_token(),
                        )
                        .await
                        .map_err(RpcError::from)?;
                    install_media.push(path.to_string_lossy().into_owned());
                }
            }
        }

        // 3. Build node-local SeedSpec ISO at <machines_dir>/<backend_name>/seed.iso (0640).
        //    Check for an existing seed.iso first so a duplicate create NEVER overwrites or
        //    deletes an existing VM's seed.iso on rollback.
        if ctx.cancel_token().is_cancelled() {
            return Err(RpcError::cancelled("Machine creation cancelled"));
        }
        let mut created_seed_iso: Option<(PathBuf, bool)> = None;
        if let Some(seed_spec) = &spec.seed {
            validate_backend_dir_name(&spec.backend_name)?;
            let vm_dir = self.machines_dir.join(&spec.backend_name);
            let vm_dir_existed = tokio::fs::symlink_metadata(&vm_dir).await.is_ok();
            let seed_iso = vm_dir.join("seed.iso");
            if tokio::fs::symlink_metadata(&seed_iso).await.is_ok() {
                return Err(RpcError::conflict(
                    format!(
                        "Seed ISO already exists for VM '{}' at {}",
                        spec.backend_name,
                        seed_iso.display()
                    ),
                    Some("Delete the existing VM or choose a different backend name."),
                ));
            }
            observer.log("Generating node-local seed ISO");
            build_seed_iso_with(seed_spec, &seed_iso, self.iso_builder.as_ref())
                .await
                .map_err(RpcError::from)?;
            install_media.push(seed_iso.to_string_lossy().into_owned());
            created_seed_iso = Some((seed_iso, !vm_dir_existed));
        }

        if ctx.cancel_token().is_cancelled() {
            cleanup_seed_iso(created_seed_iso.as_ref()).await;
            return Err(RpcError::cancelled("Machine creation cancelled"));
        }

        observer.progress(0.85);
        let local_spec = CreateSpec {
            backend_name: spec.backend_name.clone(),
            os: spec.os,
            os_variant: spec.os_variant.clone(),
            resources: spec.resources.clone(),
            base_image,
            install_media,
            network: spec.network.clone(),
            hardware: spec.hardware.clone(),
        };

        // Run `provider.create` in a child task selected against `ctx.cancel_token()` so
        // non-cancellable blocking operations (e.g. libvirt `spawn_blocking` overlay/define)
        // that finish after `RpcCancel` are rolled back automatically instead of stranding a
        // zombie VM on the node.
        let provider = self.provider.clone();
        let mut create_task = tokio::spawn(async move { provider.create(&local_spec).await });
        let outcome = tokio::select! {
            biased;
            res = &mut create_task => Some(res),
            () = ctx.cancel_token().cancelled() => None,
        };

        let Some(join_res) = outcome else {
            let provider = self.provider.clone();
            tokio::spawn(async move {
                let res = create_task.await;
                drop(held_locks);
                match res {
                    Ok(Ok(backend_ref)) => {
                        if let Err(e) = provider.delete(&backend_ref).await {
                            tracing::warn!(
                                backend_ref = %backend_ref,
                                error = %e,
                                "failed to roll back late-finishing VM after create cancellation"
                            );
                        }
                        cleanup_seed_iso(created_seed_iso.as_ref()).await;
                    }
                    Ok(Err(_)) | Err(_) => {
                        cleanup_seed_iso(created_seed_iso.as_ref()).await;
                    }
                }
            });
            return Err(RpcError::cancelled("Machine creation cancelled"));
        };

        drop(held_locks);
        let res = match join_res {
            Ok(r) => r,
            Err(e) => Err(LabError::backend(
                format!("Worker create task panicked: {e}"),
                None,
            )),
        };

        match res {
            Ok(backend_ref) => {
                if ctx.cancel_token().is_cancelled() {
                    if let Err(e) = self.provider.delete(&backend_ref).await {
                        tracing::warn!(
                            backend_ref = %backend_ref,
                            error = %e,
                            "failed to roll back VM created as cancellation arrived"
                        );
                    }
                    cleanup_seed_iso(created_seed_iso.as_ref()).await;
                    return Err(RpcError::cancelled("Machine creation cancelled"));
                }
                self.maybe_evict().await;
                observer.progress(1.0);
                Ok(Some(backend_ref))
            }
            Err(e) => {
                cleanup_seed_iso(created_seed_iso.as_ref()).await;
                Err(RpcError::from(e))
            }
        }
    }

    async fn attach_media_remote(
        &self,
        backend_ref: &str,
        media: &ImageRef,
        target_dev: Option<&str>,
        ctx: &RpcContext,
    ) -> Result<Option<CdromSlot>, RpcError> {
        if ctx.cancel_token().is_cancelled() {
            return Err(RpcError::cancelled("Media attach cancelled"));
        }

        let observer = TransferObserver::from_rpc_ctx(ctx);
        let mut held_lock = None;
        let iso_path = match media {
            ImageRef::LocalPath { path } => path.clone(),
            ImageRef::Oci { .. } => {
                return Err(RpcError::unsupported(
                    "Attaching an OCI image as optical media",
                    Some("Attach an ISO artifact or local ISO file instead."),
                ));
            }
            ImageRef::Artifact {
                sha256,
                size_bytes,
                format,
                ..
            } => {
                let norm = normalize_sha256(sha256).map_err(RpcError::from)?;
                let lock = self
                    .cache
                    .lock_sha256(&norm)
                    .await
                    .map_err(RpcError::from)?;
                let path = self
                    .cache
                    .ensure_artifact_with_lock(
                        &lock,
                        &self.clients,
                        &norm,
                        format,
                        *size_bytes,
                        &observer.scaled(0.0, 0.9),
                        ctx.cancel_token(),
                    )
                    .await
                    .map_err(RpcError::from)?;
                held_lock = Some(lock);
                path.to_string_lossy().into_owned()
            }
        };

        if ctx.cancel_token().is_cancelled() {
            return Err(RpcError::cancelled("Media attach cancelled"));
        }

        let media_provider = self.provider.require_media().map_err(RpcError::from)?;
        let slot = media_provider
            .attach_media(backend_ref, &iso_path, target_dev)
            .await
            .map_err(RpcError::from)?;
        drop(held_lock);

        self.maybe_evict().await;
        observer.progress(1.0);
        Ok(Some(slot))
    }

    async fn flatten_and_upload(
        &self,
        backend_ref: &str,
        upload: &UploadGrant,
        ctx: &RpcContext,
    ) -> Result<UploadedArtifact, RpcError> {
        let grant_id = parse_grant_uuid(upload)?;
        let observer = TransferObserver::from_rpc_ctx(ctx);

        tokio::fs::create_dir_all(&self.staging_dir)
            .await
            .map_err(|e| {
                RpcError::backend(
                    format!(
                        "Couldn't create staging dir {}: {e}",
                        self.staging_dir.display()
                    ),
                    None,
                )
            })?;

        let staged = self
            .staging_dir
            .join(format!("flatten-{}.qcow2", Uuid::new_v4().simple()));
        let mut cleanup = StagingCleanup::new();
        cleanup.track(staged.clone());

        observer.log(format!("Flattening disk for '{backend_ref}'"));
        let flatten_obs = observer.scaled(0.0, 0.5);
        let progress_cb = move |p: f32| flatten_obs.progress(p);
        self.provider
            .require_archive()
            .map_err(RpcError::from)?
            .flatten_disk(backend_ref, &staged, &progress_cb)
            .await
            .map_err(RpcError::from)?;

        observer.log("Computing SHA-256 of flattened disk");
        let (sha256, _size) = sha256_file(&staged, ctx.cancel_token())
            .await
            .map_err(RpcError::from)?;

        let mut spec = UploadSpec::new(&staged, UploadPurpose::Golden, grant_id, upload.max_bytes);
        spec.sha256 = Some(sha256.clone());
        spec.file_name = Some(format!("{sha256}.qcow2"));

        let uploaded = upload_artifact(
            &self.clients,
            &spec,
            &observer.scaled(0.5, 0.95),
            ctx.cancel_token(),
        )
        .await
        .map_err(RpcError::from)?;

        // Make staged file read-only (0444) so `cache.install_local_file` can hardlink in O(1)
        // on ext4 (same UID + same mount under `fs.protected_hardlinks=1`) instead of doing a
        // full sparse copy right before deleting `staged`.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o444));
        }

        // Warm local cache immediately with the flattened golden image (§6.5).
        match self
            .cache
            .install_local_file(&staged, &uploaded.sha256, "qcow2", ctx.cancel_token())
            .await
        {
            Ok((cached, method)) => {
                tracing::info!(
                    sha256 = %uploaded.sha256,
                    method = ?method,
                    path = %cached.display(),
                    "warmed local cache from flattened golden disk"
                );
            }
            Err(e) => {
                tracing::warn!(
                    sha256 = %uploaded.sha256,
                    error = %e,
                    "couldn't warm local cache after MakeImage upload"
                );
            }
        }

        observer.progress(1.0);
        Ok(uploaded)
    }

    async fn export_and_upload(
        &self,
        backend_ref: &str,
        upload: &UploadGrant,
        ctx: &RpcContext,
    ) -> Result<UploadedArtifact, RpcError> {
        let grant_id = parse_grant_uuid(upload)?;
        let observer = TransferObserver::from_rpc_ctx(ctx);

        tokio::fs::create_dir_all(&self.staging_dir)
            .await
            .map_err(|e| {
                RpcError::backend(
                    format!(
                        "Couldn't create staging dir {}: {e}",
                        self.staging_dir.display()
                    ),
                    None,
                )
            })?;

        let run_id = Uuid::new_v4().simple().to_string();
        let export_dir = self.staging_dir.join(format!("export-{run_id}"));
        let tar_path = self.staging_dir.join(format!("export-{run_id}.tar"));
        let mut cleanup = StagingCleanup::new();
        cleanup.track(export_dir.clone());
        cleanup.track(tar_path.clone());
        cleanup.track(part_path_for(&tar_path));

        observer.log(format!("Exporting compressed disks for '{backend_ref}'"));
        let export_obs = observer.scaled(0.0, 0.45);
        let progress_cb = move |p: f32| export_obs.progress(p);
        let machine_export = self
            .provider
            .require_archive()
            .map_err(RpcError::from)?
            .export(backend_ref, &export_dir, &progress_cb)
            .await
            .map_err(RpcError::from)?;

        observer.log("Bundling archive into uncompressed .tar");
        let packed = pack_archive_dir(&export_dir, &machine_export, &tar_path, ctx.cancel_token())
            .await
            .map_err(RpcError::from)?;
        observer.progress(0.55);

        // Reclaim export directory space before starting network upload.
        let _ = tokio::fs::remove_dir_all(&export_dir).await;

        let mut spec = UploadSpec::new(
            &tar_path,
            UploadPurpose::Archive,
            grant_id,
            upload.max_bytes,
        );
        spec.sha256 = Some(packed.sha256);
        spec.file_name = Some(format!("{backend_ref}.tar"));

        let mut uploaded = upload_artifact(
            &self.clients,
            &spec,
            &observer.scaled(0.55, 1.0),
            ctx.cancel_token(),
        )
        .await
        .map_err(RpcError::from)?;
        uploaded.export = Some(machine_export);
        Ok(uploaded)
    }

    async fn import_from_artifact(
        &self,
        export: &MachineExport,
        artifact: &ArtifactRef,
        base_image: Option<&ImageRef>,
        ctx: &RpcContext,
    ) -> Result<String, RpcError> {
        let observer = TransferObserver::from_rpc_ctx(ctx);
        let sha_hex = normalize_sha256(&artifact.sha256).map_err(RpcError::from)?;

        let mut _base_lock = None;
        let resolved_base = match base_image {
            None => None,
            Some(ImageRef::LocalPath { path }) => Some(path.clone()),
            Some(ImageRef::Oci { reference }) => Some(reference.clone()),
            Some(ImageRef::Artifact {
                sha256,
                size_bytes,
                format,
                ..
            }) => {
                observer.log("Ensuring base golden image in node cache before restore");
                let norm = normalize_sha256(sha256).map_err(RpcError::from)?;
                let lock = self
                    .cache
                    .lock_sha256(&norm)
                    .await
                    .map_err(RpcError::from)?;
                let path = self
                    .cache
                    .ensure_artifact_with_lock(
                        &lock,
                        &self.clients,
                        &norm,
                        format,
                        *size_bytes,
                        &observer.scaled(0.0, 0.25),
                        ctx.cancel_token(),
                    )
                    .await
                    .map_err(RpcError::from)?;
                _base_lock = Some(lock);
                Some(path.to_string_lossy().into_owned())
            }
        };

        tokio::fs::create_dir_all(&self.staging_dir)
            .await
            .map_err(|e| {
                RpcError::backend(
                    format!(
                        "Couldn't create staging dir {}: {e}",
                        self.staging_dir.display()
                    ),
                    None,
                )
            })?;

        let run_id = Uuid::new_v4().simple().to_string();
        let tar_path = self.staging_dir.join(format!("import-{run_id}.tar"));
        let unpack_dir = self.staging_dir.join(format!("import-{run_id}"));
        let mut cleanup = StagingCleanup::new();
        cleanup.track(tar_path.clone());
        cleanup.track(part_path_for(&tar_path));
        cleanup.track(unpack_dir.clone());

        observer.log(format!("Downloading archive bundle {}", &sha_hex[..12]));
        self.cache
            .download_artifact_to_path(
                &self.clients,
                &format!("/api/node/artifacts/{sha_hex}"),
                &sha_hex,
                artifact.size_bytes,
                &tar_path,
                false,
                &observer.scaled(0.25, 0.55),
                ctx.cancel_token(),
            )
            .await
            .map_err(RpcError::from)?;

        observer.log("Unpacking archive bundle");
        unpack_archive_tar(&tar_path, &unpack_dir, true, ctx.cancel_token())
            .await
            .map_err(RpcError::from)?;
        observer.progress(0.6);

        observer.log(format!("Importing machine '{}'", export.backend_ref));
        let import_obs = observer.scaled(0.6, 1.0);
        let progress_cb = move |p: f32| import_obs.progress(p);
        let backend_ref = self
            .provider
            .require_archive()
            .map_err(RpcError::from)?
            .import_export(&unpack_dir, export, resolved_base.as_deref(), &progress_cb)
            .await
            .map_err(RpcError::from)?;

        observer.progress(1.0);
        Ok(backend_ref)
    }

    async fn stage_update(
        &self,
        update_id: Uuid,
        target_version: &str,
        retry_failed: bool,
        ctx: &RpcContext,
    ) -> Result<StagedUpdateInfo, RpcError> {
        self.inner
            .stage_update(update_id, target_version, retry_failed, ctx)
            .await
    }

    async fn apply_update(
        &self,
        update_id: Uuid,
        target_version: &str,
        expected_sha256: &str,
        restart_delay_ms: u64,
        ctx: &RpcContext,
    ) -> Result<ApplyUpdateAck, RpcError> {
        self.inner
            .apply_update(
                update_id,
                target_version,
                expected_sha256,
                restart_delay_ms,
                ctx,
            )
            .await
    }

    async fn confirm_update(&self, update_id: Uuid, ctx: &RpcContext) -> Result<(), RpcError> {
        self.inner.confirm_update(update_id, ctx).await
    }

    async fn rollback_update(
        &self,
        update_id: Uuid,
        reason: &str,
        ctx: &RpcContext,
    ) -> Result<(), RpcError> {
        self.inner.rollback_update(update_id, reason, ctx).await
    }
}

/// Remove leftover staging files under `staging_dir` on worker startup (best-effort).
pub fn sweep_orphaned_staging(staging_dir: &Path) {
    let Ok(rd) = std::fs::read_dir(staging_dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if let Ok(meta) = std::fs::symlink_metadata(&p) {
            if meta.file_type().is_dir() {
                let _ = std::fs::remove_dir_all(&p);
            } else {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use crate::cache::{ArtifactCacheConfig, ArtifactClientConfig};
    use crate::client::{
        DefaultNodeHooks, NodeClient, NodeClientConfig, NodeMetricsProbe, ProviderConsoleDialer,
    };
    use axum::Json;
    use axum::Router;
    use axum::body::Bytes;
    use axum::extract::{Path as AxumPath, Query, State};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::{get, head, post};
    use lab_core::node::{
        CompleteUploadRequest, StartUploadRequest, StartUploadResponse, UploadMode,
    };
    use lab_core::{
        ArchiveProvider, ConsoleEndpoint, DiscoveredMachine, DiskBus, MachineHardwareConfig,
        MachineState, MediaProvider, OsFamily, ProgressFn, ProviderKind, Resources,
    };
    use lab_node_proto::protocol::{NodeMessage, NodeRpcOp, NodeRpcResult, SeedSpec, WsFrame};
    use serde::Deserialize;
    use sha2::{Digest as _, Sha256};
    use time::OffsetDateTime;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use super::*;

    struct FakeIsoBuilder;

    #[async_trait]
    impl IsoBuilder for FakeIsoBuilder {
        async fn build_iso(
            &self,
            _stage_dir: &Path,
            volume_label: &str,
            out_iso: &Path,
        ) -> LabResult<()> {
            std::fs::write(out_iso, format!("ISO:{volume_label}")).unwrap();
            Ok(())
        }
    }

    struct RecordedImport {
        export: MachineExport,
        base_image: Option<String>,
        files: Vec<String>,
    }

    #[derive(Default)]
    struct FakeProvider {
        created: Mutex<Vec<CreateSpec>>,
        imported: Mutex<Vec<RecordedImport>>,
        media: Mutex<std::collections::HashMap<String, Vec<CdromSlot>>>,
    }

    #[async_trait]
    impl Provider for FakeProvider {
        fn kind(&self) -> ProviderKind {
            ProviderKind::Libvirt
        }
        async fn list(&self) -> LabResult<Vec<DiscoveredMachine>> {
            Ok(vec![])
        }
        async fn state(&self, _backend_ref: &str) -> LabResult<MachineState> {
            Ok(MachineState::Stopped)
        }
        async fn create(&self, spec: &CreateSpec) -> LabResult<String> {
            self.created.lock().unwrap().push(spec.clone());
            Ok(spec.backend_name.clone())
        }
        async fn start(&self, _backend_ref: &str) -> LabResult<()> {
            Ok(())
        }
        async fn stop(&self, _backend_ref: &str, _force: bool) -> LabResult<()> {
            Ok(())
        }
        async fn reboot(&self, _backend_ref: &str) -> LabResult<()> {
            Ok(())
        }
        async fn delete(&self, _backend_ref: &str) -> LabResult<()> {
            Ok(())
        }
        async fn consoles(&self, _: &str) -> LabResult<Vec<ConsoleEndpoint>> {
            Ok(vec![])
        }
        async fn ip_address(&self, _: &str) -> LabResult<Option<String>> {
            Ok(None)
        }
        fn as_archive(&self) -> Option<&dyn ArchiveProvider> {
            Some(self)
        }
        fn as_media(&self) -> Option<&dyn MediaProvider> {
            Some(self)
        }
    }

    #[async_trait]
    impl MediaProvider for FakeProvider {
        async fn list_media(&self, backend_ref: &str) -> LabResult<Vec<CdromSlot>> {
            Ok(self
                .media
                .lock()
                .unwrap()
                .get(backend_ref)
                .cloned()
                .unwrap_or_default())
        }

        async fn attach_media(
            &self,
            backend_ref: &str,
            iso_path: &str,
            target_dev: Option<&str>,
        ) -> LabResult<CdromSlot> {
            let dev = target_dev.unwrap_or("sda").to_owned();
            let slot = CdromSlot {
                target_dev: dev.clone(),
                source_path: Some(iso_path.to_owned()),
                boot_order: Some(1),
            };
            let mut map = self.media.lock().unwrap();
            let slots = map.entry(backend_ref.to_owned()).or_default();
            if let Some(existing) = slots.iter_mut().find(|s| s.target_dev == dev) {
                *existing = slot.clone();
            } else {
                slots.push(slot.clone());
            }
            Ok(slot)
        }

        async fn eject_media(
            &self,
            backend_ref: &str,
            target_dev: Option<&str>,
        ) -> LabResult<CdromSlot> {
            let mut map = self.media.lock().unwrap();
            let slots = map.entry(backend_ref.to_owned()).or_default();
            let idx = match target_dev {
                Some(dev) => slots.iter().position(|s| s.target_dev == dev),
                None => slots.iter().position(|s| s.source_path.is_some()),
            }
            .unwrap_or(0);
            if slots.is_empty() {
                slots.push(CdromSlot {
                    target_dev: target_dev.unwrap_or("sda").to_owned(),
                    source_path: None,
                    boot_order: None,
                });
            }
            slots[idx].source_path = None;
            Ok(slots[idx].clone())
        }
    }

    #[async_trait]
    impl ArchiveProvider for FakeProvider {
        async fn export_size(&self, _backend_ref: &str) -> LabResult<u64> {
            Ok(20)
        }
        async fn remove_exported(&self, _backend_ref: &str) -> LabResult<()> {
            Ok(())
        }
        async fn discard_export(&self, _export: &MachineExport) -> LabResult<()> {
            Ok(())
        }
        async fn flatten_disk(
            &self,
            _backend_ref: &str,
            dest: &Path,
            progress: ProgressFn<'_>,
        ) -> LabResult<u64> {
            std::fs::write(dest, b"flattened-qcow2-content").unwrap();
            progress(1.0);
            Ok(23)
        }
        async fn export(
            &self,
            backend_ref: &str,
            dest: &Path,
            progress: ProgressFn<'_>,
        ) -> LabResult<MachineExport> {
            std::fs::create_dir_all(dest).unwrap();
            std::fs::write(dest.join("disk0.qcow2"), b"compressed-disk-data").unwrap();
            progress(1.0);
            Ok(MachineExport {
                backend_ref: backend_ref.to_owned(),
                definition: format!("<domain><name>{backend_ref}</name></domain>"),
                files: vec!["disk0.qcow2".into()],
                size_bytes: 20,
                base_image: None,
            })
        }
        async fn import_export(
            &self,
            src: &Path,
            export: &MachineExport,
            base_image: Option<&str>,
            progress: ProgressFn<'_>,
        ) -> LabResult<String> {
            let mut names: Vec<String> = std::fs::read_dir(src)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            self.imported.lock().unwrap().push(RecordedImport {
                export: export.clone(),
                base_image: base_image.map(str::to_owned),
                files: names,
            });
            progress(1.0);
            Ok(export.backend_ref.clone())
        }
    }

    struct DummyMetrics;
    #[async_trait]
    impl NodeMetricsProbe for DummyMetrics {
        async fn sample_capacity(&self, _: Option<u32>) -> lab_core::NodeCapacity {
            lab_core::NodeCapacity {
                hostname: "test-node".into(),
                memory_total_mib: 16_384,
                memory_available_mib: 8_192,
                memory_reserved_mib: 2_048,
                disk_total_gib: 500,
                disk_free_gib: 200,
                cpu_threads: 8,
                max_vms: 0,
                running_vms: 0,
                cached_images: vec![],
                ..lab_core::NodeCapacity::default()
            }
        }
    }

    #[derive(Clone)]
    struct MockControllerState {
        artifacts: Arc<Mutex<std::collections::HashMap<String, Vec<u8>>>>,
        uploads: Arc<Mutex<std::collections::HashMap<Uuid, Vec<u8>>>>,
    }

    #[derive(Deserialize)]
    struct OffsetQ {
        offset: u64,
    }

    async fn mock_get_artifact(
        State(st): State<MockControllerState>,
        AxumPath(sha): AxumPath<String>,
    ) -> axum::response::Response {
        match st.artifacts.lock().unwrap().get(&sha) {
            Some(bytes) => (StatusCode::OK, bytes.clone()).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        }
    }

    async fn mock_start_upload(
        State(st): State<MockControllerState>,
        Json(_req): Json<StartUploadRequest>,
    ) -> Json<StartUploadResponse> {
        let id = Uuid::new_v4();
        st.uploads.lock().unwrap().insert(id, Vec::new());
        Json(StartUploadResponse {
            upload_id: id,
            mode: UploadMode::Chunked,
            part_size_bytes: 64 * 1024,
            expires_at: OffsetDateTime::now_utc(),
        })
    }

    async fn mock_head_upload(
        State(st): State<MockControllerState>,
        AxumPath(id): AxumPath<Uuid>,
    ) -> axum::response::Response {
        let len = st.uploads.lock().unwrap().get(&id).map_or(0, Vec::len);
        (StatusCode::OK, [("Upload-Offset", len.to_string())]).into_response()
    }

    async fn mock_patch_upload(
        State(st): State<MockControllerState>,
        AxumPath(id): AxumPath<Uuid>,
        Query(q): Query<OffsetQ>,
        body: Bytes,
    ) -> StatusCode {
        let mut map = st.uploads.lock().unwrap();
        let buf = map.entry(id).or_default();
        assert_eq!(q.offset as usize, buf.len());
        buf.extend_from_slice(&body);
        StatusCode::NO_CONTENT
    }

    async fn mock_complete_upload(
        State(st): State<MockControllerState>,
        AxumPath(id): AxumPath<Uuid>,
        Json(req): Json<CompleteUploadRequest>,
    ) -> StatusCode {
        let data = st.uploads.lock().unwrap().remove(&id).unwrap();
        assert_eq!(hex::encode(Sha256::digest(&data)), req.sha256);
        st.artifacts.lock().unwrap().insert(req.sha256, data);
        StatusCode::OK
    }

    async fn call_rpc(
        tx: &mpsc::Sender<Result<WsFrame, String>>,
        rx: &mut mpsc::Receiver<WsFrame>,
        id: u64,
        op: NodeRpcOp,
    ) -> Result<NodeRpcResult, RpcError> {
        tx.send(Ok(WsFrame::Text(
            serde_json::to_string(&NodeMessage::RpcRequest {
                id,
                timeout_ms: 15_000,
                op,
            })
            .unwrap(),
        )))
        .await
        .unwrap();
        loop {
            if let WsFrame::Text(t) = rx.recv().await.unwrap() {
                let msg: NodeMessage = serde_json::from_str(&t).unwrap();
                if let NodeMessage::RpcResponse { id: rid, result } = msg
                    && rid == id
                {
                    return result;
                }
            }
        }
    }

    #[tokio::test]
    async fn end_to_end_rpc_artifact_hooks_over_protocol_v2() {
        let golden_bytes = b"golden-qcow2-image-bytes".to_vec();
        let golden_sha = hex::encode(Sha256::digest(&golden_bytes));

        let ctrl_state = MockControllerState {
            artifacts: Arc::new(Mutex::new(std::collections::HashMap::from([(
                golden_sha.clone(),
                golden_bytes.clone(),
            )]))),
            uploads: Arc::new(Mutex::new(std::collections::HashMap::new())),
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/api/node/artifacts/{sha}", get(mock_get_artifact))
            .route("/api/node/artifacts/uploads", post(mock_start_upload))
            .route(
                "/api/node/artifacts/uploads/{id}",
                head(mock_head_upload).patch(mock_patch_upload),
            )
            .route(
                "/api/node/artifacts/uploads/{id}/complete",
                post(mock_complete_upload),
            )
            .with_state(ctrl_state.clone());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp = tempfile::tempdir().unwrap();
        let provider = Arc::new(FakeProvider::default());
        let clients = Arc::new(
            ArtifactHttpClients::new(ArtifactClientConfig::new(&base, "labnode_e2e_tok")).unwrap(),
        );
        let cache = Arc::new(NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path())));
        let hooks = Arc::new(
            ArtifactNodeHooks::new(
                Arc::new(DefaultNodeHooks),
                provider.clone(),
                clients,
                cache.clone(),
                tmp.path().join("machines"),
                tmp.path().join("staging"),
                None,
                Arc::new(|| Ok((HashSet::new(), HashSet::new()))),
            )
            .with_iso_builder(Arc::new(FakeIsoBuilder)),
        );

        let client_cfg = NodeClientConfig::new(
            format!("{base}/api/node/ws"),
            "kvm-test",
            "KVM Test",
            "labnode_e2e_tok",
            vec![OsFamily::Linux],
        );
        let client = NodeClient::new(
            client_cfg,
            provider.clone(),
            Arc::new(DummyMetrics),
            Arc::new(ProviderConsoleDialer::new(provider.clone())),
        )
        .with_hooks(hooks);

        // Wire an in-memory duplex WsFrame channel between a simulated controller and NodeClient.
        let (srv_to_node_tx, srv_to_node_rx) = mpsc::channel::<Result<WsFrame, String>>(64);
        let (node_to_srv_tx, mut node_to_srv_rx) = mpsc::channel::<WsFrame>(64);

        let ws = ChannelWs {
            rx: srv_to_node_rx,
            tx: node_to_srv_tx,
        };
        let shutdown = CancellationToken::new();
        let run_shutdown = shutdown.clone();
        let client_task = tokio::spawn(async move { client.run_session(ws, run_shutdown).await });

        // 1. Receive Hello, send Welcome.
        let hello_frame = node_to_srv_rx.recv().await.unwrap();
        assert!(matches!(hello_frame, WsFrame::Text(t) if t.contains("\"type\":\"hello\"")));
        srv_to_node_tx
            .send(Ok(WsFrame::Text(
                serde_json::to_string(&NodeMessage::Welcome {
                    protocol_version: 2,
                    labd_instance_id: "inst-1".into(),
                    effective_max_vms: None,
                    memory_reserve_mib: 2048,
                    artifact_chunk_bytes: 64 * 1024,
                    artifact_storage_origin: None,
                    controller_version: None,
                    update_only: false,
                })
                .unwrap(),
            )))
            .await
            .unwrap();

        // 2. EnsureImage pulls golden into node cache.
        let r1 = call_rpc(
            &srv_to_node_tx,
            &mut node_to_srv_rx,
            1,
            NodeRpcOp::EnsureImage {
                image: ImageRef::Artifact {
                    image_id: Uuid::new_v4(),
                    sha256: golden_sha.clone(),
                    size_bytes: golden_bytes.len() as u64,
                    format: "qcow2".into(),
                },
            },
        )
        .await
        .unwrap();
        assert!(matches!(r1, NodeRpcResult::Unit));
        assert!(cache.artifact_path(&golden_sha, "qcow2").unwrap().is_file());

        // 3. Create with ImageRef::Artifact + SeedSpec resolves both locally.
        let r2 = call_rpc(
            &srv_to_node_tx,
            &mut node_to_srv_rx,
            2,
            NodeRpcOp::Create {
                spec: RemoteCreateSpec {
                    backend_name: "tl-demo-1".into(),
                    os: OsFamily::Linux,
                    os_variant: "ubuntu".into(),
                    resources: Resources {
                        vcpus: 2,
                        memory_mib: 2048,
                        disk_gib: 20,
                    },
                    base_image: Some(ImageRef::Artifact {
                        image_id: Uuid::new_v4(),
                        sha256: golden_sha.clone(),
                        size_bytes: golden_bytes.len() as u64,
                        format: "qcow2".into(),
                    }),
                    install_media: vec![],
                    seed: Some(SeedSpec {
                        volume_label: "cidata".into(),
                        files: vec![("user-data".into(), b"secret-pw".to_vec())],
                    }),
                    network: "default".into(),
                    hardware: MachineHardwareConfig {
                        disk_bus: DiskBus::Sata,
                        secure_boot: Some(false),
                        tpm: Some(true),
                    },
                },
            },
        )
        .await
        .unwrap();
        assert!(matches!(r2, NodeRpcResult::String(ref s) if s == "tl-demo-1"));
        {
            let created = provider.created.lock().unwrap();
            assert_eq!(created.len(), 1);
            assert!(
                created[0]
                    .base_image
                    .as_deref()
                    .unwrap()
                    .ends_with(&format!("{golden_sha}.qcow2"))
            );
            assert_eq!(created[0].install_media.len(), 1);
            assert!(created[0].install_media[0].ends_with("tl-demo-1/seed.iso"));
            assert_eq!(created[0].hardware.disk_bus, DiskBus::Sata);
            assert_eq!(created[0].hardware.secure_boot, Some(false));
            assert_eq!(created[0].hardware.tpm, Some(true));
        }

        // 4. FlattenAndUpload flattens, uploads, and warms cache.
        let r3 = call_rpc(
            &srv_to_node_tx,
            &mut node_to_srv_rx,
            3,
            NodeRpcOp::FlattenAndUpload {
                backend_ref: "tl-demo-1".into(),
                upload: UploadGrant {
                    grant_id: Uuid::new_v4().to_string(),
                    max_bytes: 1024 * 1024,
                    expires_at: OffsetDateTime::now_utc(),
                },
            },
        )
        .await
        .unwrap();
        let NodeRpcResult::Uploaded(flat) = r3 else {
            panic!("expected Uploaded");
        };
        assert_eq!(flat.size_bytes, 23);
        assert!(
            cache
                .artifact_path(&flat.sha256, "qcow2")
                .unwrap()
                .is_file()
        );

        // 5. ExportAndUpload packs tar + uploads -> ImportFromArtifact downloads + unpacks + imports.
        let r4 = call_rpc(
            &srv_to_node_tx,
            &mut node_to_srv_rx,
            4,
            NodeRpcOp::ExportAndUpload {
                backend_ref: "tl-demo-1".into(),
                upload: UploadGrant {
                    grant_id: Uuid::new_v4().to_string(),
                    max_bytes: 1024 * 1024,
                    expires_at: OffsetDateTime::now_utc(),
                },
            },
        )
        .await
        .unwrap();
        let NodeRpcResult::Uploaded(exported) = r4 else {
            panic!("expected Uploaded");
        };
        let export_meta = exported.export.clone().unwrap();

        let r5 = call_rpc(
            &srv_to_node_tx,
            &mut node_to_srv_rx,
            5,
            NodeRpcOp::ImportFromArtifact {
                export: export_meta,
                artifact: ArtifactRef {
                    artifact_id: exported.upload_id,
                    sha256: exported.sha256,
                    size_bytes: exported.size_bytes,
                },
                base_image: Some(ImageRef::Artifact {
                    image_id: Uuid::new_v4(),
                    sha256: golden_sha.clone(),
                    size_bytes: golden_bytes.len() as u64,
                    format: "qcow2".into(),
                }),
            },
        )
        .await
        .unwrap();
        assert!(matches!(r5, NodeRpcResult::String(ref s) if s == "tl-demo-1"));
        {
            let imported = provider.imported.lock().unwrap();
            assert_eq!(imported.len(), 1);
            assert_eq!(imported[0].export.backend_ref, "tl-demo-1");
            assert!(
                imported[0]
                    .base_image
                    .as_deref()
                    .unwrap()
                    .ends_with(&format!("{golden_sha}.qcow2"))
            );
            assert!(imported[0].files.contains(&"disk0.qcow2".to_owned()));
            assert!(imported[0].files.contains(&"export.json".to_owned()));
        }

        shutdown.cancel();
        let _ = client_task.await;
    }

    #[derive(Default)]
    struct RecordingIsoBuilder {
        staged_files: Mutex<Vec<String>>,
    }

    fn collect_rel_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect_rel_files(root, &path, out);
            } else {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.push(rel);
            }
        }
    }

    #[async_trait]
    impl IsoBuilder for RecordingIsoBuilder {
        async fn build_iso(
            &self,
            stage_dir: &Path,
            volume_label: &str,
            out_iso: &Path,
        ) -> LabResult<()> {
            let mut files = Vec::new();
            collect_rel_files(stage_dir, stage_dir, &mut files);
            files.sort();
            *self.staged_files.lock().unwrap() = files;
            std::fs::write(out_iso, format!("ISO:{volume_label}")).unwrap();
            Ok(())
        }
    }

    #[tokio::test]
    async fn create_remote_stages_nested_windows_tlseed_iso() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = Arc::new(NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path())));
        let clients = Arc::new(
            ArtifactHttpClients::new(ArtifactClientConfig::new(
                "http://127.0.0.1:9",
                "labnode_e2e_tok",
            ))
            .unwrap(),
        );
        let provider = Arc::new(FakeProvider::default());
        let iso_builder = Arc::new(RecordingIsoBuilder::default());
        let hooks = Arc::new(
            ArtifactNodeHooks::new(
                Arc::new(DefaultNodeHooks),
                provider.clone(),
                clients,
                cache,
                tmp.path().join("machines"),
                tmp.path().join("staging"),
                None,
                Arc::new(|| Ok((HashSet::new(), HashSet::new()))),
            )
            .with_iso_builder(iso_builder.clone()),
        );

        let client_cfg = NodeClientConfig::new(
            "ws://127.0.0.1:9/api/node/ws",
            "kvm-win",
            "KVM Win",
            "labnode_e2e_tok",
            vec![OsFamily::Windows],
        );
        let client = NodeClient::new(
            client_cfg,
            provider.clone(),
            Arc::new(DummyMetrics),
            Arc::new(ProviderConsoleDialer::new(provider.clone())),
        )
        .with_hooks(hooks);

        let (srv_to_node_tx, srv_to_node_rx) = mpsc::channel::<Result<WsFrame, String>>(64);
        let (node_to_srv_tx, mut node_to_srv_rx) = mpsc::channel::<WsFrame>(64);
        let ws = ChannelWs {
            rx: srv_to_node_rx,
            tx: node_to_srv_tx,
        };
        let shutdown = CancellationToken::new();
        let run_shutdown = shutdown.clone();
        let client_task = tokio::spawn(async move { client.run_session(ws, run_shutdown).await });

        let hello_frame = node_to_srv_rx.recv().await.unwrap();
        assert!(matches!(hello_frame, WsFrame::Text(t) if t.contains("\"type\":\"hello\"")));
        srv_to_node_tx
            .send(Ok(WsFrame::Text(
                serde_json::to_string(&NodeMessage::Welcome {
                    protocol_version: 2,
                    labd_instance_id: "inst-win".into(),
                    effective_max_vms: None,
                    memory_reserve_mib: 2048,
                    artifact_chunk_bytes: 64 * 1024,
                    artifact_storage_origin: None,
                    controller_version: None,
                    update_only: false,
                })
                .unwrap(),
            )))
            .await
            .unwrap();

        let res = call_rpc(
            &srv_to_node_tx,
            &mut node_to_srv_rx,
            1,
            NodeRpcOp::Create {
                spec: RemoteCreateSpec {
                    backend_name: "tl-win11-golden".into(),
                    os: OsFamily::Windows,
                    os_variant: "win11".into(),
                    resources: Resources {
                        vcpus: 4,
                        memory_mib: 8192,
                        disk_gib: 64,
                    },
                    base_image: None,
                    install_media: vec![],
                    seed: Some(SeedSpec {
                        volume_label: "TLSEED".into(),
                        files: vec![
                            ("autounattend.xml".into(), b"<unattend/>".to_vec()),
                            ("testlab/setup.ps1".into(), b"Write-Host setup".to_vec()),
                            ("testlab/generalize.xml".into(), b"<unattend/>".to_vec()),
                            (
                                "testlab/specialize-bootstrap.ps1".into(),
                                b"exit 0".to_vec(),
                            ),
                        ],
                    }),
                    network: "default".into(),
                    hardware: MachineHardwareConfig::default(),
                },
            },
        )
        .await
        .unwrap();
        assert!(matches!(res, NodeRpcResult::String(ref s) if s == "tl-win11-golden"));

        assert_eq!(
            *iso_builder.staged_files.lock().unwrap(),
            vec![
                "autounattend.xml".to_owned(),
                "testlab/generalize.xml".to_owned(),
                "testlab/setup.ps1".to_owned(),
                "testlab/specialize-bootstrap.ps1".to_owned(),
            ]
        );
        {
            let created = provider.created.lock().unwrap();
            assert_eq!(created.len(), 1);
            assert_eq!(created[0].install_media.len(), 1);
            assert!(
                created[0].install_media[0].ends_with("tl-win11-golden/seed.iso"),
                "{:?}",
                created[0].install_media
            );
        }

        shutdown.cancel();
        let _ = client_task.await;
    }

    #[tokio::test]
    async fn create_remote_handles_duplicate_sha_and_concurrent_reversed_order_without_deadlock() {
        let img_a = b"artifact-a-qcow2-bytes".to_vec();
        let img_b = b"artifact-b-iso-bytes".to_vec();
        let sha_a = hex::encode(Sha256::digest(&img_a));
        let sha_b = hex::encode(Sha256::digest(&img_b));

        let ctrl_state = MockControllerState {
            artifacts: Arc::new(Mutex::new(std::collections::HashMap::from([
                (sha_a.clone(), img_a.clone()),
                (sha_b.clone(), img_b.clone()),
            ]))),
            uploads: Arc::new(Mutex::new(std::collections::HashMap::new())),
        };
        let app = Router::new()
            .route("/api/node/artifacts/{sha}", get(mock_get_artifact))
            .with_state(ctrl_state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp = tempfile::tempdir().unwrap();
        let provider = Arc::new(FakeProvider::default());
        let clients = Arc::new(
            ArtifactHttpClients::new(ArtifactClientConfig::new(
                format!("http://{addr}"),
                "labnode_test_tok",
            ))
            .unwrap(),
        );
        let cache = Arc::new(NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path())));
        let hooks = Arc::new(ArtifactNodeHooks::new(
            Arc::new(DefaultNodeHooks),
            provider.clone(),
            clients,
            cache,
            tmp.path().join("machines"),
            tmp.path().join("staging"),
            None,
            Arc::new(|| Ok((HashSet::new(), HashSet::new()))),
        ));

        let make_art = |sha: &str, size: usize, fmt: &str| ImageRef::Artifact {
            sha256: sha.to_owned(),
            size_bytes: size as u64,
            format: fmt.to_owned(),
            image_id: Uuid::new_v4(),
        };

        let (s2c_raw_tx, mut s2c_raw_rx) = mpsc::channel::<WsFrame>(64);
        let (s2c_res_tx, s2c_res_rx) = mpsc::channel::<Result<WsFrame, String>>(64);
        tokio::spawn(async move {
            while let Some(f) = s2c_raw_rx.recv().await {
                if s2c_res_tx.send(Ok(f)).await.is_err() {
                    break;
                }
            }
        });
        let (c2s_raw_tx, mut c2s_raw_rx) = mpsc::channel::<WsFrame>(64);
        let (c2s_res_tx, c2s_res_rx) = mpsc::channel::<Result<WsFrame, String>>(64);
        tokio::spawn(async move {
            while let Some(f) = c2s_raw_rx.recv().await {
                if c2s_res_tx.send(Ok(f)).await.is_err() {
                    break;
                }
            }
        });
        let server_ws = ChannelWs {
            rx: c2s_res_rx,
            tx: s2c_raw_tx,
        };
        let client_ws = ChannelWs {
            rx: s2c_res_rx,
            tx: c2s_raw_tx,
        };

        let session = Arc::new(lab_node::NodeSession::new(
            lab_node::NodeSessionConfig::new("node-deadlock-test", "Deadlock Node", "inst-dl")
                .with_expected_provider(ProviderKind::Libvirt)
                .with_liveness_timeout(Duration::from_secs(30))
                .with_stream_credit_window(256 * 1024),
        ));
        let client = NodeClient::new(
            NodeClientConfig::new(
                "ws://127.0.0.1:1/api/node/ws",
                "node-deadlock-test",
                "Deadlock Node",
                "labnode_test_tok",
                vec![OsFamily::Linux],
            ),
            provider.clone(),
            Arc::new(DummyMetrics),
            Arc::new(ProviderConsoleDialer::new(provider.clone())),
        )
        .with_hooks(hooks);

        let shutdown = CancellationToken::new();
        let sess_clone = session.clone();
        let server_shutdown = shutdown.clone();
        let server_task =
            tokio::spawn(
                async move { sess_clone.accept_session(server_ws, server_shutdown).await },
            );
        let client_shutdown = shutdown.clone();
        let client_task =
            tokio::spawn(async move { client.run_session(client_ws, client_shutdown).await });

        tokio::time::timeout(Duration::from_secs(5), async {
            while !session.is_online() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        // 1. Duplicate SHA across base_image + install_media (and twice in install_media) must NOT self-deadlock.
        let dup_spec = RemoteCreateSpec {
            backend_name: "tl-dup-sha".into(),
            os: OsFamily::Linux,
            os_variant: "ubuntu".into(),
            resources: Resources {
                vcpus: 2,
                memory_mib: 2048,
                disk_gib: 10,
            },
            base_image: Some(make_art(&sha_a, img_a.len(), "qcow2")),
            install_media: vec![
                make_art(&sha_a, img_a.len(), "qcow2"),
                make_art(&sha_a, img_a.len(), "qcow2"),
            ],
            network: "default".into(),
            seed: None,
            hardware: MachineHardwareConfig::default(),
        };
        let dup_res = tokio::time::timeout(
            Duration::from_secs(5),
            session.call(NodeRpcOp::Create { spec: dup_spec }, Duration::from_secs(5)),
        )
        .await
        .expect("duplicate SHA create_remote must not self-deadlock")
        .unwrap();
        assert!(matches!(dup_res, NodeRpcResult::String(ref s) if s == "tl-dup-sha"));

        // 2. Concurrent reversed-order creates ({A, B} vs {B, A}) must NOT ABBA-deadlock.
        let spec_ab = RemoteCreateSpec {
            backend_name: "tl-ab".into(),
            os: OsFamily::Linux,
            os_variant: "ubuntu".into(),
            resources: Resources {
                vcpus: 2,
                memory_mib: 2048,
                disk_gib: 10,
            },
            base_image: Some(make_art(&sha_a, img_a.len(), "qcow2")),
            install_media: vec![make_art(&sha_b, img_b.len(), "iso")],
            network: "default".into(),
            seed: None,
            hardware: MachineHardwareConfig::default(),
        };
        let spec_ba = RemoteCreateSpec {
            backend_name: "tl-ba".into(),
            os: OsFamily::Linux,
            os_variant: "ubuntu".into(),
            resources: Resources {
                vcpus: 2,
                memory_mib: 2048,
                disk_gib: 10,
            },
            base_image: Some(make_art(&sha_b, img_b.len(), "iso")),
            install_media: vec![make_art(&sha_a, img_a.len(), "qcow2")],
            network: "default".into(),
            seed: None,
            hardware: MachineHardwareConfig::default(),
        };

        let (r1, r2) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                session.call(NodeRpcOp::Create { spec: spec_ab }, Duration::from_secs(5)),
                session.call(NodeRpcOp::Create { spec: spec_ba }, Duration::from_secs(5)),
            )
        })
        .await
        .expect("concurrent reversed-order creates must not ABBA-deadlock");
        assert!(matches!(r1.unwrap(), NodeRpcResult::String(ref s) if s == "tl-ab"));
        assert!(matches!(r2.unwrap(), NodeRpcResult::String(ref s) if s == "tl-ba"));

        // 3. Duplicate create targeting a VM with an existing seed.iso must return Conflict
        //    WITHOUT overwriting or deleting the existing VM's seed.iso.
        let existing_seed = tmp.path().join("machines/tl-existing/seed.iso");
        std::fs::create_dir_all(existing_seed.parent().unwrap()).unwrap();
        std::fs::write(&existing_seed, b"original-seed-iso-bytes").unwrap();
        let dup_seed_spec = RemoteCreateSpec {
            backend_name: "tl-existing".into(),
            os: OsFamily::Linux,
            os_variant: "ubuntu".into(),
            resources: Resources {
                vcpus: 2,
                memory_mib: 2048,
                disk_gib: 10,
            },
            base_image: None,
            install_media: Vec::new(),
            network: "default".into(),
            seed: Some(SeedSpec {
                volume_label: "CIDATA".into(),
                files: vec![("user-data".into(), b"#cloud-config\n".to_vec())],
            }),
            hardware: MachineHardwareConfig::default(),
        };
        let dup_seed_err = session
            .call(
                NodeRpcOp::Create {
                    spec: dup_seed_spec,
                },
                Duration::from_secs(5),
            )
            .await
            .unwrap_err();
        assert_eq!(dup_seed_err.code(), "conflict");
        assert_eq!(
            std::fs::read(&existing_seed).unwrap(),
            b"original-seed-iso-bytes",
            "existing VM seed.iso must remain untouched on duplicate create"
        );

        shutdown.cancel();
        let _ = client_task.await;
        let _ = server_task.await;
    }

    struct ChannelWs {
        rx: mpsc::Receiver<Result<WsFrame, String>>,
        tx: mpsc::Sender<WsFrame>,
    }

    impl futures_util::Stream for ChannelWs {
        type Item = Result<WsFrame, String>;
        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            self.rx.poll_recv(cx)
        }
    }

    impl futures_util::Sink<WsFrame> for ChannelWs {
        type Error = String;
        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn start_send(self: std::pin::Pin<&mut Self>, item: WsFrame) -> Result<(), Self::Error> {
            self.tx.try_send(item).map_err(|e| e.to_string())
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn validate_backend_dir_name_rejects_unsafe_characters_and_oversized_names() {
        assert!(validate_backend_dir_name("tl-win11_dev.01").is_ok());
        for bad in [
            "",
            ".hidden",
            "-leading-dash",
            "a..b",
            "a/b",
            "a\\b",
            "with space",
            "with\"quote",
            &"a".repeat(129),
        ] {
            assert!(
                validate_backend_dir_name(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[tokio::test]
    async fn create_remote_rolls_back_late_finishing_vm_and_seed_iso_on_cancel() {
        use lab_node_proto::protocol::RpcErrorCode;
        use tokio::sync::Notify;

        struct BlockingCreateProvider {
            entered: Arc<Notify>,
            release: Arc<Notify>,
            deleted_notify: Arc<Notify>,
            deleted: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl Provider for BlockingCreateProvider {
            fn kind(&self) -> ProviderKind {
                ProviderKind::Libvirt
            }
            async fn list(&self) -> LabResult<Vec<DiscoveredMachine>> {
                Ok(Vec::new())
            }
            async fn state(&self, _r: &str) -> LabResult<MachineState> {
                Ok(MachineState::Stopped)
            }
            async fn create(&self, spec: &CreateSpec) -> LabResult<String> {
                self.entered.notify_one();
                self.release.notified().await;
                Ok(spec.backend_name.clone())
            }
            async fn start(&self, _r: &str) -> LabResult<()> {
                Ok(())
            }
            async fn stop(&self, _r: &str, _force: bool) -> LabResult<()> {
                Ok(())
            }
            async fn reboot(&self, _r: &str) -> LabResult<()> {
                Ok(())
            }
            async fn delete(&self, r: &str) -> LabResult<()> {
                self.deleted.lock().unwrap().push(r.to_owned());
                self.deleted_notify.notify_one();
                Ok(())
            }
            async fn consoles(&self, _r: &str) -> LabResult<Vec<ConsoleEndpoint>> {
                Ok(Vec::new())
            }
            async fn ip_address(&self, _r: &str) -> LabResult<Option<String>> {
                Ok(None)
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let deleted_notify = Arc::new(Notify::new());
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(BlockingCreateProvider {
            entered: entered.clone(),
            release: release.clone(),
            deleted_notify: deleted_notify.clone(),
            deleted: deleted.clone(),
        });
        let clients = Arc::new(
            ArtifactHttpClients::new(ArtifactClientConfig::new(
                "http://127.0.0.1:9",
                "labnode_00000000_test",
            ))
            .unwrap(),
        );
        let cache = Arc::new(NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path())));
        let hooks = ArtifactNodeHooks::new(
            Arc::new(DefaultNodeHooks),
            provider,
            clients,
            cache,
            tmp.path().join("machines"),
            tmp.path().join("staging"),
            None,
            Arc::new(|| Ok((HashSet::new(), HashSet::new()))),
        )
        .with_iso_builder(Arc::new(FakeIsoBuilder));

        let spec = RemoteCreateSpec {
            backend_name: "tl-zombie".into(),
            os: OsFamily::Linux,
            os_variant: "ubuntu".into(),
            resources: Resources {
                vcpus: 2,
                memory_mib: 2048,
                disk_gib: 10,
            },
            base_image: None,
            install_media: Vec::new(),
            network: "default".into(),
            seed: Some(SeedSpec {
                volume_label: "CIDATA".into(),
                files: vec![("user-data".into(), b"#cloud-config\n".to_vec())],
            }),
            hardware: MachineHardwareConfig::default(),
        };

        let (tx, _rx) = mpsc::channel(16);
        let cancel = CancellationToken::new();
        let ctx = RpcContext::new(1, tx, cancel.clone());
        let seed_path = tmp.path().join("machines/tl-zombie/seed.iso");

        let hooks = Arc::new(hooks);
        let hooks_call = hooks.clone();
        let call_task = tokio::spawn(async move { hooks_call.create_remote(&spec, &ctx).await });

        // Wait until `provider.create` has been entered (seed.iso already built).
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("provider.create should be entered");
        assert!(seed_path.exists(), "seed.iso must exist before create");

        // Cancel while `provider.create` is still running: `create_remote` returns Cancelled at once.
        cancel.cancel();
        let err = tokio::time::timeout(Duration::from_secs(5), call_task)
            .await
            .expect("create_remote must return promptly on cancel")
            .unwrap()
            .expect_err("cancelled create_remote must return Err");
        assert_eq!(err.code, RpcErrorCode::Cancelled);

        // Now let the blocking `provider.create` finish late: the detached rollback task must
        // immediately delete the late-finishing VM and remove `seed.iso`.
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), deleted_notify.notified())
            .await
            .expect("late-finishing VM must be rolled back via provider.delete");
        assert_eq!(*deleted.lock().unwrap(), vec!["tl-zombie".to_owned()]);
        // Wait briefly for `cleanup_seed_iso` right after `provider.delete` in the rollback task.
        for _ in 0..50 {
            if !seed_path.exists() {
                break;
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            !seed_path.exists(),
            "rollback task must remove seed.iso for cancelled create"
        );
    }

    #[tokio::test]
    async fn attach_media_remote_pulls_iso_artifact_and_dispatches_media_rpcs() {
        let iso_bytes = b"custom-installer-iso-image-payload".to_vec();
        let iso_sha = hex::encode(Sha256::digest(&iso_bytes));

        let ctrl_state = MockControllerState {
            artifacts: Arc::new(Mutex::new(std::collections::HashMap::from([(
                iso_sha.clone(),
                iso_bytes.clone(),
            )]))),
            uploads: Arc::new(Mutex::new(std::collections::HashMap::new())),
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/api/node/artifacts/{sha}", get(mock_get_artifact))
            .with_state(ctrl_state);
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp = tempfile::tempdir().unwrap();
        let provider = Arc::new(FakeProvider::default());
        let clients = Arc::new(
            ArtifactHttpClients::new(ArtifactClientConfig::new(&base, "labnode_media_tok"))
                .unwrap(),
        );
        let cache = Arc::new(NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path())));
        let hooks = Arc::new(ArtifactNodeHooks::new(
            Arc::new(DefaultNodeHooks),
            provider.clone(),
            clients,
            cache.clone(),
            tmp.path().join("machines"),
            tmp.path().join("staging"),
            None,
            Arc::new(|| Ok((HashSet::new(), HashSet::new()))),
        ));

        let client_cfg = NodeClientConfig::new(
            format!("{base}/api/node/ws"),
            "kvm-media",
            "KVM Media",
            "labnode_media_tok",
            vec![OsFamily::Linux],
        );
        let client = NodeClient::new(
            client_cfg,
            provider.clone(),
            Arc::new(DummyMetrics),
            Arc::new(ProviderConsoleDialer::new(provider.clone())),
        )
        .with_hooks(hooks);

        let (srv_to_node_tx, srv_to_node_rx) = mpsc::channel::<Result<WsFrame, String>>(64);
        let (node_to_srv_tx, mut node_to_srv_rx) = mpsc::channel::<WsFrame>(64);
        let ws = ChannelWs {
            rx: srv_to_node_rx,
            tx: node_to_srv_tx,
        };
        let shutdown = CancellationToken::new();
        let run_shutdown = shutdown.clone();
        let client_task = tokio::spawn(async move { client.run_session(ws, run_shutdown).await });

        // Handshake
        let _hello = node_to_srv_rx.recv().await.unwrap();
        srv_to_node_tx
            .send(Ok(WsFrame::Text(
                serde_json::to_string(&NodeMessage::Welcome {
                    protocol_version: 2,
                    labd_instance_id: "inst-media".into(),
                    effective_max_vms: None,
                    memory_reserve_mib: 2048,
                    artifact_chunk_bytes: 64 * 1024,
                    artifact_storage_origin: None,
                    controller_version: None,
                    update_only: false,
                })
                .unwrap(),
            )))
            .await
            .unwrap();

        // 1. AttachMedia with ImageRef::Artifact pulls ISO into cache and attaches cached path.
        let attached = call_rpc(
            &srv_to_node_tx,
            &mut node_to_srv_rx,
            10,
            NodeRpcOp::AttachMedia {
                backend_ref: "tl-iso-vm".into(),
                media: ImageRef::Artifact {
                    image_id: Uuid::new_v4(),
                    sha256: iso_sha.clone(),
                    size_bytes: iso_bytes.len() as u64,
                    format: "iso".into(),
                },
                target_dev: Some("sdb".into()),
            },
        )
        .await
        .unwrap();
        let NodeRpcResult::MediaSlot(slot) = attached else {
            panic!("expected MediaSlot, got {attached:?}");
        };
        let expected_cached = cache.artifact_path(&iso_sha, "iso").unwrap();
        assert!(expected_cached.is_file());
        assert_eq!(slot.target_dev, "sdb");
        assert_eq!(
            slot.source_path.as_deref(),
            Some(expected_cached.to_string_lossy().as_ref())
        );

        // 2. ListMedia returns the attached slot.
        let listed = call_rpc(
            &srv_to_node_tx,
            &mut node_to_srv_rx,
            11,
            NodeRpcOp::ListMedia {
                backend_ref: "tl-iso-vm".into(),
            },
        )
        .await
        .unwrap();
        let NodeRpcResult::MediaSlots(slots) = listed else {
            panic!("expected MediaSlots, got {listed:?}");
        };
        assert_eq!(slots, vec![slot]);

        // 3. EjectMedia clears the tray.
        let ejected = call_rpc(
            &srv_to_node_tx,
            &mut node_to_srv_rx,
            12,
            NodeRpcOp::EjectMedia {
                backend_ref: "tl-iso-vm".into(),
                target_dev: Some("sdb".into()),
            },
        )
        .await
        .unwrap();
        let NodeRpcResult::MediaSlot(empty) = ejected else {
            panic!("expected MediaSlot, got {ejected:?}");
        };
        assert_eq!(empty.target_dev, "sdb");
        assert_eq!(empty.source_path, None);

        shutdown.cancel();
        let _ = client_task.await;
    }
}
