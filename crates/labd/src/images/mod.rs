//! Where a new machine's disk comes from: the OS catalog, the image library (ISOs, golden
//! images, downloads, builds) and per-machine first-boot seeds.
//!
//! Downloaded discs go to the library (`library_dir`, default `<data_dir>/images/iso/`;
//! may be a removable drive, see docs/storage.md). Everything else lives under
//! `<data_dir>/images/`: `golden/` (read-only base disks that machines are linked clones
//! of: kept on the fast disk), `build/` (scratch while building), `logs/` (one build log
//! per job). Per-machine seed discs go to `<data_dir>/seeds/`. Free space is checked
//! before a download or build starts ([`crate::storage::Storage::require_space`]).
//!
//! [`ImageCatalog`] is what the machine-create flow needs; [`ImageLibrary`] is the real one.
//! [`NoImages`] / [`FakeImages`] are for tests and `dev_fake_provider`.

pub mod custom;
pub mod desktop;
pub mod download;
pub mod golden;
pub mod seed;
pub mod store;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use lab_core::{
    BaseImageBootMode, CatalogMedia, CatalogOs, CatalogPreset, CatalogResponse, CustomIsoInfo,
    Image, ImageKind, ImageSetup, ImageState, Job, JobKind, LabError, LabResult,
    MachineHardwareConfig, OsFamily, Resources, SizePreset, StorageKind, User,
};
use uuid::Uuid;

use crate::catalog::{Catalog, Entry, InstallMethod, OsEntry};
use crate::db::Db;
use crate::state::AppState;
use golden::{BuildTimeouts, WindowsBuild};
use store::{GuestRecord, ImageRecord};

/// Reserved `images.catalog_id` sentinel used by custom ISOs and custom base images derived from
/// ISO-booted or uncataloged machines (never matches any entry in `catalog.toml`).
pub const CUSTOM_CATALOG_ID: &str = "custom";

/// Reserved `machines.os_variant` sentinel for machines created via interactive ISO boot.
pub const CUSTOM_ISO_VARIANT: &str = "custom-iso";

/// Host paths for a machine's base image / install media (see `lab_core::CreateSpec`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResolvedMedia {
    pub base_image: Option<String>,
    pub install_media: Vec<String>,
}

/// What a new machine gets: its media, plus the guest's account/host name when the image
/// sets one up (stored in `machine_guest`).
#[derive(Debug, Clone, Default)]
pub struct Prepared {
    pub media: ResolvedMedia,
    /// Content-addressed or OCI logical base image reference for Protocol v2 remote workers (§6.1).
    pub remote_base_image: Option<lab_node::ImageRef>,
    /// Content-addressed logical install media references (ISOs) for Protocol v2 remote workers.
    pub remote_install_media: Vec<lab_node::ImageRef>,
    /// Ordered library ISO `(image_id, boot_order)` records to persist into `machine_media`.
    pub attached_media: Vec<(Uuid, Option<u32>)>,
    /// In-memory node-local seed ISO payload (zero `xorriso` or plaintext passwords on `labd`'s disk, §6.3).
    pub seed_spec: Option<lab_node::SeedSpec>,
    pub guest: Option<GuestRecord>,
    /// `true` for ISO-boot machines and `BaseImageBootMode::Raw` clones (skip guest-agent /
    /// hostname wait in `run_create`).
    pub raw_boot: bool,
    /// Base image ID recorded on `machines.base_image_id` for `used_by` protection.
    pub base_image_id: Option<Uuid>,
}

/// The machine being created.
#[derive(Debug, Clone)]
pub struct NewMachine {
    pub id: Uuid,
    pub name: String,
    pub backend_ref: String,
    pub os: OsFamily,
    pub os_variant: String,
    /// A custom base image to clone instead of the catalog image.
    pub base_image: Option<Uuid>,
    /// An installer ISO to boot on a blank disk instead of cloning a base image.
    pub iso_image: Option<Uuid>,
    /// Optional `virtio-win` driver ISO ID to attach as a second optical drive on ISO boot.
    pub virtio_win_image: Option<Uuid>,
    /// Effective KVM hardware configuration (disk bus, Secure Boot, TPM).
    pub hardware: MachineHardwareConfig,
}

pub const NO_IMAGE_HINT: &str = "Ask an admin to add it on the Images page.";

#[async_trait]
pub trait ImageCatalog: Send + Sync {
    /// Ok if a machine of this variant can be created now, else an error saying why.
    async fn check(&self, db: &Db, os: &OsFamily, os_variant: &str) -> LabResult<()>;
    /// Like [`check`](Self::check) for a custom base image: it exists, is ready and
    /// matches `os` (and `os_variant` unless `os_variant` is empty or `catalog_id == "custom"`).
    /// Returns it. The catalog image itself isn't needed.
    async fn check_custom(
        &self,
        db: &Db,
        os: &OsFamily,
        os_variant: &str,
        image: Uuid,
    ) -> LabResult<ImageRecord> {
        let r = store::get_image(db, image)
            .await?
            .filter(|r| r.image.custom.is_some())
            .ok_or_else(|| LabError::not_found("That base image"))?;
        let c = r.image.custom.as_ref().expect("custom");
        let variant_ok = os_variant.is_empty()
            || r.image.catalog_id == os_variant
            || (r.image.catalog_id == CUSTOM_CATALOG_ID && os_variant == CUSTOM_ISO_VARIANT);
        if !variant_ok || c.os != *os {
            return Err(LabError::invalid(
                format!(
                    "{} is based on \"{}\", not \"{os_variant}\"",
                    r.image.name, r.image.catalog_id
                ),
                Some("Pick the operating system the image is based on."),
            ));
        }
        match r.image.state {
            ImageState::Ready => Ok(r),
            ImageState::Pending => Err(LabError::invalid(
                format!("{} is still being made", r.image.name),
                Some("Wait for its job to finish (Images page)."),
            )),
            ImageState::Failed => Err(LabError::invalid(
                format!("{} failed", r.image.name),
                Some("Pick another image."),
            )),
        }
    }
    /// Verify that `iso_id` refers to a `Ready` ISO image (`kind == ImageKind::Iso`).
    async fn check_iso(&self, db: &Db, iso_id: Uuid) -> LabResult<ImageRecord> {
        let r = store::get_image(db, iso_id)
            .await?
            .filter(|r| r.image.kind == ImageKind::Iso)
            .ok_or_else(|| LabError::not_found("That ISO image"))?;
        match r.image.state {
            ImageState::Ready => Ok(r),
            ImageState::Pending => Err(LabError::invalid(
                format!("{} is still being uploaded or checked", r.image.name),
                Some("Wait for it to finish on the Images page."),
            )),
            ImageState::Failed => Err(LabError::invalid(
                format!("{} failed", r.image.name),
                Some("Delete it and upload or register it again."),
            )),
        }
    }
    /// Resolve the base image and write the machine's first-boot seed (runs in the job).
    async fn prepare(&self, db: &Db, m: &NewMachine) -> LabResult<Prepared>;
    /// Resolve the base image as a logical [`lab_node::ImageRef`] and build an in-memory
    /// [`lab_node::SeedSpec`] for a remote Protocol v2 worker (zero `xorriso` or plaintext seed
    /// files on `labd`'s disk, §6.3). Defaults to [`Self::prepare`] for fake/test catalogs.
    async fn prepare_remote(&self, db: &Db, m: &NewMachine) -> LabResult<Prepared> {
        self.prepare(db, m).await
    }
    /// Remove what `prepare` wrote (the machine is gone, or creating it failed).
    async fn release(&self, _guest: Option<&GuestRecord>) {}
    /// `GET /api/catalog`.
    async fn catalog(&self, db: &Db) -> LabResult<CatalogResponse>;
    /// The image library behind `/api/images`, if this catalog has one.
    fn library(&self) -> Option<&ImageLibrary> {
        None
    }
}

fn presets() -> Vec<CatalogPreset> {
    let mut out = Vec::new();
    for os in [OsFamily::Windows, OsFamily::Linux, OsFamily::MacOs] {
        for id in [SizePreset::Small, SizePreset::Medium, SizePreset::Large] {
            if let Some(r) = Resources::preset(&id, &os) {
                out.push(CatalogPreset {
                    id,
                    os,
                    vcpus: r.vcpus,
                    memory_mib: r.memory_mib,
                    disk_gib: r.disk_gib,
                });
            }
        }
    }
    out
}

/// The API view of a catalog entry; `reason` is why it can't be used now (None = it can).
fn catalog_os(o: &OsEntry, reason: Option<String>) -> CatalogOs {
    CatalogOs {
        id: o.id.clone(),
        os: o.os,
        name: o.name.clone(),
        description: o.description.clone(),
        available: reason.is_none(),
        reason,
        minutes: o.minutes,
        variant: o.variant.clone(),
        setup: match (o.unavailable.is_some(), o.install) {
            (true, _) | (_, InstallMethod::Manual | InstallMethod::Tart) => ImageSetup::Manual,
            (_, InstallMethod::CloudInit) => ImageSetup::Download,
            (_, InstallMethod::Autounattend | InstallMethod::CloudBuild) => ImageSetup::Build,
        },
        needs: o.needs.clone(),
        downloadable: o.source.downloadable(),
        source_page: o.source.page.clone(),
        build_minutes: o.build_minutes,
        min: Some(o.min.clone()),
        build_from: (o.install == InstallMethod::CloudBuild)
            .then(|| o.needs.first().cloned())
            .flatten(),
        // Filled in from this host's history by the catalog API (crate::estimates).
        ready: lab_core::Estimate::default(),
        build: None,
        snapshot: lab_core::Estimate::default(),
        make_image: None,
    }
}

