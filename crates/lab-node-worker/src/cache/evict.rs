//! Race-free LRU cache eviction for golden/ISO and software pack artifact caches.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use lab_core::{EvictCacheResponse, LabError, LabResult};

use super::NodeArtifactCache;
use super::local::normalize_sha256;

/// Summary returned by [`NodeArtifactCache::evict_lru`] and [`NodeArtifactCache::evict_pack_cache_lru`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EvictionReport {
    pub evicted_files: Vec<PathBuf>,
    pub freed_bytes: u64,
    pub skipped_referenced: usize,
    pub skipped_busy: usize,
    pub remaining_bytes: u64,
}

/// Summary returned by [`NodeArtifactCache::evict_sha256`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SingleEvictionResult {
    pub evicted_files: Vec<PathBuf>,
    pub freed_bytes: u64,
    /// `true` if another task held the single-flight lock for this digest.
    pub skipped_busy: bool,
    /// `true` if an active VM disk backing chain still references this digest.
    pub skipped_referenced: bool,
}

impl SingleEvictionResult {
    /// `true` when no cache file for the requested `sha256` remains on disk (either removed
    /// now or already absent).
    #[must_use]
    pub const fn absent_after(&self) -> bool {
        !self.skipped_busy && !self.skipped_referenced
    }
}

impl NodeArtifactCache {
    /// Race-free LRU eviction over `<data_dir>/cache/sha256/` (§6.2).
    ///
    /// Evicts oldest cache entries until total cached size is `<= max_bytes`, while:
    /// 1. Acquiring the per-`sha256` single-flight lock (non-blocking) so actively pulling or
    ///    creating images are never evicted.
    /// 2. Skipping every entry referenced by `active_backing_paths` or `active_backing_sha256s`
    ///    (populated via `qemu-img info` on KVM hosts).
    pub async fn evict_lru<F>(
        &self,
        max_bytes: u64,
        scan_active_backing: F,
    ) -> LabResult<EvictionReport>
    where
        F: Fn() -> LabResult<(HashSet<PathBuf>, HashSet<String>)> + Send + Sync + 'static,
    {
        let cache_dir = self.cache_dir.clone();
        let mut entries = tokio::task::spawn_blocking(move || list_cache_entries(&cache_dir))
            .await
            .map_err(|e| LabError::backend(format!("cache listing task panicked: {e}"), None))??;
        let mut total: u64 = entries.iter().map(|e| e.size_bytes).sum();
        if total <= max_bytes {
            return Ok(EvictionReport {
                remaining_bytes: total,
                ..EvictionReport::default()
            });
        }

        // Oldest mtime first.
        entries.sort_by_key(|e| e.modified);

        let scan = Arc::new(scan_active_backing);
        let initial_scan = Arc::clone(&scan);
        let (initial_paths, initial_shas) = tokio::task::spawn_blocking(move || initial_scan())
            .await
            .map_err(|e| {
                LabError::backend(format!("backing-file scan task panicked: {e}"), None)
            })??;
        let mut report = EvictionReport::default();

        for entry in entries {
            if total <= max_bytes {
                break;
            }
            let Some(_guard) = self.locks.try_lock(&entry.sha256) else {
                report.skipped_busy += 1;
                continue;
            };

            if is_referenced(&entry, &initial_paths, &initial_shas) {
                report.skipped_referenced += 1;
                continue;
            }

            // Re-scan active backing files under the per-sha256 lock to close any TOCTOU window
            // with a VM create that started right after the initial scan.
            let rescan = Arc::clone(&scan);
            let (fresh_paths, fresh_shas) = tokio::task::spawn_blocking(move || rescan())
                .await
                .map_err(|e| {
                LabError::backend(format!("backing-file rescan task panicked: {e}"), None)
            })??;
            if is_referenced(&entry, &fresh_paths, &fresh_shas) {
                report.skipped_referenced += 1;
                continue;
            }

            match tokio::fs::remove_file(&entry.path).await {
                Ok(()) => {
                    total = total.saturating_sub(entry.size_bytes);
                    report.freed_bytes = report.freed_bytes.saturating_add(entry.size_bytes);
                    report.evicted_files.push(entry.path);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    total = total.saturating_sub(entry.size_bytes);
                }
                Err(e) => {
                    tracing::warn!(
                        path = %entry.path.display(),
                        error = %e,
                        "failed to evict cached artifact"
                    );
                }
            }
        }

        report.remaining_bytes = total;
        Ok(report)
    }

