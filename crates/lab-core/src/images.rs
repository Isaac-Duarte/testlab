//! OS catalog definitions, image library records, duration [`Estimate`]s, and guest logins.
//!
//! Catalog entries describe which operating systems can be provisioned on this host, how their
//! base disks are prepared ([`ImageSetup`]), and observed vs. default operation durations.

use time::OffsetDateTime;
use uuid::Uuid;

use crate::{Job, OsFamily, Resources, SizePreset};

api_type! {
    /// `GET /api/catalog`: what can be created right now, and the size presets.
    pub struct CatalogResponse {
        pub os: Vec<CatalogOs>,
        /// One entry per (preset, OS family): Windows gets more memory and disk.
        pub presets: Vec<CatalogPreset>,
        /// Supporting discs that builds need (e.g. virtio-win drivers), for the Images screen.
        #[serde(default)]
        pub media: Vec<CatalogMedia>,
    }

    /// How a catalog entry's base image (the disk machines are cloned from) is made.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum ImageSetup {
        /// Testlab downloads a ready-made cloud image, checks it, and that is the base image.
        Download,
        /// An unattended install from an installer ISO (which an admin adds) builds it.
        Build,
        /// Not automated yet.
        #[default]
        Manual,
    }

    /// Where an [`Estimate`] comes from.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum EstimateSource {
        /// The median of the last successful runs on this host.
        History,
        /// The catalog's typical figure: no runs on this host yet. A busy host takes longer.
        #[default]
        Catalog,
    }

    /// How long an operation usually takes on this host.
    #[derive(Default)]
    pub struct Estimate {
        pub seconds: u64,
        pub source: EstimateSource,
        /// Successful runs the estimate is the median of (0 for `catalog`).
        pub runs: u32,
    }

    /// A supporting disc in the catalog (`CatalogResponse::media`).
    pub struct CatalogMedia {
        pub id: String,
        pub name: String,
        pub description: String,
        /// Testlab can download it itself (otherwise an admin registers a copy on the host).
        pub downloadable: bool,
    }

    /// One operating system offered in the "New machine" wizard.
    pub struct CatalogOs {
        /// Catalog id, sent as `os_variant` (e.g. "win11-24h2").
        pub id: String,
        pub os: OsFamily,
        /// Display name, e.g. "Windows 11".
        pub name: String,
        /// What it's good for (one line).
        pub description: String,
        /// Can a machine be created from it right now?
        pub available: bool,
        /// Why not, in plain English (set when `available` is false).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub reason: Option<String>,
        /// Rough minutes from "Create" to a usable machine.
        pub minutes: u32,
        /// Edition or flavour, e.g. "Pro", "LTS cloud image" (may be empty).
        #[serde(default)]
        pub variant: String,
        /// How its base image is made (what an admin does on the Images screen).
        #[serde(default)]
        pub setup: ImageSetup,
        /// For `build`: catalog/media ids of the other discs the build needs.
        #[serde(default)]
        pub needs: Vec<String>,
        /// Testlab can download its installer/image itself. False for e.g. Windows, whose
        /// ISO an admin downloads from Microsoft and registers.
        #[serde(default)]
        pub downloadable: bool,
        /// Where an admin gets the installer by hand (a web page), when there is one.
        #[serde(default)]
        pub source_page: Option<String>,
        /// Rough minutes to build its base image (`build` entries).
        #[serde(default)]
        pub build_minutes: Option<u32>,
        /// Minimum machine resources labd accepts for this OS (`min` in `catalog.toml`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub min: Option<Resources>,
        /// `build` only: catalog id of the downloaded cloud image the base image is built on
        /// instead of an installer ISO (e.g. Ubuntu Desktop built on Ubuntu Server).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub build_from: Option<String>,
        /// Estimated time from "Create" to a usable machine on this host (`minutes` until it
        /// has run history).
        #[serde(default)]
        pub ready: Estimate,
        /// Estimated time to build or download this entry's base image (`build_minutes` until
        /// it has run history; `None` when it cannot be built or downloaded here).
        #[serde(default)]
        pub build: Option<Estimate>,
        /// Estimated time to take a snapshot of one of its machines.
        #[serde(default)]
        pub snapshot: Estimate,
        /// Estimated time to make a custom base image from one of its machines (Windows only).
        #[serde(default)]
        pub make_image: Option<Estimate>,
    }

    pub struct CatalogPreset {
        pub id: SizePreset,
        pub os: OsFamily,
        pub vcpus: u32,
        pub memory_mib: u64,
        pub disk_gib: u64,
    }

    /// What an image file is for.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum ImageKind {
        /// An installer or driver disc (Windows ISO, virtio-win).
        Iso,
        /// A ready-to-clone base disk (built from an ISO, or a verified cloud image).
        Golden,
    }

    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum ImageState {
        /// Being downloaded, checked or built (see `job_id`).
        Pending,
        Ready,
        /// The download/check/build failed (see `error`); delete it and try again.
        Failed,
    }

    /// One file in the image library (`GET /api/images`).
    pub struct Image {
        pub id: Uuid,
        /// The catalog entry it belongs to, e.g. "win11-24h2", "virtio-win".
        pub catalog_id: String,
        pub kind: ImageKind,
        pub name: String,
        /// Host path of the file.
        pub path: String,
        pub state: ImageState,
        pub size_bytes: Option<u64>,
        /// Hex SHA-256 of the file once checked.
        pub sha256: Option<String>,
        /// True when Testlab owns the file (downloaded or built into its images folder) and
        /// deletes it with the image. False for a registered host file, which is never touched.
        pub managed: bool,
        /// Machines (for a golden image) or golden images (for an ISO) that depend on it.
        pub used_by: u32,
        /// Their names (machines by name, golden images by name), sorted.
        #[serde(default)]
        pub used_by_names: Vec<String>,
        /// The download/check/build job, while pending or if it failed.
        pub job_id: Option<Uuid>,
        pub error: Option<String>,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        /// Present for a custom base image made from a machine; absent for catalog images and ISOs.
        /// Its `catalog_id` is the catalog OS it is based on (or `"custom"` for ISO-booted VMs),
        /// and `kind` is `golden`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub custom: Option<CustomImageInfo>,
        /// Present for a custom ISO uploaded or registered outside the built-in OS catalog;
        /// absent for catalog ISOs and golden base images. Its `catalog_id` is `"custom"` and
        /// `kind` is `iso`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub custom_iso: Option<CustomIsoInfo>,
        /// Software packs baked into this image during `MakeImage` (empty for catalog images).
        #[serde(default)]
        pub baked_packs: Vec<crate::BakedPackInfo>,
        /// Compute node placement labels required when creating machines from this image.
        #[serde(default)]
        pub required_node_labels: Vec<String>,
    }

    /// Extra metadata carried by a custom installer or utility ISO (`Image::custom_iso`).
    #[derive(Eq)]
    pub struct CustomIsoInfo {
        pub description: String,
        pub os: OsFamily,
        pub created_by: Uuid,
        pub created_by_login: String,
    }

    /// How clones of a custom base image boot (`CustomImageInfo::boot_mode`).
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum BaseImageBootMode {
        /// Generalized via Sysprep (Windows) or cloud-init (Linux): clones receive a Testlab
        /// seed ISO with a unique hostname and generated local account.
        #[default]
        Generalized,
        /// Flattened directly without Sysprep or cloud-init (e.g. from a custom ISO install):
        /// clones boot the disk directly with no seed ISO or generated guest login.
        Raw,
    }

    /// How `POST /api/machines/{id}/make-image` prepares the machine before flattening its disk.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum MakeImageMode {
        /// Pick automatically: `generalize` for catalog/generalized Windows & Linux machines,
        /// `raw` for ISO-booted or raw-base machines.
        #[default]
        Auto,
        /// Run OS generalization (Windows Sysprep or Linux `cloud-init clean`) under a safety
        /// snapshot before flattening.
        Generalize,
        /// Flatten the disk as-is without Sysprep or cloud-init (works for any Windows or Linux
        /// machine, including custom-ISO installs).
        Raw,
    }

    /// Extra metadata carried by a custom base [`Image`] made from a machine.
    pub struct CustomImageInfo {
        pub description: String,
        pub os: OsFamily,
        pub created_by: Uuid,
        pub created_by_login: String,
        /// The machine it was made from (it may have been deleted since).
        pub source_machine_id: Uuid,
        pub source_machine_name: String,
        /// That machine's disk size: machines made from the image get at least this much.
        pub disk_gib: u64,
        /// How clones of this image boot (`generalized` vs `raw`).
        #[serde(default)]
        pub boot_mode: BaseImageBootMode,
        /// KVM hardware configuration inherited by clones (disk bus, Secure Boot, TPM).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub hardware: Option<crate::MachineHardwareConfig>,
    }

    /// `POST /api/machines/{id}/make-image` (the machine's owner or an admin): save a copy of a
    /// Windows or Linux machine as a reusable custom base image.
    pub struct MakeImageRequest {
        /// Unique among custom base images (1-64 characters).
        pub name: String,
        #[serde(default)]
        pub description: String,
        /// Preparation mode (`auto`, `generalize`, or `raw`). Defaults to `auto`.
        #[serde(default)]
        #[ts(as = "Option<MakeImageMode>", optional)]
        pub mode: MakeImageMode,
        /// Optional compute node placement labels required by machines cloned from this image.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<String>>", optional)]
        pub required_node_labels: Vec<String>,
    }

    /// 202 response of `POST /api/machines/{id}/make-image`.
    pub struct MakeImageResponse {
        /// The new image (state `pending` until the job finishes).
        pub image: Image,
        pub job: Job,
    }

    /// `PATCH /api/images/{id}` (a custom image or custom ISO's creator or an admin); omitted = unchanged.
    #[derive(Default)]
    pub struct UpdateImageRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub description: Option<String>,
        /// Target OS family (`linux` or `windows`); valid for custom ISOs only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub os: Option<OsFamily>,
        /// Replace required compute node placement labels for this image.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub required_node_labels: Option<Vec<String>>,
    }

    /// `POST /api/images/download` (admins): download a catalog entry's file.
    pub struct DownloadImageRequest {
        pub catalog_id: String,
    }

    /// `POST /api/images/register` (admins): use a file already on the host (never moved
    /// or modified), e.g. a Windows ISO or custom ISO you downloaded yourself.
    pub struct RegisterImageRequest {
        /// Catalog entry id (e.g. `"win11-24h2"`). Omit to register a custom ISO.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub catalog_id: Option<String>,
        /// Absolute path on the host.
        pub path: String,
        /// Display name (required when `catalog_id` is omitted; 1-64 characters).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub name: Option<String>,
        /// OS family (`linux` or `windows`; required when `catalog_id` is omitted).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub os: Option<OsFamily>,
        /// Optional description for a custom ISO (max 500 characters).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub description: Option<String>,
        /// Optional compute node placement labels required by machines using this image.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<String>>", optional)]
        pub required_node_labels: Vec<String>,
    }

    /// `POST /api/images/build` (admins): build the golden image for a catalog entry.
    pub struct BuildImageRequest {
        pub catalog_id: String,
        /// Debugging: leave the build VM (stopped) if the build fails, instead of deleting it.
        #[serde(default)]
        pub keep_vm_on_failure: bool,
        /// Optional compute node placement labels required for the build and resulting image.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<String>>", optional)]
        pub required_node_labels: Vec<String>,
    }
}

api_type_no_debug! {
    /// `GET /api/machines/{id}/login` (owner and admins): the guest's local account.
    pub struct MachineLogin {
        pub username: String,
        pub password: String,
        /// Guest host name (Windows computer name / Linux hostname).
        pub hostname: String,
    }
}

impl std::fmt::Debug for MachineLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MachineLogin")
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field("hostname", &self.hostname)
            .finish()
    }
}