fn catalog_media(c: &Catalog) -> Vec<CatalogMedia> {
    c.media
        .iter()
        .map(|m| CatalogMedia {
            id: m.id.clone(),
            name: m.name.clone(),
            description: m.description.clone(),
            downloadable: m.source.downloadable(),
        })
        .collect()
}

/// Per-node RPC timeout for best-effort worker cache eviction after `delete_image`.
const NODE_EVICT_TIMEOUT: Duration = Duration::from_secs(10);

/// Best-effort eviction of a deleted image's `sha256` from all currently online remote
/// compute nodes. Non-fatal if a node is offline, running an older worker without
/// `EvictImage`, or skips eviction because a VM backing chain still references the file.
async fn evict_image_from_nodes(st: &AppState, sha256: &str) {
    let sessions: Vec<(String, Arc<lab_node::NodeSession>)> = st
        .nodes
        .online_nodes()
        .into_iter()
        .filter_map(|n| n.v2_session().map(|s| (n.id.clone(), s)))
        .collect();
    if sessions.is_empty() {
        return;
    }
    let futs = sessions.into_iter().map(|(node_id, session)| async move {
        match session.evict_image(sha256, NODE_EVICT_TIMEOUT).await {
            Ok(true) => {
                tracing::debug!(
                    node = %node_id,
                    sha256,
                    "evicted deleted image from node cache"
                );
            }
            Ok(false) => {
                tracing::debug!(
                    node = %node_id,
                    sha256,
                    "skipped node cache eviction (still in use or locked)"
                );
            }
            Err(e) => {
                tracing::debug!(
                    node = %node_id,
                    sha256,
                    error = %e,
                    "best-effort node cache eviction did not complete"
                );
            }
        }
    });
    futures_util::future::join_all(futs).await;
}

fn no_image(os_variant: &str) -> LabError {
    LabError::invalid(
        format!("No installer or base image is available for \"{os_variant}\""),
        Some(NO_IMAGE_HINT),
    )
}

/// Nothing can be created (tests).
pub struct NoImages;

#[async_trait]
impl ImageCatalog for NoImages {
    async fn check(&self, _: &Db, _: &OsFamily, v: &str) -> LabResult<()> {
        Err(no_image(v))
    }
    async fn prepare(&self, _: &Db, m: &NewMachine) -> LabResult<Prepared> {
        Err(no_image(&m.os_variant))
    }
    async fn catalog(&self, _: &Db) -> LabResult<CatalogResponse> {
        Ok(CatalogResponse {
            os: vec![],
            presets: presets(),
            media: vec![],
        })
    }
}

/// Resolves every variant to a fake path, no guest account. Tests and `dev_fake_provider`.
pub struct FakeImages;

#[async_trait]
impl ImageCatalog for FakeImages {
    async fn check(&self, _: &Db, _: &OsFamily, _: &str) -> LabResult<()> {
        Ok(())
    }
    async fn prepare(&self, db: &Db, m: &NewMachine) -> LabResult<Prepared> {
        if let Some(iso_id) = m.iso_image {
            let iso = self.check_iso(db, iso_id).await?;
            let mut install_media = vec![iso.image.path.clone()];
            let mut attached_media = vec![(iso.image.id, Some(1))];
            if let Some(vw_id) = m.virtio_win_image
                && let Ok(vw) = self.check_iso(db, vw_id).await
            {
                install_media.push(vw.image.path);
                attached_media.push((vw.image.id, None));
            }
            return Ok(Prepared {
                media: ResolvedMedia {
                    base_image: None,
                    install_media,
                },
                remote_base_image: None,
                remote_install_media: vec![],
                attached_media,
                seed_spec: None,
                guest: None,
                raw_boot: true,
                base_image_id: None,
            });
        }
        if let Some(base_id) = m.base_image
            && let Ok(rec) = self.check_custom(db, &m.os, &m.os_variant, base_id).await
        {
            let raw_boot = rec
                .image
                .custom
                .as_ref()
                .is_some_and(|c| c.boot_mode == BaseImageBootMode::Raw);
            return Ok(Prepared {
                media: ResolvedMedia {
                    base_image: Some(rec.image.path),
                    install_media: vec![],
                },
                remote_base_image: None,
                remote_install_media: vec![],
                attached_media: vec![],
                seed_spec: None,
                guest: None,
                raw_boot,
                base_image_id: Some(base_id),
            });
        }
        Ok(Prepared {
            media: ResolvedMedia {
                base_image: Some(format!("/fake/images/{}.qcow2", m.os_variant)),
                install_media: vec![],
            },
            remote_base_image: None,
            remote_install_media: vec![],
            attached_media: vec![],
            seed_spec: None,
            guest: None,
            raw_boot: false,
            base_image_id: None,
        })
    }
    async fn catalog(&self, _: &Db) -> LabResult<CatalogResponse> {
        let c = Catalog::embedded();
        Ok(CatalogResponse {
            os: c.os.iter().map(|o| catalog_os(o, None)).collect(),
            presets: presets(),
            media: catalog_media(c),
        })
    }
}

/// The real catalog + image library.
pub struct ImageLibrary {
    catalog: Catalog,
    data_dir: PathBuf,
    /// Catalog ids with a download/check/build running (one at a time per id).
    busy: Mutex<HashMap<String, Activity>>,
    pub timeouts: BuildTimeouts,
    /// SSH public keys added to every Linux clone (admin convenience; optional).
    pub ssh_keys: Vec<String>,
    /// Name prefix of golden-build VMs (default [`golden::GOLDEN_PREFIX`]). The reconciler
    /// never adopts domains with this prefix.
    pub build_prefix: String,
    /// Compute node registry used to determine availability of `install = "tart"` (macOS) images.
    nodes: Option<Arc<crate::providers::NodeRegistry>>,
}

/// What a busy catalog id is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Downloading,
    Checking,
    Building,
}

/// Releases a catalog id's busy flag when the job ends.
struct BusyGuard {
    st: AppState,
    id: String,
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        if let Some(lib) = self.st.images.library() {
            crate::lock_unpoison(&lib.busy).remove(&self.id);
        }
    }
}