    /// Race-free targeted eviction of a single content-addressed image `sha256` from
    /// `<data_dir>/cache/sha256/`.
    ///
    /// Acquires the per-`sha256` single-flight lock (non-blocking), verifies under that lock
    /// that no active VM backing chain references the file (via `scan_active_backing`), and
    /// unlinks matching cache files. Returns `absent_after() == true` when the file was
    /// removed or already absent, and `absent_after() == false` when skipped because locked
    /// or still referenced.
    pub async fn evict_sha256<F>(
        &self,
        sha256: &str,
        scan_active_backing: F,
    ) -> LabResult<SingleEvictionResult>
    where
        F: Fn() -> LabResult<(HashSet<PathBuf>, HashSet<String>)> + Send + Sync + 'static,
    {
        let hex = normalize_sha256(sha256)?;
        let Some(_guard) = self.locks.try_lock(&hex) else {
            return Ok(SingleEvictionResult {
                skipped_busy: true,
                ..SingleEvictionResult::default()
            });
        };

        let cache_dir = self.cache_dir.clone();
        let hex_filter = hex.clone();
        let matching: Vec<CacheEntry> = tokio::task::spawn_blocking(move || {
            Ok::<_, LabError>(
                list_cache_entries(&cache_dir)?
                    .into_iter()
                    .filter(|e| e.sha256 == hex_filter)
                    .collect(),
            )
        })
        .await
        .map_err(|e| LabError::backend(format!("cache listing task panicked: {e}"), None))??;

        if matching.is_empty() {
            return Ok(SingleEvictionResult::default());
        }

        let (active_paths, active_shas) = tokio::task::spawn_blocking(scan_active_backing)
            .await
            .map_err(|e| {
            LabError::backend(format!("backing-file scan task panicked: {e}"), None)
        })??;

        let mut result = SingleEvictionResult::default();
        for entry in matching {
            if is_referenced(&entry, &active_paths, &active_shas) {
                result.skipped_referenced = true;
                continue;
            }
            match tokio::fs::remove_file(&entry.path).await {
                Ok(()) => {
                    result.freed_bytes = result.freed_bytes.saturating_add(entry.size_bytes);
                    result.evicted_files.push(entry.path);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(LabError::backend(
                        format!(
                            "failed to evict cached artifact {}: {e}",
                            entry.path.display()
                        ),
                        None,
                    ));
                }
            }
        }
        Ok(result)
    }

    /// Race-free batch eviction for `NodeRpcOp::EvictCache` over `<data_dir>/cache/sha256/`.
    ///
    /// - Validates every digest in `sha256s` upfront via [`normalize_sha256`].
    /// - When `all_unused` is `true`, considers all currently cached SHA-256 entries in addition
    ///   to `sha256s`.
    /// - Acquires the per-`sha256` single-flight lock (non-blocking) and checks active backing
    ///   chains both before and under the lock; locked or referenced entries are never deleted
    ///   and are reported in [`EvictCacheResponse::skipped_in_use`].
    pub async fn evict_entries<F>(
        &self,
        sha256s: &[String],
        all_unused: bool,
        scan_active_backing: F,
    ) -> LabResult<EvictCacheResponse>
    where
        F: Fn() -> LabResult<(HashSet<PathBuf>, HashSet<String>)> + Send + Sync + 'static,
    {
        let mut requested = BTreeSet::new();
        for raw in sha256s {
            requested.insert(normalize_sha256(raw)?);
        }
        if !all_unused && requested.is_empty() {
            return Ok(EvictCacheResponse::default());
        }

        let cache_dir = self.cache_dir.clone();
        let entries = tokio::task::spawn_blocking(move || list_cache_entries(&cache_dir))
            .await
            .map_err(|e| LabError::backend(format!("cache listing task panicked: {e}"), None))??;

        let mut by_sha: BTreeMap<String, Vec<CacheEntry>> = BTreeMap::new();
        for entry in entries {
            by_sha.entry(entry.sha256.clone()).or_default().push(entry);
        }

        let mut targets = BTreeSet::new();
        if all_unused {
            for sha in by_sha.keys() {
                targets.insert(sha.clone());
            }
        }
        for sha in requested {
            if by_sha.contains_key(&sha) {
                targets.insert(sha);
            }
        }
        if targets.is_empty() {
            return Ok(EvictCacheResponse::default());
        }

        let scan = Arc::new(scan_active_backing);
        let initial_scan = Arc::clone(&scan);
        let (initial_paths, initial_shas) = tokio::task::spawn_blocking(move || initial_scan())
            .await
            .map_err(|e| {
                LabError::backend(format!("backing-file scan task panicked: {e}"), None)
            })??;

        let mut response = EvictCacheResponse::default();
        for sha in targets {
            let Some(files) = by_sha.remove(&sha) else {
                continue;
            };
            let Some(_guard) = self.locks.try_lock(&sha) else {
                response.skipped_in_use.push(sha);
                continue;
            };

            if files
                .iter()
                .any(|entry| is_referenced(entry, &initial_paths, &initial_shas))
            {
                response.skipped_in_use.push(sha);
                continue;
            }

            // Re-scan active backing files under the per-sha256 lock to close any TOCTOU window
            // with a concurrent VM create.
            let rescan = Arc::clone(&scan);
            let (fresh_paths, fresh_shas) = tokio::task::spawn_blocking(move || rescan())
                .await
                .map_err(|e| {
                LabError::backend(format!("backing-file rescan task panicked: {e}"), None)
            })??;
            if files
                .iter()
                .any(|entry| is_referenced(entry, &fresh_paths, &fresh_shas))
            {
                response.skipped_in_use.push(sha);
                continue;
            }

            let mut removed_any = false;
            for entry in files {
                match tokio::fs::remove_file(&entry.path).await {
                    Ok(()) => {
                        response.freed_bytes =
                            response.freed_bytes.saturating_add(entry.size_bytes);
                        removed_any = true;
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(LabError::backend(
                            format!(
                                "failed to evict cached artifact {}: {e}",
                                entry.path.display()
                            ),
                            None,
                        ));
                    }
                }
            }
            if removed_any {
                response.evicted.push(sha);
            }
        }

        Ok(response)
    }

