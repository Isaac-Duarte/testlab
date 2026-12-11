//! Local filesystem fallback [`ArtifactStore`] implementation (`LocalFsArtifactStore`, §6.1, §6.4).
//!
//! Preserves canonical local directories (`images/golden/`, `library_dir`, `archive_dir`,
//! `packs/artifacts/`), per-target `.staging/<upload_id>.part` directories on the same mount so
//! atomic `rename()` never fails with `EXDEV`, and `/proc/self/mountinfo` removable-mount guards
//! via [`Storage`].

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use lab_core::{CompletedPart, LabError, LabResult, StorageKind};

use super::{ArtifactDownload, ArtifactMeta, ArtifactStore};
use crate::config::ArtifactBackend;
use crate::db::UploadTargetKind;
use crate::storage::Storage;

/// Local filesystem fallback artifact store.
pub struct LocalFsArtifactStore {
    data_dir: PathBuf,
    storage: Arc<Storage>,
}

impl LocalFsArtifactStore {
    /// Construct a [`LocalFsArtifactStore`] backed by `data_dir` and `storage` (mount guards).
    pub const fn new(data_dir: PathBuf, storage: Arc<Storage>) -> Self {
        Self { data_dir, storage }
    }

    /// Resolve a logical object key to its `(StorageKind, PathBuf)` strictly within canonical
    /// controller directories (rejecting traversal and unknown prefixes).
    pub fn resolve_key(&self, key: &str) -> LabResult<(StorageKind, PathBuf)> {
        let trimmed = key.trim().trim_start_matches('/');
        let rel = Path::new(trimmed);
        if trimmed.is_empty()
            || rel.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            return Err(LabError::invalid(
                format!("Invalid artifact object key {key:?}"),
                None,
            ));
        }

        if let Some(rest) = trimmed.strip_prefix("goldens/") {
            Ok((
                StorageKind::Data,
                self.data_dir.join("images").join("golden").join(rest),
            ))
        } else if let Some(rest) = trimmed.strip_prefix("library/") {
            Ok((
                StorageKind::Library,
                self.storage.path(StorageKind::Library).join(rest),
            ))
        } else if let Some(rest) = trimmed.strip_prefix("archives/") {
            Ok((
                StorageKind::Archive,
                self.storage
                    .path(StorageKind::Archive)
                    .join("archives")
                    .join(rest),
            ))
        } else if let Some(rest) = trimmed.strip_prefix("packs/") {
            Ok((
                StorageKind::Data,
                self.data_dir.join("packs").join("artifacts").join(rest),
            ))
        } else {
            Err(LabError::invalid(
                format!("Unknown artifact key namespace in {key:?}"),
                None,
            ))
        }
    }

    /// Per-target `.staging` directory paths for startup orphan `.part` sweeping.
    pub fn all_staging_dirs(&self) -> Vec<(StorageKind, PathBuf)> {
        vec![
            (
                StorageKind::Data,
                self.data_dir.join("images").join("golden").join(".staging"),
            ),
            (
                StorageKind::Library,
                self.storage.path(StorageKind::Library).join(".staging"),
            ),
            (
                StorageKind::Archive,
                self.storage.path(StorageKind::Archive).join(".staging"),
            ),
            (
                StorageKind::Data,
                self.data_dir
                    .join("packs")
                    .join("artifacts")
                    .join(".staging"),
            ),
        ]
    }
}

#[async_trait]
impl ArtifactStore for LocalFsArtifactStore {
    fn backend(&self) -> ArtifactBackend {
        ArtifactBackend::LocalFs
    }

    fn storage_origin(&self) -> Option<String> {
        None
    }

    async fn head(&self, key: &str) -> LabResult<Option<ArtifactMeta>> {
        let (kind, path) = self.resolve_key(key)?;
        if self.storage.status(kind).usable.is_err() {
            return Ok(None);
        }
        match tokio::fs::metadata(&path).await {
            Ok(meta) if meta.is_file() => Ok(Some(ArtifactMeta {
                key: key.to_owned(),
                size_bytes: meta.len(),
            })),
            Ok(_) => Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(LabError::backend(
                format!("Couldn't stat {}: {e}", path.display()),
                None,
            )),
        }
    }