impl ImageLibrary {
    pub fn new(catalog: Catalog, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            catalog,
            data_dir: data_dir.into(),
            busy: Mutex::default(),
            timeouts: BuildTimeouts::default(),
            ssh_keys: vec![],
            build_prefix: golden::GOLDEN_PREFIX.to_owned(),
            nodes: None,
        }
    }

    /// Attach the [`crate::providers::NodeRegistry`] so `install = "tart"` catalog entries
    /// reflect live online/offline status across registered macOS compute nodes.
    #[must_use]
    pub fn with_nodes(mut self, nodes: Arc<crate::providers::NodeRegistry>) -> Self {
        self.nodes = Some(nodes);
        self
    }

    pub fn catalog_def(&self) -> &Catalog {
        &self.catalog
    }

    pub fn images_dir(&self) -> PathBuf {
        self.data_dir.join("images")
    }

    pub fn seeds_dir(&self) -> PathBuf {
        self.data_dir.join("seeds")
    }

    pub fn log_path(&self, job_id: Uuid) -> PathBuf {
        self.images_dir().join("logs").join(format!("{job_id}.log"))
    }

    fn claim(&self, st: &AppState, id: &str, what: Activity) -> LabResult<BusyGuard> {
        let mut busy = crate::lock_unpoison(&self.busy);
        if busy.contains_key(id) {
            return Err(LabError::conflict(
                format!("\"{id}\" is already being downloaded, checked or built"),
                Some("Wait for that job to finish."),
            ));
        }
        busy.insert(id.to_owned(), what);
        Ok(BusyGuard {
            st: st.clone(),
            id: id.to_owned(),
        })
    }

    pub fn activity(&self, id: &str) -> Option<Activity> {
        crate::lock_unpoison(&self.busy).get(id).copied()
    }

    pub async fn list(&self, db: &Db) -> LabResult<Vec<Image>> {
        Ok(store::list_images(db)
            .await?
            .into_iter()
            .map(|r| r.image)
            .collect())
    }

    async fn ready(&self, db: &Db, id: &str, kind: ImageKind) -> LabResult<Option<ImageRecord>> {
        store::find_image(db, id, kind, ImageState::Ready).await
    }

    /// Why `entry` can't be used right now (None = it can).
    async fn unavailable_reason(&self, db: &Db, o: &OsEntry) -> LabResult<Option<String>> {
        if let Some(r) = &o.unavailable {
            return Ok(Some(r.clone()));
        }
        if o.install == InstallMethod::Tart {
            let mac_nodes = self
                .nodes
                .as_ref()
                .map(|r| r.nodes_for_os(OsFamily::MacOs))
                .unwrap_or_default();
            return Ok(if mac_nodes.iter().any(|n| n.is_schedulable_online()) {
                None
            } else if let Some(first) = mac_nodes.iter().find(|n| n.is_online()) {
                Some(format!(
                    "The Mac node ({}) is draining or not schedulable right now.",
                    first.display_name()
                ))
            } else if let Some(first) = mac_nodes.first() {
                Some(format!(
                    "The Mac node ({}) is offline. Start lab-node on your Mac to create {} machines.",
                    first.display_name(),
                    o.name
                ))
            } else {
                Some(format!(
                    "No Mac node is enrolled on this controller. Join a macOS lab-node worker to create {} machines.",
                    o.name
                ))
            });
        }
        if self.ready(db, &o.id, ImageKind::Golden).await?.is_some() {
            return Ok(None);
        }
        let activity = self.activity(&o.id);
        Ok(Some(match (o.install, activity) {
            (InstallMethod::Manual | InstallMethod::Tart, _) => {
                format!("{} isn't automated yet.", o.name)
            }
            (InstallMethod::CloudInit, Some(_)) => format!(
                "The {} image is being downloaded. Try again in a few minutes.",
                o.name
            ),
            (InstallMethod::CloudInit, None) => {
                format!("An admin needs to download the {} image first.", o.name)
            }
            (InstallMethod::Autounattend, Some(Activity::Building))
            | (InstallMethod::CloudBuild, Some(_)) => format!(
                "The {} base image is being built (about {} minutes). Try again later.",
                o.name,
                o.build_minutes.unwrap_or(15)
            ),
            (InstallMethod::Autounattend, Some(_)) => format!(
                "The {} installer is being added. An admin then needs to build the base image.",
                o.name
            ),
            (InstallMethod::CloudBuild, None) => {
                let base = o.needs.first().and_then(|n| self.catalog.os_entry(n));
                match base {
                    Some(b) if self.ready(db, &b.id, ImageKind::Golden).await?.is_none() => {
                        format!(
                            "An admin needs to download the {} image and build the {} base image first.",
                            b.name, o.name
                        )
                    }
                    _ => format!("An admin needs to build the {} base image first.", o.name),
                }
            }
            (InstallMethod::Autounattend, None) => {
                if self.ready(db, &o.id, ImageKind::Iso).await?.is_some() {
                    format!("An admin needs to build the {} base image first.", o.name)
                } else {
                    format!(
                        "An admin needs to add the {} installer ISO and build the base image first.",
                        o.name
                    )
                }
            }
        }))
    }

    /// Start downloading a catalog entry (an OS image or a driver disc).
    pub async fn start_download(
        &self,
        st: &AppState,
        user: Uuid,
        catalog_id: &str,
    ) -> LabResult<Job> {
        self.start_download_with_labels(st, user, catalog_id, Vec::new())
            .await
    }

    /// Start downloading a catalog entry with optional `required_node_labels`.
    pub async fn start_download_with_labels(
        &self,
        st: &AppState,
        user: Uuid,
        catalog_id: &str,
        required_node_labels: Vec<String>,
    ) -> LabResult<Job> {
        let entry = self.catalog.require(catalog_id)?;
        let src = entry.source().clone();
        let (Some(url), Some(file)) = (src.url.clone(), src.file.clone()) else {
            return Err(LabError::invalid(
                format!("{} can't be downloaded automatically", entry.name()),
                Some(src.hint.as_deref().unwrap_or(
                    "Download it manually, then upload or register it on the Images page.",
                )),
            ));
        };
        let golden = matches!(entry, Entry::Os(o) if o.download_is_golden());
        let kind = if golden {
            ImageKind::Golden
        } else {
            ImageKind::Iso
        };
        if self.ready(&st.db, catalog_id, kind).await?.is_some() {
            return Err(LabError::conflict(
                format!("{} is already downloaded", entry.name()),
                Some("Delete the old copy first if you want a fresh one."),
            ));
        }
        // ISOs go to the library (which may be a drive that's unplugged); images machines
        // are cloned from stay on the fast data disk.
        let loc = if golden {
            StorageKind::Data
        } else {
            StorageKind::Library
        };
        let dir = if golden {
            st.storage.require(StorageKind::Data)?;
            self.images_dir().join("golden")
        } else {
            st.storage.require(StorageKind::Library)?
        };
        let allow_private = st.config.allow_private_downloads_enabled();
        crate::ssrf::validate_url_syntax(&url, allow_private)?;
        if let Some(sha_url) = src.sha256_url.as_deref() {
            crate::ssrf::validate_url_syntax(sha_url, allow_private)?;
        }
        // Free space before anything starts: what the server says the file is.
        let client = download::client_with_policy(allow_private)?;
        if let Some(size) = download::content_length(&client, &url).await {
            st.storage
                .require_space(loc, size, &format!("Downloading {}", entry.name()))?;
        }
        let guard = self.claim(st, catalog_id, Activity::Downloading)?;
        let dest = dir.join(&file);
        let id = Uuid::new_v4();
        let rec = ImageRecord {
            image: Image {
                id,
                catalog_id: catalog_id.to_owned(),
                kind,
                name: entry.name().to_owned(),
                path: dest.to_string_lossy().into_owned(),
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
                baked_packs: Vec::new(),
                required_node_labels,
            },
            source_url: Some(url.clone()),
            built_from: None,
        };
        store::insert_image(&st.db, &rec).await?;
        let (st2, name) = (st.clone(), entry.name().to_owned());
        // A downloaded base image: its download time serves as its "build" estimate.
        let timed = golden.then(|| entry.id().to_owned());
        let job = st
            .jobs
            .submit_with_steps(
                JobKind::DownloadImage,
                None,
                user,
                format!("Waiting to download {name}"),
                vec![
                    "Looking up the published checksum".to_owned(),
                    format!("Downloading {name}"),
                ],
                move |ctx| async move {
                    let _guard = guard;
                    if let Some(id) = timed {
                        ctx.time_as(crate::estimates::BUILD, id);
                    }
                    let r = async {
                        let client = download::client_with_policy(
                            st2.config.allow_private_downloads_enabled(),
                        )?;
                        ctx.step(0, Some(0.0)).await?;
                        let expected = download::expected_sha256(
                            &client,
                            src.sha256.as_deref(),
                            src.sha256_url.as_deref(),
                            &file,
                        )
                        .await?;
                        ctx.step(1, Some(0.0)).await?;
                        let storage = st2.storage.clone();
                        let what = format!("Downloading {name}");
                        let (size, sha) = download::download(
                            &ctx,
                            &client,
                            &url,
                            &dest,
                            &name,
                            expected.as_deref(),
                            &move |n| storage.require_space(loc, n, &what),
                        )
                        .await?;
                        if golden {
                            golden::make_read_only(&dest).await?;
                        }
                        if st2.artifacts.backend() == crate::config::ArtifactBackend::R2 {
                            let key = if golden {
                                crate::artifacts::golden_key(&sha)?
                            } else {
                                crate::artifacts::iso_key(&sha)?
                            };
                            ctx.log(format!("Uploading {name} to object storage ({key})"))
                                .await?;
                            st2.artifacts.put_local_file(&key, &dest).await?;
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::PermissionsExt as _;
                                let _ = tokio::fs::set_permissions(
                                    &dest,
                                    std::fs::Permissions::from_mode(0o644),
                                )
                                .await;
                            }
                            let _ = tokio::fs::remove_file(&dest).await;
                            store::set_image_path(&st2.db, id, &key).await?;
                        }
                        store::set_image_result(
                            &st2.db,
                            id,
                            ImageState::Ready,
                            Some(size),
                            Some(&sha),
                            None,
                        )
                        .await?;
                        let note = if expected.is_some() {
                            "checksum matches"
                        } else {
                            "no published checksum; recorded it"
                        };
                        ctx.update(format!("Downloaded {name} ({note})"), Some(1.0))
                            .await
                    }
                    .await;
                    if let Err(e) = &r {
                        let _ = store::set_image_result(
                            &st2.db,
                            id,
                            ImageState::Failed,
                            None,
                            None,
                            Some(&e.to_string()),
                        )
                        .await;
                    }
                    r
                },
            )
            .await;
        let job = match job {
            Ok(j) => j,
            Err(e) => {
                store::delete_image(&st.db, id).await?;
                return Err(e);
            }
        };
        store::set_image_job(&st.db, id, job.id).await?;
        Ok(job)
    }

    /// Register a file that's already on the host (never moved or modified): hash it in a
    /// job, and check it against the catalog's checksum if there is one.
    pub async fn register(
        &self,
        st: &AppState,
        user: Uuid,
        catalog_id: &str,
        path: &str,
        required_node_labels: Vec<String>,
    ) -> LabResult<Job> {
        let entry = self.catalog.require(catalog_id)?;
        let p = Path::new(path);
        if !p.is_absolute() {
            return Err(LabError::invalid(
                format!("\"{path}\" isn't an absolute path"),
                Some("Use the full path on the host, like /srv/iso/Win11.iso."),
            ));
        }
        let canon = std::fs::canonicalize(p).map_err(|e| {
            LabError::invalid(
                format!("{path} can't be opened on the host: {e}"),
                Some("Check the path; the file must be on the Testlab host itself."),
            )
        })?;
        let meta = std::fs::metadata(&canon)
            .map_err(|e| LabError::invalid(format!("{path}: {e}"), None))?;
        if !meta.is_file() {
            return Err(LabError::invalid(
                format!("{path} isn't a regular file"),
                Some("Point at the .iso / image file itself."),
            ));
        }
        let golden = matches!(entry, Entry::Os(o) if o.download_is_golden());
        let kind = if golden {
            ImageKind::Golden
        } else {
            ImageKind::Iso
        };
        if self.ready(&st.db, catalog_id, kind).await?.is_some() {
            return Err(LabError::conflict(
                format!("{} already has a ready image", entry.name()),
                Some("Delete the old one first."),
            ));
        }
        if golden {
            return Err(LabError::invalid(
                format!(
                    "{} images are cloned directly, so they must be downloaded by Testlab",
                    entry.name()
                ),
                Some("Download it from the Images page instead."),
            ));
        }
        let guard = self.claim(st, catalog_id, Activity::Checking)?;
        let id = Uuid::new_v4();
        let rec = ImageRecord {
            image: Image {
                id,
                catalog_id: catalog_id.to_owned(),
                kind,
                name: entry.name().to_owned(),
                path: canon.to_string_lossy().into_owned(),
                state: ImageState::Pending,
                size_bytes: Some(meta.len()),
                sha256: None,
                managed: false,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: crate::db::now(),
                custom: None,
                custom_iso: None,
                baked_packs: Vec::new(),
                required_node_labels,
            },
            source_url: None,
            built_from: None,
        };
        store::insert_image(&st.db, &rec).await?;
        let (st2, name, expected) = (
            st.clone(),
            entry.name().to_owned(),
            entry.source().sha256.clone(),
        );
        let job = st
            .jobs
            .submit_with_steps(
                JobKind::DownloadImage,
                None,
                user,
                format!("Waiting to check {name}"),
                vec![format!("Checking {name} (SHA-256)")],
                move |ctx| async move {
                    let _guard = guard;
                    let r = async {
                        ctx.step(0, Some(0.0)).await?;
                        let (size, sha) = download::hash_file(Some(&ctx), &canon, &name).await?;
                        if let Some(exp) = &expected
                            && !exp.eq_ignore_ascii_case(&sha)
                        {
                            return Err(download::mismatch(&name, exp, &sha));
                        }
                        if st2.artifacts.backend() == crate::config::ArtifactBackend::R2 {
                            let key = crate::artifacts::iso_key(&sha)?;
                            ctx.log(format!("Uploading {name} to object storage ({key})"))
                                .await?;
                            // Upload the user's host file to R2 without deleting or modifying it.
                            st2.artifacts.put_local_file(&key, &canon).await?;
                            store::set_image_path(&st2.db, id, &key).await?;
                        }
                        store::set_image_result(
                            &st2.db,
                            id,
                            ImageState::Ready,
                            Some(size),
                            Some(&sha),
                            None,
                        )
                        .await?;
                        ctx.update(format!("{name} is registered"), Some(1.0)).await
                    }
                    .await;
                    if let Err(e) = &r {
                        let _ = store::set_image_result(
                            &st2.db,
                            id,
                            ImageState::Failed,
                            None,
                            None,
                            Some(&e.to_string()),
                        )
                        .await;
                    }
                    r
                },
            )
            .await;
        let job = match job {
            Ok(j) => j,
            Err(e) => {
                store::delete_image(&st.db, id).await?;
                return Err(e);
            }
        };
        store::set_image_job(&st.db, id, job.id).await?;
        Ok(job)
    }

    /// Register a custom (non-catalog) ISO file that is already on the host (never moved,
    /// modified, or deleted by Testlab). Computes its SHA-256 in a background job and uploads
    /// a copy to R2 when running in R2 artifact mode.
    #[expect(
        clippy::too_many_arguments,
        reason = "custom ISO registration forwards validated API fields"
    )]
    pub async fn register_custom_iso(
        &self,
        st: &AppState,
        by: &User,
        raw_name: &str,
        os: OsFamily,
        raw_description: &str,
        path: &str,
        required_node_labels: Vec<String>,
    ) -> LabResult<(Uuid, Job)> {
        if !matches!(os, OsFamily::Linux | OsFamily::Windows) {
            return Err(LabError::invalid(
                "Custom ISOs are only supported for Linux and Windows",
                Some("Pick Linux or Windows."),
            )
            .on_field("os"));
        }
        let name = custom::validate_name(raw_name).map_err(|e| e.on_field("name"))?;
        let description =
            custom::validate_description(raw_description).map_err(|e| e.on_field("description"))?;
        if store::custom_name_taken(&st.db, ImageKind::Iso, &name, None).await? {
            return Err(LabError::invalid(
                format!("There's already a custom ISO called \"{name}\""),
                Some("Pick a different name."),
            )
            .on_field("name"));
        }
        let p = Path::new(path);
        if !p.is_absolute() {
            return Err(LabError::invalid(
                format!("\"{path}\" isn't an absolute path"),
                Some("Use the full path on the host, like /srv/iso/debian-13.iso."),
            )
            .on_field("path"));
        }
        let canon = tokio::fs::canonicalize(p).await.map_err(|e| {
            LabError::invalid(
                format!("{path} can't be opened on the host: {e}"),
                Some("Check the path; the file must be on the Testlab host itself."),
            )
            .on_field("path")
        })?;
        let meta = tokio::fs::metadata(&canon)
            .await
            .map_err(|e| LabError::invalid(format!("{path}: {e}"), None).on_field("path"))?;
        if !meta.is_file() {
            return Err(LabError::invalid(
                format!("{path} isn't a regular file"),
                Some("Point at the .iso file itself."),
            )
            .on_field("path"));
        }

        let id = Uuid::new_v4();
        let rec = ImageRecord {
            image: Image {
                id,
                catalog_id: CUSTOM_CATALOG_ID.to_owned(),
                kind: ImageKind::Iso,
                name: name.clone(),
                path: canon.to_string_lossy().into_owned(),
                state: ImageState::Pending,
                size_bytes: Some(meta.len()),
                sha256: None,
                managed: false,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: crate::db::now(),
                custom: None,
                custom_iso: Some(CustomIsoInfo {
                    description,
                    os,
                    created_by: by.id,
                    created_by_login: by.login.clone(),
                }),
                baked_packs: Vec::new(),
                required_node_labels,
            },
            source_url: None,
            built_from: None,
        };
        store::insert_image(&st.db, &rec).await?;
        let st2 = st.clone();
        let name_for_job = name.clone();
        let job = st
            .jobs
            .submit_with_steps(
                JobKind::DownloadImage,
                None,
                by.id,
                format!("Waiting to check {name}"),
                vec![format!("Checking {name} (SHA-256)")],
                move |ctx| async move {
                    let r = async {
                        ctx.step(0, Some(0.0)).await?;
                        let (size, sha) =
                            download::hash_file(Some(&ctx), &canon, &name_for_job).await?;
                        if st2.artifacts.backend() == crate::config::ArtifactBackend::R2 {
                            let key = crate::artifacts::iso_key(&sha)?;
                            ctx.log(format!(
                                "Uploading {name_for_job} to object storage ({key})"
                            ))
                            .await?;
                            st2.artifacts.put_local_file(&key, &canon).await?;
                            store::set_image_path(&st2.db, id, &key).await?;
                        }
                        store::set_image_result(
                            &st2.db,
                            id,
                            ImageState::Ready,
                            Some(size),
                            Some(&sha),
                            None,
                        )
                        .await?;
                        ctx.update(format!("{name_for_job} is registered"), Some(1.0))
                            .await
                    }
                    .await;
                    if let Err(e) = &r {
                        let _ = store::set_image_result(
                            &st2.db,
                            id,
                            ImageState::Failed,
                            None,
                            None,
                            Some(&e.to_string()),
                        )
                        .await;
                    }
                    r
                },
            )
            .await;
        let job = match job {
            Ok(j) => j,
            Err(e) => {
                store::delete_image(&st.db, id).await?;
                return Err(e);
            }
        };
        store::set_image_job(&st.db, id, job.id).await?;
        Ok((id, job))
    }

    /// Build the golden image for a catalog entry. Cloud images: this is the download.
    pub async fn start_build(
        &self,
        st: &AppState,
        user: Uuid,
        catalog_id: &str,
        keep_vm_on_failure: bool,
    ) -> LabResult<Job> {
        self.start_build_with_labels(st, user, catalog_id, keep_vm_on_failure, Vec::new())
            .await
    }

    /// Build the golden image for a catalog entry with optional `required_node_labels`.
    pub async fn start_build_with_labels(
        &self,
        st: &AppState,
        user: Uuid,
        catalog_id: &str,
        keep_vm_on_failure: bool,
        required_node_labels: Vec<String>,
    ) -> LabResult<Job> {
        let o = self.catalog.os_entry(catalog_id).ok_or_else(|| {
            LabError::invalid(
                format!("\"{catalog_id}\" isn't an operating system in the catalog"),
                Some("List the OS catalog to see valid IDs."),
            )
        })?;
        if let Some(r) = &o.unavailable {
            return Err(LabError::invalid(r.clone(), None));
        }
        match o.install {
            InstallMethod::CloudInit => {
                return self
                    .start_download_with_labels(st, user, catalog_id, required_node_labels)
                    .await;
            }
            InstallMethod::CloudBuild => {
                let o = o.clone();
                return self
                    .start_cloud_build(st, user, &o, keep_vm_on_failure, required_node_labels)
                    .await;
            }
            InstallMethod::Tart => {
                return Err(LabError::invalid(
                    format!(
                        "{} uses a Tart OCI base image on the Mac node and doesn't need a local build",
                        o.name
                    ),
                    Some(
                        "Pre-pull the base image on your Mac with `tart pull` if you want faster first creates.",
                    ),
                ));
            }
            InstallMethod::Manual => {
                return Err(LabError::invalid(
                    format!("{} can't be built automatically yet", o.name),
                    None,
                ));
            }
            InstallMethod::Autounattend => {}
        }
        let build_node =
            crate::services::machines::node_for_provider(st, lab_core::ProviderKind::Libvirt)?;
        if !build_node.is_remote() && !seed::xorriso_available() {
            return Err(LabError::backend(
                "xorriso is not installed on the host",
                Some(seed::XORRISO_HINT),
            ));
        }
        let iso = self
            .ready(&st.db, catalog_id, ImageKind::Iso)
            .await?
            .ok_or_else(|| {
                LabError::invalid(
                    format!("There's no {} installer ISO yet", o.name),
                    Some(
                        o.source
                            .hint
                            .as_deref()
                            .unwrap_or("Register the installer ISO first."),
                    ),
                )
            })?;
        let mut virtio = None;
        let mut build_inputs = vec![iso.image.id];
        for need in &o.needs {
            let r = self
                .ready(&st.db, need, ImageKind::Iso)
                .await?
                .ok_or_else(|| {
                    let name = self.catalog.entry(need).map_or(need.as_str(), |e| e.name());
                    LabError::invalid(
                        format!(
                            "Building {} needs the {name} disc, which isn't in the library yet",
                            o.name
                        ),
                        Some(&format!(
                            "Download or upload `{need}` on the Images page first."
                        )),
                    )
                })?;
            build_inputs.push(r.image.id);
            if need == "virtio-win" {
                virtio = Some(r);
            }
        }
        let virtio = virtio.ok_or_else(|| {
            LabError::invalid(format!("{} must list virtio-win under `needs`", o.id), None)
        })?;
        if st.artifacts.backend() == crate::config::ArtifactBackend::LocalFs {
            // The installer discs may be on a library drive that's unplugged.
            st.storage.require_readable(Path::new(&iso.image.path))?;
            st.storage.require_readable(Path::new(&virtio.image.path))?;
            // Room for the build VM's disk and the golden copy of it, before anything starts:
            // a previous build's real size if there is one, else the estimate.
            let expected = self
                .ready(&st.db, catalog_id, ImageKind::Golden)
                .await?
                .and_then(|g| g.image.size_bytes)
                .unwrap_or_else(|| crate::storage::golden_estimate(o.os))
                .max(crate::storage::golden_estimate(o.os) / 2);
            st.storage.require_space(
                StorageKind::Data,
                crate::storage::golden_build_need(expected),
                &format!("Building the {} base image", o.name),
            )?;
        }
        crate::services::machines::admit_node(
            st,
            &build_node,
            golden::BUILD_RESOURCES.memory_mib,
            1,
            0,
            None,
        )
        .await?;
        let guard = self.claim(st, catalog_id, Activity::Building)?;
        let id = Uuid::new_v4();
        let rec = ImageRecord {
            image: Image {
                id,
                catalog_id: catalog_id.to_owned(),
                kind: ImageKind::Golden,
                name: format!("{} base image", o.name),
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
                baked_packs: Vec::new(),
                required_node_labels,
            },
            source_url: None,
            built_from: Some(iso.image.id),
        };
        store::insert_image_with_inputs(&st.db, &rec, &build_inputs).await?;
        let build = WindowsBuild {
            entry: o.clone(),
            iso,
            virtio,
            golden_id: id,
            node_id: build_node.id.clone(),
            keep_vm_on_failure,
            timeouts: self.timeouts.clone(),
            vm_prefix: self.build_prefix.clone(),
        };
        let st2 = st.clone();
        let job = st
            .jobs
            .submit_with_steps(
                JobKind::BuildGolden,
                None,
                user,
                format!("Waiting to build the {} base image", o.name),
                golden::build_steps_plan(),
                move |ctx| async move {
                    let _guard = guard;
                    ctx.time_as(crate::estimates::BUILD, build.entry.id.clone());
                    golden::run_windows_build(st2, ctx, build).await
                },
            )
            .await;
        let job = match job {
            Ok(j) => j,
            Err(e) => {
                store::delete_image(&st.db, id).await?;
                return Err(e);
            }
        };
        store::set_image_job(&st.db, id, job.id).await?;
        Ok(job)
    }

    /// Build a golden image on another entry's cloud image (`cloud_build`).
    async fn start_cloud_build(
        &self,
        st: &AppState,
        user: Uuid,
        o: &OsEntry,
        keep_vm_on_failure: bool,
        required_node_labels: Vec<String>,
    ) -> LabResult<Job> {
        let build_node =
            crate::services::machines::node_for_provider(st, lab_core::ProviderKind::Libvirt)?;
        if !build_node.is_remote() && !seed::xorriso_available() {
            return Err(LabError::backend(
                "xorriso is not installed on the host",
                Some(seed::XORRISO_HINT),
            ));
        }
        let base_entry = o
            .needs
            .first()
            .and_then(|n| self.catalog.os_entry(n))
            .ok_or_else(|| {
                LabError::invalid(format!("{} has no cloud image under `needs`", o.id), None)
            })?;
        let base = self
            .ready(&st.db, &base_entry.id, ImageKind::Golden)
            .await?
            .ok_or_else(|| {
                LabError::invalid(
                    format!(
                        "Building {} needs the {} image, which isn't downloaded yet",
                        o.name, base_entry.name
                    ),
                    Some(&format!(
                        "Download {} first on the Images page.",
                        base_entry.id
                    )),
                )
            })?;
        if st.artifacts.backend() == crate::config::ArtifactBackend::LocalFs {
            st.storage.require_readable(Path::new(&base.image.path))?;
            let expected = self
                .ready(&st.db, &o.id, ImageKind::Golden)
                .await?
                .and_then(|g| g.image.size_bytes)
                .unwrap_or(10 << 30)
                .max(8 << 30);
            st.storage.require_space(
                StorageKind::Data,
                crate::storage::golden_build_need(expected),
                &format!("Building the {} base image", o.name),
            )?;
        }
        let resources = desktop::build_resources(o);
        crate::services::machines::admit_node(st, &build_node, resources.memory_mib, 1, 0, None)
            .await?;
        let guard = self.claim(st, &o.id, Activity::Building)?;
        let id = Uuid::new_v4();
        let rec = ImageRecord {
            image: Image {
                id,
                catalog_id: o.id.clone(),
                kind: ImageKind::Golden,
                name: format!("{} base image", o.name),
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
                baked_packs: Vec::new(),
                required_node_labels,
            },
            source_url: None,
            built_from: Some(base.image.id),
        };
        store::insert_image_with_inputs(&st.db, &rec, &[base.image.id]).await?;
        let build = desktop::CloudBuild {
            entry: o.clone(),
            base,
            golden_id: id,
            node_id: build_node.id.clone(),
            keep_vm_on_failure,
            timeouts: self.timeouts.clone(),
            vm_prefix: self.build_prefix.clone(),
        };
        let st2 = st.clone();
        let job = st
            .jobs
            .submit_with_steps(
                JobKind::BuildGolden,
                None,
                user,
                format!("Waiting to build the {} base image", o.name),
                desktop::steps_plan(),
                move |ctx| async move {
                    let _guard = guard;
                    ctx.time_as(crate::estimates::BUILD, build.entry.id.clone());
                    desktop::run(st2, ctx, build).await
                },
            )
            .await;
        let job = match job {
            Ok(j) => j,
            Err(e) => {
                store::delete_image(&st.db, id).await?;
                return Err(e);
            }
        };
        store::set_image_job(&st.db, id, job.id).await?;
        Ok(job)
    }

    /// Delete an image (ADR-0002 #9: refused while anything depends on it).
    ///
    /// Commits the DB row deletion inside a single transaction (locking the row `FOR UPDATE`,
    /// verifying zero dependents, and checking whether any remaining row still shares the
    /// same local `path` or R2 content-addressed key) BEFORE unlinking local files or
    /// deleting R2 objects.
    pub async fn delete(&self, st: &AppState, id: Uuid) -> LabResult<Image> {
        self.delete_with_store(st, st.artifacts.as_ref(), id).await
    }

    async fn delete_with_store(
        &self,
        st: &AppState,
        artifacts: &dyn crate::artifacts::ArtifactStore,
        id: Uuid,
    ) -> LabResult<Image> {
        let is_r2 = artifacts.backend() == crate::config::ArtifactBackend::R2;
        let deleted = store::delete_image_checked(&st.db, id, |img, path_still_referenced| {
            if !is_r2 && img.managed && !img.path.is_empty() && !path_still_referenced {
                // A file on a drive that's unplugged can't be deleted now; refuse rather than
                // forget it (it would stay on the drive forever).
                st.storage.require_readable(Path::new(&img.path))?;
            }
            Ok(())
        })
        .await?;
        let img = deleted.image;
        if img.managed && !img.path.is_empty() {
            if is_r2 {
                if deleted.r2_still_referenced {
                    tracing::info!(
                        image = %img.id,
                        key = ?deleted.r2_key,
                        "keeping shared R2 image object still referenced by another image"
                    );
                } else if let Some(key) = deleted.r2_key
                    && let Err(e) = artifacts.delete(&key).await
                {
                    tracing::warn!(%key, error = %e, "failed to delete R2 image object");
                }
            } else if deleted.path_still_referenced {
                tracing::info!(
                    image = %img.id,
                    path = %img.path,
                    "keeping shared local image file still referenced by another image"
                );
            } else {
                let p = Path::new(&img.path);
                // Only ever delete inside our own images folder or the library.
                if p.starts_with(self.images_dir())
                    || p.starts_with(st.storage.path(StorageKind::Library))
                {
                    for f in [p.to_path_buf(), PathBuf::from(format!("{}.part", img.path))] {
                        match tokio::fs::remove_file(&f).await {
                            Ok(()) => tracing::info!(file = %f.display(), "deleted image file"),
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                            Err(e) => {
                                tracing::warn!(
                                    file = %f.display(),
                                    error = %e,
                                    "failed to delete image file after DB row removal"
                                );
                            }
                        }
                    }
                } else {
                    tracing::warn!(path = %img.path, "managed image outside the images folder; not deleting the file");
                }
            }
        }
        if !deleted.sha256_still_referenced
            && let Some(sha) = img.sha256.as_deref().filter(|s| !s.is_empty())
        {
            evict_image_from_nodes(st, sha).await;
        }
        Ok(img)
    }

    /// Prepare seed media and guest credentials for cloning `golden`.
    /// When `remote` is true, returns an in-memory `SeedSpec` + logical `ImageRef` for a
    /// Protocol v2 worker without running `xorriso` or writing plaintext seeds to `labd`'s disk.
    async fn prepare_clone(
        &self,
        o: &OsEntry,
        golden: &ImageRecord,
        m: &NewMachine,
        remote: bool,
    ) -> LabResult<Prepared> {
        let windows = o.os == OsFamily::Windows;
        let hostname = seed::guest_hostname(&m.name, m.id, windows);
        let password = seed::generate_password();
        let (volume_label, seed_files): (&'static str, Vec<(&'static str, String)>) =
            match o.install {
                InstallMethod::Autounattend => {
                    let locale = o.windows.as_ref().map_or("en-US", |w| w.locale.as_str());
                    let server = o.windows.as_ref().is_some_and(|w| w.server);
                    let xml = seed::windows_clone_unattend(
                        locale,
                        &hostname,
                        seed::GUEST_USER,
                        &password,
                        server,
                    );
                    (
                        "TLSEED",
                        vec![
                            ("autounattend.xml", xml),
                            (
                                "testlab/specialize.ps1",
                                seed::WIN_CLONE_SPECIALIZE.to_owned(),
                            ),
                        ],
                    )
                }
                // Desktop clones too: the golden image has no identity of its own.
                InstallMethod::CloudInit | InstallMethod::CloudBuild => {
                    let ud = seed::cloud_init_user_data(
                        &hostname,
                        seed::GUEST_USER,
                        &password,
                        &self.ssh_keys,
                    );
                    let md = seed::cloud_init_meta_data(m.id, &hostname);
                    let nc = seed::cloud_init_network_config();
                    (
                        "cidata",
                        vec![("user-data", ud), ("meta-data", md), ("network-config", nc)],
                    )
                }
                InstallMethod::Manual | InstallMethod::Tart => return Err(no_image(&o.id)),
            };

        if remote {
            let seed_spec = lab_node::SeedSpec {
                volume_label: volume_label.into(),
                files: seed_files
                    .into_iter()
                    .map(|(path, content)| (path.into(), content.into_bytes()))
                    .collect(),
            };
            return Ok(Prepared {
                media: ResolvedMedia {
                    base_image: Some(golden.image.path.clone()),
                    install_media: vec![],
                },
                remote_base_image: Some(golden::image_ref_for_record(golden)),
                remote_install_media: vec![],
                attached_media: vec![],
                seed_spec: Some(seed_spec),
                guest: Some(GuestRecord {
                    machine_id: m.id,
                    image_id: Some(golden.image.id),
                    hostname,
                    username: seed::GUEST_USER.into(),
                    password,
                    seed_path: None,
                }),
                raw_boot: false,
                base_image_id: Some(golden.image.id),
            });
        }

        let seed_path = self.seeds_dir().join(format!("{}.iso", m.backend_ref));
        seed::write_iso(&seed_path, volume_label, &seed_files).await?;
        let seed_path_str = seed_path.to_string_lossy().into_owned();
        Ok(Prepared {
            media: ResolvedMedia {
                base_image: Some(golden.image.path.clone()),
                install_media: vec![seed_path_str.clone()],
            },
            remote_base_image: None,
            remote_install_media: vec![],
            attached_media: vec![],
            seed_spec: None,
            guest: Some(GuestRecord {
                machine_id: m.id,
                image_id: Some(golden.image.id),
                hostname,
                username: seed::GUEST_USER.into(),
                password,
                seed_path: Some(seed_path_str),
            }),
            raw_boot: false,
            base_image_id: Some(golden.image.id),
        })
    }

    /// Prepare a blank-disk ISO boot (with optional `virtio-win` driver ISO).
    async fn prepare_iso_boot(
        &self,
        db: &Db,
        iso_id: Uuid,
        m: &NewMachine,
        remote: bool,
    ) -> LabResult<Prepared> {
        let iso = self.check_iso(db, iso_id).await?;
        let mut install_media = vec![iso.image.path.clone()];
        let mut remote_install_media = if remote {
            vec![golden::image_ref_for_record(&iso)]
        } else {
            vec![]
        };
        let mut attached_media = vec![(iso.image.id, Some(1))];

        if let Some(vw_id) = m.virtio_win_image {
            let vw = self.check_iso(db, vw_id).await?;
            install_media.push(vw.image.path.clone());
            if remote {
                remote_install_media.push(golden::image_ref_for_record(&vw));
            }
            attached_media.push((vw.image.id, None));
        }

        Ok(Prepared {
            media: ResolvedMedia {
                base_image: None,
                install_media,
            },
            remote_base_image: None,
            remote_install_media,
            attached_media,
            seed_spec: None,
            guest: None,
            raw_boot: true,
            base_image_id: None,
        })
    }

    /// Prepare a NoCloud Linux cloud-init clone for a generalized custom-ISO Linux base image
    /// whose `catalog_id` is `"custom"` (not backed by a `catalog.toml` entry).
    async fn prepare_custom_linux_cloud_init(
        &self,
        golden: &ImageRecord,
        m: &NewMachine,
        remote: bool,
    ) -> LabResult<Prepared> {
        let hostname = seed::guest_hostname(&m.name, m.id, false);
        let password = seed::generate_password();
        let ud = seed::cloud_init_user_data(&hostname, seed::GUEST_USER, &password, &self.ssh_keys);
        let md = seed::cloud_init_meta_data(m.id, &hostname);
        let nc = seed::cloud_init_network_config();
        let seed_files = vec![("user-data", ud), ("meta-data", md), ("network-config", nc)];
        if remote {
            let seed_spec = lab_node::SeedSpec {
                volume_label: "cidata".into(),
                files: seed_files
                    .into_iter()
                    .map(|(path, content)| (path.into(), content.into_bytes()))
                    .collect(),
            };
            return Ok(Prepared {
                media: ResolvedMedia {
                    base_image: Some(golden.image.path.clone()),
                    install_media: vec![],
                },
                remote_base_image: Some(golden::image_ref_for_record(golden)),
                remote_install_media: vec![],
                attached_media: vec![],
                seed_spec: Some(seed_spec),
                guest: Some(GuestRecord {
                    machine_id: m.id,
                    image_id: Some(golden.image.id),
                    hostname,
                    username: seed::GUEST_USER.into(),
                    password,
                    seed_path: None,
                }),
                raw_boot: false,
                base_image_id: Some(golden.image.id),
            });
        }
        let seed_path = self.seeds_dir().join(format!("{}.iso", m.backend_ref));
        seed::write_iso(&seed_path, "cidata", &seed_files).await?;
        let seed_path_str = seed_path.to_string_lossy().into_owned();
        Ok(Prepared {
            media: ResolvedMedia {
                base_image: Some(golden.image.path.clone()),
                install_media: vec![seed_path_str.clone()],
            },
            remote_base_image: None,
            remote_install_media: vec![],
            attached_media: vec![],
            seed_spec: None,
            guest: Some(GuestRecord {
                machine_id: m.id,
                image_id: Some(golden.image.id),
                hostname,
                username: seed::GUEST_USER.into(),
                password,
                seed_path: Some(seed_path_str),
            }),
            raw_boot: false,
            base_image_id: Some(golden.image.id),
        })
    }

    async fn prepare_inner(&self, db: &Db, m: &NewMachine, remote: bool) -> LabResult<Prepared> {
        if let Some(iso_id) = m.iso_image {
            return self.prepare_iso_boot(db, iso_id, m, remote).await;
        }
        if let Some(id) = m.base_image {
            let golden = self.check_custom(db, &m.os, &m.os_variant, id).await?;
            let custom = golden.image.custom.as_ref().expect("custom");
            if custom.boot_mode == BaseImageBootMode::Raw {
                return Ok(Prepared {
                    media: ResolvedMedia {
                        base_image: Some(golden.image.path.clone()),
                        install_media: vec![],
                    },
                    remote_base_image: remote.then(|| golden::image_ref_for_record(&golden)),
                    remote_install_media: vec![],
                    attached_media: vec![],
                    seed_spec: None,
                    guest: None,
                    raw_boot: true,
                    base_image_id: Some(golden.image.id),
                });
            }
            if let Some(o) = self.catalog.os_entry(&golden.image.catalog_id).cloned() {
                return self.prepare_clone(&o, &golden, m, remote).await;
            }
            if custom.os == OsFamily::Linux {
                return self
                    .prepare_custom_linux_cloud_init(&golden, m, remote)
                    .await;
            }
            return Err(no_image(&m.os_variant));
        }
        let o = self
            .resolve_os_entry(db, &m.os, &m.os_variant)
            .await?
            .clone();
        if o.install == InstallMethod::Tart {
            return Self::prepare_tart(&o, m);
        }
        let golden = self
            .ready(db, &o.id, ImageKind::Golden)
            .await?
            .ok_or_else(|| no_image(&m.os_variant))?;
        self.prepare_clone(&o, &golden, m, remote).await
    }

    fn prepare_tart(o: &OsEntry, m: &NewMachine) -> LabResult<Prepared> {
        let oci = o
            .source
            .oci
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| no_image(&o.id))?;
        let hostname = seed::guest_hostname(&m.name, m.id, false);
        Ok(Prepared {
            media: ResolvedMedia {
                base_image: Some(oci.to_owned()),
                install_media: vec![],
            },
            remote_base_image: Some(lab_node::ImageRef::Oci {
                reference: oci.to_owned(),
            }),
            remote_install_media: vec![],
            attached_media: vec![],
            seed_spec: None,
            guest: Some(GuestRecord {
                machine_id: m.id,
                image_id: None,
                hostname,
                username: "admin".into(),
                password: "admin".into(),
                seed_path: None,
            }),
            raw_boot: false,
            base_image_id: None,
        })
    }

    async fn resolve_os_entry(
        &self,
        db: &Db,
        os: &OsFamily,
        os_variant: &str,
    ) -> LabResult<&OsEntry> {
        let o = self.catalog.os_entry(os_variant).ok_or_else(|| {
            LabError::invalid(
                format!("\"{os_variant}\" isn't in the OS catalog"),
                Some("Pick an operating system from the list."),
            )
        })?;
        if o.os != *os {
            return Err(LabError::invalid(
                format!("\"{os_variant}\" is a {:?} image, not {:?}", o.os, os),
                Some("Pick an operating system from the list."),
            ));
        }
        if let Some(reason) = self.unavailable_reason(db, o).await? {
            return Err(LabError::invalid(
                format!("{} isn't available right now", o.name),
                Some(&reason),
            ));
        }
        Ok(o)
    }
}

