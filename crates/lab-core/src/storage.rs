//! Storage locations, machine archives, and golden-image backups.
//!
//! Testlab separates fast VM disks ([`StorageKind::Data`]), install media
//! ([`StorageKind::Library`]), and long-term exports ([`StorageKind::Archive`]) so slower or
//! removable drives can hold media and archives without slowing down running VMs.

use time::OffsetDateTime;
use uuid::Uuid;

api_type! {
    /// The three places Testlab keeps files (see docs/storage.md).
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum StorageKind {
        /// Machine disks, golden images, seed discs, the database. Must be fast (NVMe/SSD).
        Data,
        /// ISOs and downloaded installers. Can be a slower or removable drive.
        Library,
        /// Machine archives and golden-image backups. Can be a slower or removable drive.
        Archive,
    }

    /// One storage location, as `GET /api/host/capacity` reports it.
    pub struct StorageLocation {
        pub kind: StorageKind,
        /// The configured folder.
        pub path: String,
        /// Usable right now (mounted if it must be, and writable by labd).
        pub available: bool,
        /// Why it isn't available, in plain words (None when it is).
        pub reason: Option<String>,
        /// What to do about it (None when it's available).
        pub hint: Option<String>,
        /// Size of the filesystem it's on (None when unavailable).
        pub total_bytes: Option<u64>,
        /// Space labd may still use there (None when unavailable).
        pub free_bytes: Option<u64>,
        /// The mount point it must be on (`*_mount` in labd.toml), if any.
        pub required_mount: Option<String>,
        /// The filesystem's mount point, when known.
        pub mount_point: Option<String>,
        /// The block device, e.g. "nvme0n1p2" or "sdb1", when known.
        pub device: Option<String>,
        /// Whether the backing disk is rotational (from `/sys/block/<dev>/queue/rotational`),
        /// when known.
        pub rotational: Option<bool>,
        /// Attached over USB, when known.
        pub usb: Option<bool>,
        /// Other kinds on the very same folder (defaults share `data_dir`'s disk).
        pub same_disk_as: Vec<StorageKind>,
    }

    /// Where an archived machine's copy is (`Machine::archive`).
    pub struct MachineArchive {
        /// Folder with the flattened disk(s) and `manifest.json`.
        pub path: String,
        /// Space the archive takes.
        pub size_bytes: u64,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub archived_at: OffsetDateTime,
        /// Names of the snapshots it had. Archives keep the machine as it was when archived;
        /// snapshots aren't kept.
        pub snapshots: Vec<String>,
    }

    /// `POST /api/machines/{id}/restore`: put an archived machine back.
    #[derive(Default)]
    pub struct RestoreMachineRequest {
        /// Start it once it's back.
        #[serde(default)]
        #[ts(optional)]
        pub start: Option<bool>,
    }

    /// A golden-image backup in the archive (`GET /api/images/backups`).
    pub struct ImageBackup {
        /// Folder holding the copy and its `manifest.json`.
        pub path: String,
        /// The image it was made from.
        pub image_id: Uuid,
        pub catalog_id: String,
        pub name: String,
        pub size_bytes: u64,
        pub sha256: Option<String>,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
    }

    /// `POST /api/images/restore` (admins): copy a golden-image backup back into use.
    pub struct RestoreImageRequest {
        /// `ImageBackup::path`.
        pub path: String,
    }
}