    async fn delete(&self, key: &str) -> LabResult<()> {
        let (kind, path) = self.resolve_key(key)?;
        self.storage.require(kind)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).await;
        }
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(LabError::backend(
                format!("Couldn't delete {}: {e}", path.display()),
                None,
            )),
        }
    }

    async fn copy(&self, from: &str, to: &str) -> LabResult<()> {
        let (src_kind, src) = self.resolve_key(from)?;
        self.storage.require(src_kind)?;
        let _ = self.put_local_file(to, &src).await?;
        Ok(())
    }

    async fn list(&self, prefix: &str) -> LabResult<Vec<ArtifactMeta>> {
        let trimmed = prefix.trim().trim_start_matches('/').trim_end_matches('/');
        let roots: Vec<(String, StorageKind, PathBuf)> = if trimmed.is_empty() {
            vec![
                (
                    "goldens".into(),
                    StorageKind::Data,
                    self.data_dir.join("images").join("golden"),
                ),
                (
                    "library".into(),
                    StorageKind::Library,
                    self.storage.path(StorageKind::Library).to_path_buf(),
                ),
                (
                    "archives".into(),
                    StorageKind::Archive,
                    self.storage.path(StorageKind::Archive).join("archives"),
                ),
                (
                    "packs".into(),
                    StorageKind::Data,
                    self.data_dir.join("packs").join("artifacts"),
                ),
            ]
        } else {
            let (kind, path) = self.resolve_key(trimmed)?;
            vec![(trimmed.to_owned(), kind, path)]
        };

        let mut out = Vec::new();
        for (base_key, kind, root_dir) in roots {
            if self.storage.status(kind).usable.is_err() || !root_dir.is_dir() {
                continue;
            }
            collect_files_recursive(&root_dir, &root_dir, &base_key, &mut out);
        }
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }

    async fn download_action(&self, key: &str) -> LabResult<ArtifactDownload> {
        let (kind, path) = self.resolve_key(key)?;
        let st = self.storage.status(kind);
        if let Err((reason, hint)) = st.usable {
            return Err(LabError::conflict(reason, Some(&hint)));
        }
        if !tokio::fs::try_exists(&path).await.unwrap_or(false) {
            return Err(LabError::not_found(format!("Artifact {key}")));
        }
        Ok(ArtifactDownload::LocalFile(path))
    }

    async fn put_local_file(&self, key: &str, src: &Path) -> LabResult<u64> {
        let (kind, dest) = self.resolve_key(key)?;
        self.storage.require(kind)?;
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                LabError::backend(format!("Couldn't create {}: {e}", parent.display()), None)
            })?;
        }
        let part = dest.with_extension("part");
        let src_owned = src.to_path_buf();
        let part_owned = part.clone();
        tokio::task::spawn_blocking(move || {
            crate::storage::copy::copy_sparse(&src_owned, &part_owned, &mut |_| {})
        })
        .await
        .map_err(|e| LabError::backend(format!("copy task panicked: {e}"), None))?
        .map_err(|e| {
            let _ = std::fs::remove_file(&part);
            LabError::backend(
                format!("Couldn't copy artifact to {}: {e}", dest.display()),
                None,
            )
        })?;
        tokio::fs::rename(&part, &dest).await.map_err(|e| {
            let _ = std::fs::remove_file(&part);
            LabError::backend(format!("Couldn't promote {}: {e}", dest.display()), None)
        })?;
        let copied = tokio::fs::metadata(&dest).await.map_or(0, |m| m.len());
        Ok(copied)
    }

    async fn get_to_local_file(&self, key: &str, dest: &Path) -> LabResult<u64> {
        let (kind, src) = self.resolve_key(key)?;
        self.storage.require(kind)?;
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                LabError::backend(format!("Couldn't create {}: {e}", parent.display()), None)
            })?;
        }
        let part = dest.with_extension("part");
        let part_owned = part.clone();
        tokio::task::spawn_blocking(move || {
            crate::storage::copy::copy_sparse(&src, &part_owned, &mut |_| {})
        })
        .await
        .map_err(|e| LabError::backend(format!("copy task panicked: {e}"), None))?
        .map_err(|e| {
            let _ = std::fs::remove_file(&part);
            LabError::backend(
                format!("Couldn't copy artifact to {}: {e}", dest.display()),
                None,
            )
        })?;
        tokio::fs::rename(&part, dest).await.map_err(|e| {
            let _ = std::fs::remove_file(&part);
            LabError::backend(format!("Couldn't promote {}: {e}", dest.display()), None)
        })?;
        let copied = tokio::fs::metadata(dest).await.map_or(0, |m| m.len());
        Ok(copied)
    }

    async fn create_multipart(&self, _key: &str) -> LabResult<String> {
        Err(LabError::unsupported(
            "Presigned multipart uploads require [artifacts] backend = \"r2\"",
        ))
    }

    async fn presign_upload_part(
        &self,
        _key: &str,
        _upload_id: &str,
        _part_number: u32,
        _expires_in: Duration,
    ) -> LabResult<String> {
        Err(LabError::unsupported(
            "Presigned upload parts require [artifacts] backend = \"r2\"",
        ))
    }

    async fn complete_multipart(
        &self,
        _key: &str,
        _upload_id: &str,
        _parts: &[CompletedPart],
        _expected_size: u64,
    ) -> LabResult<u64> {
        Err(LabError::unsupported(
            "Presigned multipart completion requires [artifacts] backend = \"r2\"",
        ))
    }

    async fn abort_multipart(&self, _key: &str, _upload_id: &str) -> LabResult<()> {
        Ok(())
    }

    fn local_path(&self, key: &str) -> Option<PathBuf> {
        self.resolve_key(key).ok().map(|(_, p)| p)
    }

    fn staging_dir(&self, target_kind: UploadTargetKind) -> LabResult<PathBuf> {
        let storage_kind = target_kind.storage_kind();
        let base = self.storage.require(storage_kind)?;
        let dir = match target_kind {
            UploadTargetKind::Data => self.data_dir.join("images").join("golden").join(".staging"),
            UploadTargetKind::Library | UploadTargetKind::Archive => base.join(".staging"),
            UploadTargetKind::Packs => self
                .data_dir
                .join("packs")
                .join("artifacts")
                .join(".staging"),
        };
        std::fs::create_dir_all(&dir).map_err(|e| {
            LabError::backend(
                format!("Couldn't create staging directory {}: {e}", dir.display()),
                None,
            )
        })?;
        Ok(dir)
    }

    async fn promote_staging(
        &self,
        staging_path: &Path,
        key: &str,
        read_only: bool,
    ) -> LabResult<PathBuf> {
        let (kind, dest) = self.resolve_key(key)?;
        self.storage.require(kind)?;
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                LabError::backend(format!("Couldn't create {}: {e}", parent.display()), None)
            })?;
        }
        if read_only {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                tokio::fs::set_permissions(staging_path, std::fs::Permissions::from_mode(0o444))
                    .await
                    .map_err(|e| {
                        LabError::backend(
                            format!("Couldn't chmod {}: {e}", staging_path.display()),
                            None,
                        )
                    })?;
            }
        }
        if tokio::fs::try_exists(&dest).await.unwrap_or(false) && key.contains("/sha256/") {
            // Identical content-addressed artifact already present: discard duplicate staging copy.
            let _ = tokio::fs::remove_file(staging_path).await;
            return Ok(dest);
        }
        tokio::fs::rename(staging_path, &dest).await.map_err(|e| {
            LabError::backend(
                format!(
                    "Couldn't promote staged upload {} into {}: {e}",
                    staging_path.display(),
                    dest.display()
                ),
                Some("Ensure the staging directory and destination are on the same filesystem."),
            )
        })?;
        Ok(dest)
    }
}

fn collect_files_recursive(root: &Path, dir: &Path, base_key: &str, out: &mut Vec<ArtifactMeta>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_dir() {
            collect_files_recursive(root, &path, base_key, out);
        } else if meta.file_type().is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            let key = if rel_str.is_empty() {
                base_key.to_owned()
            } else {
                format!("{base_key}/{rel_str}")
            };
            out.push(ArtifactMeta {
                key,
                size_bytes: meta.len(),
            });
        }
    }
}