#[async_trait]
impl ImageCatalog for ImageLibrary {
    async fn check(&self, db: &Db, os: &OsFamily, os_variant: &str) -> LabResult<()> {
        let o = self.resolve_os_entry(db, os, os_variant).await?;
        if o.install == InstallMethod::Tart {
            if o.source.oci.as_deref().is_none_or(|s| s.trim().is_empty()) {
                return Err(no_image(os_variant));
            }
            return Ok(());
        }
        self.ready(db, &o.id, ImageKind::Golden)
            .await?
            .ok_or_else(|| no_image(os_variant))?;
        Ok(())
    }

    async fn prepare(&self, db: &Db, m: &NewMachine) -> LabResult<Prepared> {
        self.prepare_inner(db, m, false).await
    }

    async fn prepare_remote(&self, db: &Db, m: &NewMachine) -> LabResult<Prepared> {
        self.prepare_inner(db, m, true).await
    }

    async fn release(&self, guest: Option<&GuestRecord>) {
        if let Some(p) = guest.and_then(|g| g.seed_path.as_deref()) {
            let p = Path::new(p);
            if p.starts_with(self.seeds_dir()) {
                let _ = tokio::fs::remove_file(p).await;
            }
        }
    }

    async fn catalog(&self, db: &Db) -> LabResult<CatalogResponse> {
        let mut os = Vec::new();
        for o in &self.catalog.os {
            let reason = self.unavailable_reason(db, o).await?;
            os.push(catalog_os(o, reason));
        }
        Ok(CatalogResponse {
            os,
            presets: presets(),
            media: catalog_media(&self.catalog),
        })
    }

