//! Local filesystem fallback [`ArtifactStore`] implementation (`LocalFsArtifactStore`, §6.1, §6.4).
//!
//! Preserves canonical local directories (`images/golden/`, `library_dir`, `archive_dir`,
//! `packs/artifacts/`), per-target `.staging/<upload_id>.part` directories on the same mount so
//! atomic `rename()` never fails with `EXDEV`, and `/proc/self/mountinfo` removable-mount guards
//! via [`Storage`].

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use lab_core::{CompletedPart, LabError, LabResult, StorageKind};

use super::{ArtifactByteStream, ArtifactDownload, ArtifactMeta, ArtifactStore};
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

    fn namespace_root(&self, ns: &str) -> Option<(StorageKind, PathBuf)> {
        match ns {
            "goldens" => Some((
                StorageKind::Data,
                self.data_dir.join("images").join("golden"),
            )),
            "library" => Some((
                StorageKind::Library,
                self.storage.path(StorageKind::Library).to_path_buf(),
            )),
            "archives" => Some((
                StorageKind::Archive,
                self.storage.path(StorageKind::Archive).join("archives"),
            )),
            "packs" => Some((
                StorageKind::Data,
                self.data_dir.join("packs").join("artifacts"),
            )),
            "node-releases" => Some((StorageKind::Data, self.data_dir.join("node-releases"))),
            _ => None,
        }
    }

    /// Resolve a logical object key to its `(StorageKind, PathBuf)` strictly within canonical
    /// controller directories (rejecting traversal, control characters, empty relative paths, and
    /// unknown prefixes).
    pub fn resolve_key(&self, key: &str) -> LabResult<(StorageKind, PathBuf)> {
        let normalized = super::validate_object_key(key, false)?;
        let Some((ns, rest)) = normalized.split_once('/') else {
            return Err(LabError::invalid(
                format!("Unknown artifact key namespace in {key:?}"),
                None,
            ));
        };
        let Some((kind, root)) = self.namespace_root(ns) else {
            return Err(LabError::invalid(
                format!("Unknown artifact key namespace in {key:?}"),
                None,
            ));
        };
        Ok((kind, root.join(rest)))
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
        let roots: Vec<(String, StorageKind, PathBuf)> = if prefix.is_empty() {
            ["goldens", "library", "archives", "packs"]
                .into_iter()
                .filter_map(|ns| {
                    let (kind, path) = self.namespace_root(ns)?;
                    Some((ns.to_owned(), kind, path))
                })
                .collect()
        } else {
            let normalized = super::validate_object_key(prefix, true)?;
            if let Some((kind, path)) = self.namespace_root(normalized) {
                vec![(normalized.to_owned(), kind, path)]
            } else {
                let (kind, path) = self.resolve_key(normalized)?;
                vec![(normalized.to_owned(), kind, path)]
            }
        };

        let mut out = Vec::new();
        for (base_key, kind, root_dir) in roots {
            if self.storage.status(kind).usable.is_err() {
                continue;
            }
            if root_dir.is_dir() {
                collect_files_recursive(&root_dir, &root_dir, &base_key, &mut out);
            } else if root_dir.is_file()
                && let Ok(meta) = std::fs::symlink_metadata(&root_dir)
            {
                out.push(ArtifactMeta {
                    key: base_key,
                    size_bytes: meta.len(),
                });
            }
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
        match tokio::fs::metadata(&path).await {
            Ok(meta) if meta.is_file() => Ok(ArtifactDownload::LocalFile(path)),
            Ok(_) => Err(LabError::not_found(format!("Artifact {key}"))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(LabError::not_found(format!("Artifact {key}")))
            }
            Err(e) => Err(LabError::backend(
                format!("Couldn't stat {}: {e}", path.display()),
                None,
            )),
        }
    }

    async fn put_local_file(&self, key: &str, src: &Path) -> LabResult<u64> {
        let (kind, dest) = self.resolve_key(key)?;
        self.storage.require(kind)?;
        copy_sparse_atomic(src, &dest).await
    }

    async fn get_to_local_file(&self, key: &str, dest: &Path) -> LabResult<u64> {
        let (kind, src) = self.resolve_key(key)?;
        self.storage.require(kind)?;
        copy_sparse_atomic(&src, dest).await
    }

    async fn get_stream(&self, key: &str) -> LabResult<Option<(u64, ArtifactByteStream)>> {
        let (kind, path) = self.resolve_key(key)?;
        if self.storage.status(kind).usable.is_err() {
            return Ok(None);
        }
        let meta = match tokio::fs::metadata(&path).await {
            Ok(m) if m.is_file() => m,
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(LabError::backend(
                    format!("Couldn't stat {}: {e}", path.display()),
                    None,
                ));
            }
        };
        let file = tokio::fs::File::open(&path).await.map_err(|e| {
            LabError::backend(format!("Couldn't open {}: {e}", path.display()), None)
        })?;
        let stream = tokio_util::io::ReaderStream::new(file);
        Ok(Some((meta.len(), Box::pin(stream))))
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

async fn copy_sparse_atomic(src: &Path, dest: &Path) -> LabResult<u64> {
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|e| {
            LabError::backend(format!("Couldn't create {}: {e}", parent.display()), None)
        })?;
    }
    let part = dest.with_extension(format!("part-{}", uuid::Uuid::new_v4().simple()));
    let src_owned = src.to_path_buf();
    let part_owned = part.clone();
    let copy_res = tokio::task::spawn_blocking(move || {
        crate::storage::copy::copy_sparse(&src_owned, &part_owned, &mut |_| {})
    })
    .await
    .map_err(|e| LabError::backend(format!("copy task panicked: {e}"), None))?;
    if let Err(e) = copy_res {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(LabError::backend(
            format!("Couldn't copy artifact to {}: {e}", dest.display()),
            None,
        ));
    }
    if let Err(e) = tokio::fs::rename(&part, dest).await {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(LabError::backend(
            format!("Couldn't promote {}: {e}", dest.display()),
            None,
        ));
    }
    Ok(tokio::fs::metadata(dest).await.map_or(0, |m| m.len()))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn test_store() -> (tempfile::TempDir, LocalFsArtifactStore) {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            data_dir: dir.path().to_path_buf(),
            ..Config::default()
        };
        let storage = Arc::new(Storage::new(&cfg, Arc::new(crate::storage::fs::RealFs)));
        let store = LocalFsArtifactStore::new(cfg.data_dir, storage);
        (dir, store)
    }

    #[test]
    fn resolve_key_rejects_empty_relative_path_and_traversal() {
        let (_dir, store) = test_store();
        for bad in [
            "",
            "goldens",
            "goldens/",
            "goldens///",
            "library/",
            "archives/",
            "packs/",
            "../evil",
            "goldens/.",
            "goldens/./a",
            "goldens/../escape",
            "goldens/a\0b",
            "goldens/a\nb",
            "goldens/a\rb",
            "goldens/a\\b",
            "/goldens/sha256/abc.qcow2",
            "unknown/file.bin",
        ] {
            assert!(
                store.resolve_key(bad).is_err(),
                "expected resolve_key({bad:?}) to fail"
            );
        }

        let (kind, path) = store.resolve_key("goldens/sha256/abc.qcow2").unwrap();
        assert_eq!(kind, StorageKind::Data);
        assert!(path.ends_with("images/golden/sha256/abc.qcow2"));
    }

    #[tokio::test]
    async fn list_supports_empty_namespace_roots_and_nested_prefixes() {
        let (dir, store) = test_store();
        let golden_dir = dir.path().join("images/golden/sha256");
        let pack_dir = dir.path().join("packs/artifacts");
        std::fs::create_dir_all(&golden_dir).unwrap();
        std::fs::create_dir_all(&pack_dir).unwrap();
        std::fs::write(golden_dir.join("aaa.qcow2"), b"golden-bytes").unwrap();
        std::fs::write(pack_dir.join("bbb"), b"pack-bytes").unwrap();

        let all = store.list("").await.unwrap();
        let all_keys: Vec<&str> = all.iter().map(|m| m.key.as_str()).collect();
        assert_eq!(all_keys, vec!["goldens/sha256/aaa.qcow2", "packs/bbb"]);

        for prefix in ["goldens", "goldens/", "goldens/sha256", "goldens/sha256/"] {
            let listed = store.list(prefix).await.unwrap();
            let keys: Vec<&str> = listed.iter().map(|m| m.key.as_str()).collect();
            assert_eq!(keys, vec!["goldens/sha256/aaa.qcow2"], "prefix={prefix:?}");
        }

        let packs = store.list("packs/").await.unwrap();
        let pack_keys: Vec<&str> = packs.iter().map(|m| m.key.as_str()).collect();
        assert_eq!(pack_keys, vec!["packs/bbb"]);

        let empty_lib = store.list("library/").await.unwrap();
        assert!(empty_lib.is_empty());

        let err = store.list("bogus/").await;
        assert!(err.is_err());
    }

    #[tokio::test]
    async fn download_action_rejects_directories_and_accepts_regular_files() {
        let (dir, store) = test_store();
        let subdir = dir.path().join("images/golden/sha256");
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::write(subdir.join("img.qcow2"), b"qcow2-bytes").unwrap();

        // Directory key must be rejected with NotFound rather than returning LocalFile(dir).
        let err = store
            .download_action("goldens/sha256")
            .await
            .expect_err("directory key must not be downloadable");
        assert!(matches!(err, LabError::NotFound { .. }), "got {err:?}");

        // Regular file succeeds.
        let action = store
            .download_action("goldens/sha256/img.qcow2")
            .await
            .unwrap();
        assert_eq!(
            action,
            ArtifactDownload::LocalFile(subdir.join("img.qcow2"))
        );
    }
}