    /// Evict oldest entries from `<data_dir>/cache/packs/sha256/` until total size `<= max_bytes`.
    pub async fn evict_pack_cache_lru(&self, max_bytes: u64) -> LabResult<EvictionReport> {
        let pack_dir = self.pack_cache_dir.clone();
        let mut entries = tokio::task::spawn_blocking(move || list_cache_entries(&pack_dir))
            .await
            .map_err(|e| {
                LabError::backend(format!("pack cache listing task panicked: {e}"), None)
            })??;
        let mut total: u64 = entries.iter().map(|e| e.size_bytes).sum();
        if total <= max_bytes {
            return Ok(EvictionReport {
                remaining_bytes: total,
                ..EvictionReport::default()
            });
        }
        entries.sort_by_key(|e| e.modified);

        let mut report = EvictionReport::default();
        for entry in entries {
            if total <= max_bytes {
                break;
            }
            let lock_key = format!("pack:{}", entry.sha256);
            let Some(_guard) = self.locks.try_lock(&lock_key) else {
                report.skipped_busy += 1;
                continue;
            };
            match tokio::fs::remove_file(&entry.path).await {
                Ok(()) => {
                    total = total.saturating_sub(entry.size_bytes);
                    report.freed_bytes = report.freed_bytes.saturating_add(entry.size_bytes);
                    report.evicted_files.push(entry.path);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    total = total.saturating_sub(entry.size_bytes);
                }
                Err(e) => {
                    tracing::warn!(
                        path = %entry.path.display(),
                        error = %e,
                        "failed to evict cached pack artifact"
                    );
                }
            }
        }
        report.remaining_bytes = total;
        Ok(report)
    }
}

struct CacheEntry {
    path: PathBuf,
    canonical_path: Option<PathBuf>,
    sha256: String,
    size_bytes: u64,
    modified: SystemTime,
}

fn list_cache_entries(dir: &Path) -> LabResult<Vec<CacheEntry>> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(LabError::backend(
                format!("Couldn't read cache dir {}: {e}", dir.display()),
                None,
            ));
        }
    };
    let mut out = Vec::new();
    for item in rd.flatten() {
        let Ok(meta) = std::fs::symlink_metadata(item.path()) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let path = item.path();
        if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("part" | "tmp")
        ) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(sha256) = normalize_sha256(stem) else {
            continue;
        };
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let canonical_path = path.canonicalize().ok();
        out.push(CacheEntry {
            path,
            canonical_path,
            sha256,
            size_bytes: meta.len(),
            modified,
        });
    }
    Ok(out)
}

fn is_referenced(
    entry: &CacheEntry,
    active_paths: &HashSet<PathBuf>,
    active_shas: &HashSet<String>,
) -> bool {
    if active_shas.contains(&entry.sha256) || active_paths.contains(&entry.path) {
        return true;
    }
    entry
        .canonical_path
        .as_ref()
        .is_some_and(|c| active_paths.contains(c))
}