    fn library(&self) -> Option<&ImageLibrary> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::{ArtifactDownload, ArtifactMeta, ArtifactStore};
    use crate::config::ArtifactBackend;
    use crate::db::UploadTargetKind;
    use lab_core::CompletedPart;
    use std::time::Duration;

    #[derive(Default)]
    struct MockR2Store {
        deleted_keys: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl ArtifactStore for MockR2Store {
        fn backend(&self) -> ArtifactBackend {
            ArtifactBackend::R2
        }
        fn storage_origin(&self) -> Option<String> {
            Some("https://r2.example.test".to_owned())
        }
        async fn head(&self, _key: &str) -> LabResult<Option<ArtifactMeta>> {
            Ok(None)
        }
        async fn delete(&self, key: &str) -> LabResult<()> {
            crate::lock_unpoison(&self.deleted_keys).push(key.to_owned());
            Ok(())
        }
        async fn copy(&self, _from: &str, _to: &str) -> LabResult<()> {
            Ok(())
        }
        async fn list(&self, _prefix: &str) -> LabResult<Vec<ArtifactMeta>> {
            Ok(vec![])
        }
        async fn download_action(&self, _key: &str) -> LabResult<ArtifactDownload> {
            Err(LabError::unsupported("mock"))
        }
        async fn put_local_file(&self, _key: &str, _src: &Path) -> LabResult<u64> {
            Ok(0)
        }
        async fn get_to_local_file(&self, _key: &str, _dest: &Path) -> LabResult<u64> {
            Ok(0)
        }
        async fn get_stream(
            &self,
            _key: &str,
        ) -> LabResult<Option<(u64, crate::artifacts::ArtifactByteStream)>> {
            Ok(None)
        }
        async fn create_multipart(&self, _key: &str) -> LabResult<String> {
            Err(LabError::unsupported("mock"))
        }
        async fn presign_upload_part(
            &self,
            _key: &str,
            _upload_id: &str,
            _part_number: u32,
            _expires_in: Duration,
        ) -> LabResult<String> {
            Err(LabError::unsupported("mock"))
        }
        async fn complete_multipart(
            &self,
            _key: &str,
            _upload_id: &str,
            _parts: &[CompletedPart],
            _expected_size: u64,
        ) -> LabResult<u64> {
            Err(LabError::unsupported("mock"))
        }
        async fn abort_multipart(&self, _key: &str, _upload_id: &str) -> LabResult<()> {
            Ok(())
        }
        fn local_path(&self, _key: &str) -> Option<PathBuf> {
            None
        }
        fn staging_dir(&self, _target_kind: UploadTargetKind) -> LabResult<PathBuf> {
            Err(LabError::unsupported("mock"))
        }
        async fn promote_staging(
            &self,
            _staging_path: &Path,
            _key: &str,
            _read_only: bool,
        ) -> LabResult<PathBuf> {
            Err(LabError::unsupported("mock"))
        }
    }

    fn ready_golden(id: Uuid, name: &str, path: String, sha256: &str) -> ImageRecord {
        ImageRecord {
            image: Image {
                id,
                catalog_id: "ubuntu-24.04".to_owned(),
                kind: ImageKind::Golden,
                name: name.to_owned(),
                path,
                state: ImageState::Ready,
                size_bytes: Some(128),
                sha256: Some(sha256.to_owned()),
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
        }
    }

    #[tokio::test]
    async fn delete_preserves_shared_backing_file_and_r2_object_until_last_reference() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().to_owned();
        let lib = Arc::new(ImageLibrary::new(Catalog::embedded().clone(), data.clone()));
        let data_for_cfg = data.clone();
        let app = crate::test_support::test_app_custom(lib.clone(), move |c| {
            c.data_dir = data_for_cfg;
        })
        .await;
        let fs = Arc::new(crate::storage::fs::FakeFs::default());
        fs.mount("/", 1, "/dev/test", "8:1", 2 << 40, 1 << 40);
        fs.dir(&data.to_string_lossy());
        app.state.storage.replace_fs(fs);

        let sha = "a".repeat(64);

        // 1. LocalFS mode: two rows sharing the same local path.
        let shared_file = lib.images_dir().join("golden").join("shared.qcow2");
        std::fs::create_dir_all(shared_file.parent().unwrap()).unwrap();
        std::fs::write(&shared_file, b"golden-bytes").unwrap();
        let local_a = Uuid::new_v4();
        let local_b = Uuid::new_v4();
        store::insert_image(
            &app.state.db,
            &ready_golden(
                local_a,
                "Local Copy A",
                shared_file.to_string_lossy().into_owned(),
                &sha,
            ),
        )
        .await
        .unwrap();
        store::insert_image(
            &app.state.db,
            &ready_golden(
                local_b,
                "Local Copy B",
                shared_file.to_string_lossy().into_owned(),
                &sha,
            ),
        )
        .await
        .unwrap();

        lib.delete(&app.state, local_a).await.unwrap();
        assert!(
            store::get_image(&app.state.db, local_a)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            shared_file.exists(),
            "shared local file must be preserved while second row still references it"
        );

        lib.delete(&app.state, local_b).await.unwrap();
        assert!(
            !shared_file.exists(),
            "local file must be deleted once the final referencing row is deleted"
        );

        // 2. R2 mode: two rows sharing the same content-addressed (kind, sha256) / key.
        let r2_mock = MockR2Store::default();
        let r2_key = crate::artifacts::golden_key(&sha).unwrap();
        let r2_a = Uuid::new_v4();
        let r2_b = Uuid::new_v4();
        store::insert_image(
            &app.state.db,
            &ready_golden(r2_a, "R2 Copy A", r2_key.clone(), &sha),
        )
        .await
        .unwrap();
        // Second row references the same SHA-256 (even if stored with a different path string).
        store::insert_image(
            &app.state.db,
            &ready_golden(r2_b, "R2 Copy B", "/legacy/path.qcow2".to_owned(), &sha),
        )
        .await
        .unwrap();

        lib.delete_with_store(&app.state, &r2_mock, r2_a)
            .await
            .unwrap();
        assert!(
            crate::lock_unpoison(&r2_mock.deleted_keys).is_empty(),
            "shared R2 object must NOT be deleted while another row shares its (kind, sha256)"
        );

        lib.delete_with_store(&app.state, &r2_mock, r2_b)
            .await
            .unwrap();
        assert_eq!(
            crate::lock_unpoison(&r2_mock.deleted_keys).as_slice(),
            &[r2_key],
            "R2 object must be deleted once the final referencing row is deleted"
        );
    }

    #[tokio::test]
    async fn delete_image_evicts_unreferenced_sha_from_connected_nodes_non_fatally() {
        use std::pin::Pin;
        use std::task::{Context, Poll};

        use futures_util::{Sink, Stream};
        use lab_core::{NodeCapacity, ProviderKind};
        use lab_node::{
            NodeCapabilities, NodeMessage, NodeRpcOp, NodeRpcResult, NodeSession,
            NodeSessionConfig, PROTOCOL_VERSION, RpcError, WsFrame,
        };
        use tokio::sync::mpsc;
        use tokio_util::sync::CancellationToken;

        struct ChannelWs {
            rx: mpsc::UnboundedReceiver<WsFrame>,
            tx: mpsc::UnboundedSender<WsFrame>,
        }

        impl Stream for ChannelWs {
            type Item = Result<WsFrame, &'static str>;
            fn poll_next(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<Option<Self::Item>> {
                self.rx.poll_recv(cx).map(|opt| opt.map(Ok))
            }
        }

        impl Sink<WsFrame> for ChannelWs {
            type Error = &'static str;
            fn poll_ready(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }
            fn start_send(self: Pin<&mut Self>, item: WsFrame) -> Result<(), Self::Error> {
                self.tx.send(item).map_err(|_| "closed")
            }
            fn poll_flush(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }
            fn poll_close(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }
        }

        async fn spawn_remote_node(
            id: &str,
            cached: Vec<String>,
            reply_ok: bool,
            shutdown: CancellationToken,
        ) -> (
            Arc<crate::providers::NodeHandle>,
            Arc<std::sync::Mutex<Vec<String>>>,
        ) {
            let (srv_tx, mut cli_rx) = mpsc::unbounded_channel::<WsFrame>();
            let (cli_tx, srv_rx) = mpsc::unbounded_channel::<WsFrame>();
            let session = Arc::new(NodeSession::new(NodeSessionConfig::new(
                id,
                id,
                "inst-test",
            )));
            let sess_clone = Arc::clone(&session);
            let sd = shutdown.clone();
            tokio::spawn(async move {
                let _ = sess_clone
                    .accept_session(
                        ChannelWs {
                            rx: srv_rx,
                            tx: srv_tx,
                        },
                        sd,
                    )
                    .await;
            });

            // Send Protocol v2 Hello so NodeSession transitions Online with cached_images.
            let hello = NodeMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                node_id: id.into(),
                node_name: id.into(),
                node_version: "0.1.0-test".into(),
                provider: ProviderKind::Libvirt,
                arch: "x86_64".into(),
                supported_os: vec![OsFamily::Linux],
                capabilities: NodeCapabilities::default(),
                capacity: NodeCapacity {
                    hostname: id.into(),
                    memory_total_mib: 16384,
                    memory_available_mib: 8192,
                    memory_reserved_mib: 2048,
                    disk_total_gib: 500,
                    disk_free_gib: 200,
                    cpu_threads: 8,
                    max_vms: 4,
                    running_vms: 0,
                    cached_images: cached,
                    ..NodeCapacity::default()
                },
                target_triple: None,
                boot_id: None,
                min_protocol_version: None,
                max_protocol_version: None,
                update_report: None,
            };
            cli_tx
                .send(WsFrame::Text(serde_json::to_string(&hello).unwrap()))
                .unwrap();

            // Wait for Welcome frame from controller.
            let welcome_frame = cli_rx.recv().await.expect("welcome");
            assert!(matches!(welcome_frame, WsFrame::Text(_)));

            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen_clone = Arc::clone(&seen);
            tokio::spawn(async move {
                while let Some(frame) = cli_rx.recv().await {
                    let WsFrame::Text(txt) = frame else { continue };
                    let Ok(NodeMessage::RpcRequest { id, op, .. }) = serde_json::from_str(&txt)
                    else {
                        continue;
                    };
                    if let NodeRpcOp::EvictImage { sha256 } = op {
                        crate::lock_unpoison(&seen_clone).push(sha256);
                        let resp = NodeMessage::RpcResponse {
                            id,
                            result: if reply_ok {
                                Ok(NodeRpcResult::Bool(true))
                            } else {
                                Err(RpcError::unsupported("old worker", None))
                            },
                        };
                        let _ = cli_tx.send(WsFrame::Text(serde_json::to_string(&resp).unwrap()));
                    }
                }
            });

            let rec = crate::db::NodeRecord {
                id: id.into(),
                name: id.into(),
                provider: ProviderKind::Libvirt,
                arch: "x86_64".into(),
                target_triple: String::new(),
                token_prefix: "p".into(),
                token_hash: "h".into(),
                draining: false,
                schedulable: true,
                memory_reserve_mib: 0,
                max_vms: None,
                labels: vec![],
                capabilities: NodeCapabilities::default(),
                version: Some("0.1.0-test".into()),
                update_policy: lab_core::NodeUpdateOverride::Inherit,
                update_hold_reason: None,
                last_update_at: None,
                last_update_error: None,
                last_seen_at: None,
                created_at: time::OffsetDateTime::now_utc(),
            };
            (
                Arc::new(crate::providers::NodeHandle::remote_v2(&rec, session, 30)),
                seen,
            )
        }

        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().to_path_buf();
        let lib = Arc::new(ImageLibrary::new(Catalog::embedded().clone(), data.clone()));
        let data_for_cfg = data.clone();
        let app = crate::test_support::test_app_custom(lib.clone(), move |c| {
            c.data_dir = data_for_cfg;
        })
        .await;
        let fs = Arc::new(crate::storage::fs::FakeFs::default());
        fs.mount("/", 1, "/dev/test", "8:1", 2 << 40, 1 << 40);
        fs.dir(&data.to_string_lossy());
        app.state.storage.replace_fs(fs);

        let sha = "e".repeat(64);
        let other_sha = "f".repeat(64);
        let shutdown = CancellationToken::new();

        let (node_ok, seen_ok) = spawn_remote_node(
            "node-ok",
            vec![sha.clone(), other_sha.clone()],
            true,
            shutdown.clone(),
        )
        .await;
        let (node_old, seen_old) =
            spawn_remote_node("node-old", vec![sha.clone()], false, shutdown.clone()).await;
        app.state.nodes.register(node_ok.clone());
        app.state.nodes.register(node_old.clone());

        let img_a = Uuid::new_v4();
        let img_b = Uuid::new_v4();
        let p_a = lib.images_dir().join("golden").join("a.qcow2");
        let p_b = lib.images_dir().join("golden").join("b.qcow2");
        std::fs::create_dir_all(p_a.parent().unwrap()).unwrap();
        std::fs::write(&p_a, b"bytes").unwrap();
        std::fs::write(&p_b, b"bytes").unwrap();

        store::insert_image(
            &app.state.db,
            &ready_golden(img_a, "Copy A", p_a.to_string_lossy().into_owned(), &sha),
        )
        .await
        .unwrap();
        store::insert_image(
            &app.state.db,
            &ready_golden(img_b, "Copy B", p_b.to_string_lossy().into_owned(), &sha),
        )
        .await
        .unwrap();

        // Deleting first of two rows sharing `sha` must NOT evict from nodes.
        lib.delete(&app.state, img_a).await.unwrap();
        assert!(crate::lock_unpoison(&seen_ok).is_empty());
        assert_eq!(
            node_ok.capacity().unwrap().cached_images,
            vec![sha.clone(), other_sha.clone()]
        );

        // Deleting final row referencing `sha` triggers eviction on all online remote nodes,
        // immediately removes `sha` from `node_ok.capacity().cached_images`, and ignores the
        // older worker's unsupported error non-fatally.
        lib.delete(&app.state, img_b).await.unwrap();
        assert_eq!(
            crate::lock_unpoison(&seen_ok).as_slice(),
            std::slice::from_ref(&sha)
        );
        assert_eq!(
            crate::lock_unpoison(&seen_old).as_slice(),
            std::slice::from_ref(&sha)
        );
        assert_eq!(node_ok.capacity().unwrap().cached_images, vec![other_sha]);
        assert_eq!(node_old.capacity().unwrap().cached_images, vec![sha]);

        shutdown.cancel();
    }
}
