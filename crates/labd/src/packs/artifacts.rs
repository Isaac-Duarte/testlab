//! Content-addressed pack artifact storage, SSRF-safe download, magic-byte validation,
//! direct `PUT` upload (< 64 MiB), TTL caching with stale-cache fallback, and ref-counted GC.

use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::{Body, Bytes};
use futures_util::{Stream, StreamExt as _, stream};
use lab_core::{
    ArtifactSource, LabError, LabResult, MAX_PACK_ARTIFACT_BYTES, MagicCheck, OsFamily,
    PackArtifactInfo, PackArtifactSpec, PackManifest, PackProfile,
};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt as _;
use uuid::Uuid;

use super::{artifact_blob_path, os_label, packs_root, store, validate_file_name};
use crate::db::{self, Db};
use crate::error::internal;

/// Maximum direct `PUT` body size for pack/profile artifact uploads (64 MiB).
pub const MAX_DIRECT_UPLOAD_BYTES: usize = 64 * 1024 * 1024;

/// Windows Installer packages are OLE Compound Files.
const MSI_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
/// RPM package magic.
const RPM_MAGIC: [u8; 4] = [0xED, 0xAB, 0xEE, 0xDB];

/// Inspect the leading bytes of a downloaded or uploaded artifact according to `magic`.
///
/// Every mode except [`MagicCheck::None`] explicitly rejects HTML error pages (`<!doctype` / `<html`).
pub fn check_magic(magic: MagicCheck, file_name: &str, head: &[u8]) -> LabResult<()> {
    if head.is_empty() {
        return Err(LabError::invalid(
            format!("{file_name} is empty"),
            Some("Verify the download URL or uploaded file."),
        ));
    }
    if magic == MagicCheck::None {
        return Ok(());
    }

    let looks_html = looks_like_html(head);
    if looks_html {
        return Err(LabError::invalid(
            format!("{file_name} looks like an HTML web page rather than an installer artifact"),
            Some(
                "Check the download URL (it may have redirected to a login or error page) or upload the file directly.",
            ),
        ));
    }

    let effective = match magic {
        MagicCheck::Auto => infer_magic_from_name(file_name),
        other => other,
    };

    let (ok, want) = match effective {
        MagicCheck::Msi => (
            head.starts_with(&MSI_MAGIC),
            "a Windows Installer package (.msi)",
        ),
        MagicCheck::PkgXar => (
            head.starts_with(b"xar!"),
            "a macOS installer package (.pkg)",
        ),
        MagicCheck::ElfOrScript => (
            head.starts_with(b"#!")
                || head.starts_with(b"\x7fELF")
                || head.starts_with(b"!<arch>")
                || head.starts_with(&RPM_MAGIC),
            "a script (#!), ELF binary, .deb, or .rpm package",
        ),
        MagicCheck::Zip => (
            head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06"),
            "a ZIP archive",
        ),
        MagicCheck::TarGz => (
            head.starts_with(&[0x1f, 0x8b]),
            "a gzip-compressed archive (.tar.gz/.tgz)",
        ),
        MagicCheck::AnyNonHtml | MagicCheck::Auto | MagicCheck::None => (true, "an artifact file"),
    };

    if ok {
        Ok(())
    } else {
        Err(LabError::invalid(
            format!("{file_name} is not {want}"),
            Some(
                "Verify the artifact matches the pack's expected file type and re-download or re-upload it.",
            ),
        ))
    }
}

fn looks_like_html(head: &[u8]) -> bool {
    let slice = &head[..head.len().min(128)];
    let slice = slice.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(slice);
    let lower = String::from_utf8_lossy(slice)
        .trim_start()
        .to_ascii_lowercase();
    lower.starts_with("<!doctype") || lower.starts_with("<html")
}

fn infer_magic_from_name(file_name: &str) -> MagicCheck {
    let ext = Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("msi") => MagicCheck::Msi,
        Some("pkg") => MagicCheck::PkgXar,
        Some("sh" | "deb" | "rpm" | "bin") => MagicCheck::ElfOrScript,
        Some("zip") => MagicCheck::Zip,
        Some("tgz" | "gz") => MagicCheck::TarGz,
        _ => MagicCheck::AnyNonHtml,
    }
}

/// Derive a safe plain file name from a download URL, falling back to `fallback` or an OS default.
pub fn file_name_from_url(url: &str, fallback: Option<&str>, os: OsFamily) -> String {
    let default_name = fallback
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(match os {
            OsFamily::Windows => "installer.msi",
            OsFamily::Linux => "installer.sh",
            OsFamily::MacOs => "installer.pkg",
        });
    let last = reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.path_segments()?.next_back().map(str::to_owned))
        .unwrap_or_default();
    let cleaned: String = percent_encoding::percent_decode_str(&last)
        .decode_utf8_lossy()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    validate_file_name(&cleaned).unwrap_or_else(|_| default_name.to_owned())
}

fn verify_sha256_pin(actual: &str, pin: Option<&str>) -> LabResult<()> {
    if let Some(expected) = pin
        && !actual.eq_ignore_ascii_case(expected.trim())
    {
        return Err(LabError::invalid(
            format!(
                "artifact SHA-256 mismatch: expected {}, got {actual}",
                expected.trim().to_ascii_lowercase()
            ),
            Some("Check the download source or update sha256_pin in the pack manifest."),
        ));
    }
    Ok(())
}

/// Atomically promote a staged temporary file into `<data_dir>/packs/artifacts/sha256/<sha256>`.
async fn promote_blob(data_dir: &Path, staging: &Path, sha256: &str) -> LabResult<PathBuf> {
    let dest = artifact_blob_path(data_dir, sha256);
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(internal)?;
    }
    if tokio::fs::try_exists(&dest).await.unwrap_or(false) {
        // Content-addressed blob already exists; remove redundant temp copy.
        let _ = tokio::fs::remove_file(staging).await;
    } else {
        tokio::fs::rename(staging, &dest).await.map_err(internal)?;
    }
    Ok(dest)
}

/// Delete a content-addressed blob from disk only when zero `pack_artifacts` rows still reference it.
pub async fn gc_artifact_blob(db: &Db, data_dir: &Path, sha256: &str) {
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return;
    }
    match store::count_artifact_sha256_refs(db, sha256).await {
        Ok(0) => {
            let path = artifact_blob_path(data_dir, sha256);
            if let Err(e) = tokio::fs::remove_file(&path).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(sha256, path = %path.display(), error = %e, "failed to GC unreferenced pack artifact blob");
            }
        }
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(sha256, error = %e, "failed to count pack artifact references for GC");
        }
    }
}

/// Download an artifact for `(pack_id, profile_id, os)` using `SafeDnsResolver`, validate magic
struct StageArtifactParams<'a> {
    db: &'a Db,
    data_dir: &'a Path,
    pack_id: Uuid,
    profile_id: Option<Uuid>,
    os: OsFamily,
    source: ArtifactSource,
    file_name: String,
    download_url: Option<String>,
    spec: &'a PackArtifactSpec,
    max_bytes: u64,
    stage_prefix: &'static str,
}

/// Shared staging pipeline for downloaded and directly-uploaded pack artifacts: streams chunks
/// to a unique `.part` file, enforces `max_bytes` and non-empty body, verifies leading magic bytes
/// and optional `sha256_pin`, promotes into content-addressed storage, upserts `pack_artifacts`,
/// and ref-count GCs any replaced blob.
async fn stage_verify_and_store<S, FTooBig, FEmpty>(
    p: StageArtifactParams<'_>,
    chunks: S,
    too_big_err: FTooBig,
    empty_err: FEmpty,
) -> LabResult<PackArtifactInfo>
where
    S: Stream<Item = LabResult<Bytes>>,
    FTooBig: FnOnce(u64) -> LabError,
    FEmpty: FnOnce() -> LabError,
{
    let staging_dir = packs_root(p.data_dir).join("artifacts").join(".staging");
    tokio::fs::create_dir_all(&staging_dir)
        .await
        .map_err(internal)?;
    let part = staging_dir.join(format!("{}-{}.part", p.stage_prefix, Uuid::new_v4()));

    let res = async {
        let mut file = tokio::fs::File::create(&part).await.map_err(internal)?;
        let mut chunks = std::pin::pin!(chunks);
        let mut hash = Sha256::new();
        let mut head = Vec::with_capacity(128);
        let mut size: u64 = 0;
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk?;
            size += chunk.len() as u64;
            if size > p.max_bytes {
                return Err(too_big_err(p.max_bytes));
            }
            if head.len() < 128 {
                let take = (128 - head.len()).min(chunk.len());
                head.extend_from_slice(&chunk[..take]);
            }
            hash.update(&chunk);
            file.write_all(&chunk).await.map_err(internal)?;
        }
        file.sync_all().await.map_err(internal)?;
        if size == 0 {
            return Err(empty_err());
        }
        check_magic(p.spec.magic_check, &p.file_name, &head)?;
        let sha256 = hex::encode(hash.finalize());
        verify_sha256_pin(&sha256, p.spec.sha256_pin.as_deref())?;
        Ok((size, sha256))
    }
    .await;

    let (size_bytes, sha256) = match res {
        Ok(v) => v,
        Err(e) => {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(e);
        }
    };

    promote_blob(p.data_dir, &part, &sha256).await?;
    let (info, old_sha) = store::upsert_pack_artifact(
        p.db,
        store::UpsertArtifact {
            pack_id: p.pack_id,
            profile_id: p.profile_id,
            os: p.os,
            source: p.source,
            file_name: p.file_name,
            sha256: sha256.clone(),
            size_bytes,
            download_url: p.download_url,
        },
    )
    .await?;
    if let Some(prev) = old_sha
        && prev != sha256
    {
        gc_artifact_blob(p.db, p.data_dir, &prev).await;
    }
    Ok(info)
}

/// Download a pack artifact from `url` with SSRF + redirect protection, verify leading magic
/// bytes and optional `sha256_pin`, promote into content-addressed storage, upsert `pack_artifacts`,
/// and run ref-counted GC on any replaced blob.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit inputs keep SSRF policy and spec verification clear at every call site"
)]
pub async fn download_artifact(
    db: &Db,
    data_dir: &Path,
    pack_id: Uuid,
    profile_id: Option<Uuid>,
    os: OsFamily,
    url: &str,
    spec: &PackArtifactSpec,
    allow_private_downloads: bool,
) -> LabResult<PackArtifactInfo> {
    crate::ssrf::validate_url_syntax(url, allow_private_downloads)?;
    let client = crate::images::download::client_with_policy(allow_private_downloads)?;
    let max_bytes = spec.max_bytes.min(MAX_PACK_ARTIFACT_BYTES);
    let file_name = file_name_from_url(url, spec.fallback_filename.as_deref(), os);

    let net_err = |msg: String| {
        LabError::backend(
            format!("Couldn't download pack artifact from {url}: {msg}"),
            Some(
                "Check that the server can reach the download URL, or upload the artifact directly.",
            ),
        )
    };

    let resp = client
        .get(url)
        .timeout(Duration::from_mins(30))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| net_err(e.to_string()))?;
    if resp.content_length().is_some_and(|l| l > max_bytes) {
        return Err(net_err(format!("file exceeds max_bytes ({max_bytes})")));
    }

    let chunks = stream::try_unfold(resp, move |mut resp| async move {
        match resp.chunk().await {
            Ok(Some(chunk)) => Ok(Some((chunk, resp))),
            Ok(None) => Ok(None),
            Err(e) => Err(net_err(e.to_string())),
        }
    });

    stage_verify_and_store(
        StageArtifactParams {
            db,
            data_dir,
            pack_id,
            profile_id,
            os,
            source: ArtifactSource::Download,
            file_name,
            download_url: Some(url.to_owned()),
            spec,
            max_bytes,
            stage_prefix: "dl",
        },
        chunks,
        |limit| net_err(format!("file exceeds max_bytes ({limit})")),
        || net_err("server returned an empty response".into()),
    )
    .await
}

/// Stream a direct `PUT` artifact upload (< 64 MiB), validate magic bytes & `sha256_pin`,
/// store under `<data_dir>/packs/artifacts/sha256/<hex>`, upsert `pack_artifacts`, and GC old blob.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit inputs keep upload limits and validation transparent"
)]
pub async fn upload_artifact(
    db: &Db,
    data_dir: &Path,
    pack_id: Uuid,
    profile_id: Option<Uuid>,
    os: OsFamily,
    raw_file_name: &str,
    spec: &PackArtifactSpec,
    body: Body,
) -> LabResult<PackArtifactInfo> {
    let file_name = validate_file_name(raw_file_name)?;
    let max_bytes = spec
        .max_bytes
        .min(MAX_DIRECT_UPLOAD_BYTES as u64)
        .min(MAX_PACK_ARTIFACT_BYTES);

    let chunks = body.into_data_stream().map(|res| {
        res.map_err(|e| {
            LabError::invalid(
                format!("upload stream failed: {e}"),
                Some("Retry uploading the artifact file."),
            )
        })
    });

    stage_verify_and_store(
        StageArtifactParams {
            db,
            data_dir,
            pack_id,
            profile_id,
            os,
            source: ArtifactSource::Upload,
            file_name,
            download_url: None,
            spec,
            max_bytes,
            stage_prefix: "up",
        },
        chunks,
        |limit| {
            LabError::invalid(
                format!("uploaded artifact exceeds maximum size of {limit} bytes"),
                Some("Use a smaller file or increase artifact.max_bytes in the pack manifest."),
            )
        },
        || {
            LabError::invalid(
                "uploaded artifact file is empty",
                Some("Select a non-empty installer file."),
            )
        },
    )
    .await
}

/// Resolved local artifact ready to be pushed into the guest run directory.
#[derive(Debug, Clone)]
pub struct ResolvedArtifact {
    pub local_path: PathBuf,
    pub file_name: String,
    pub sha256: String,
    pub guest_cleanup: bool,
    /// Optional non-fatal warning (e.g. stale cache fallback when refresh failed).
    pub warning: Option<String>,
}

/// Look up the effective cached [`PackArtifactInfo`] for `(pack_id, profile, os)`:
/// explicit `profile.os_overrides[os].artifact_id`, then profile-scoped artifact, then pack default.
pub async fn resolve_cached_artifact(
    db: &Db,
    pack_id: Uuid,
    profile: Option<&PackProfile>,
    os: OsFamily,
) -> LabResult<Option<PackArtifactInfo>> {
    let ov = profile.and_then(|p| p.os_overrides.get(os));
    if let Some(aid) = ov.and_then(|o| o.artifact_id) {
        store::get_artifact_by_id(db, aid).await
    } else if let Some(prof) = profile {
        match store::get_profile_artifact(db, prof.id, os).await? {
            Some(a) => Ok(Some(a)),
            None => store::get_pack_artifact(db, pack_id, os).await,
        }
    } else {
        store::get_pack_artifact(db, pack_id, os).await
    }
}

/// Check whether the resolved cached artifact blob is available in the active artifact store
/// (checking R2 via `head()` first in R2 mode, falling back to the local blob file).
pub async fn has_cached_artifact_in_store(
    db: &Db,
    data_dir: &Path,
    artifacts: &dyn crate::artifacts::ArtifactStore,
    pack_id: Uuid,
    profile: Option<&PackProfile>,
    os: OsFamily,
) -> LabResult<bool> {
    let Some(art) = resolve_cached_artifact(db, pack_id, profile, os).await? else {
        return Ok(false);
    };
    if artifacts.backend() == crate::config::ArtifactBackend::R2 {
        let key = crate::artifacts::pack_key(&art.sha256)?;
        if artifacts.head(&key).await?.is_some() {
            return Ok(true);
        }
    }
    Ok(artifact_blob_path(data_dir, &art.sha256).is_file())
}

/// Resolve the effective artifact for installing `manifest` (+ optional `profile`) on `os`,
/// materializing R2-stored blobs locally if needed when `artifacts` is backed by R2 (§9.3).
#[expect(
    clippy::too_many_arguments,
    reason = "explicit inputs mirror resolve_for_install plus optional ArtifactStore"
)]
pub async fn resolve_for_install_with_store(
    db: &Db,
    data_dir: &Path,
    artifacts: &dyn crate::artifacts::ArtifactStore,
    pack_id: Uuid,
    manifest: &PackManifest,
    profile: Option<&PackProfile>,
    os: OsFamily,
    allow_private_downloads: bool,
) -> LabResult<ResolvedArtifact> {
    if artifacts.backend() == crate::config::ArtifactBackend::R2 {
        let cached = resolve_cached_artifact(db, pack_id, profile, os).await?;
        if let Some(ref art) = cached {
            let local_path = artifact_blob_path(data_dir, &art.sha256);
            if !tokio::fs::try_exists(&local_path).await.unwrap_or(false)
                && let Ok(key) = crate::artifacts::pack_key(&art.sha256)
            {
                let _ = artifacts.get_to_local_file(&key, &local_path).await;
            }
        }
    }
    resolve_for_install(
        db,
        data_dir,
        pack_id,
        manifest,
        profile,
        os,
        allow_private_downloads,
    )
    .await
}

/// Resolve the effective artifact for installing `manifest` (+ optional `profile`) on `os`.
///
/// Honors `cache_ttl_hours` for `download` artifacts and falls back to an existing cached blob
/// with a warning if refreshing fails.
pub async fn resolve_for_install(
    db: &Db,
    data_dir: &Path,
    pack_id: Uuid,
    manifest: &PackManifest,
    profile: Option<&PackProfile>,
    os: OsFamily,
    allow_private_downloads: bool,
) -> LabResult<ResolvedArtifact> {
    let os_spec = manifest.os.get(os).ok_or_else(|| {
        LabError::invalid(
            format!(
                "pack '{}' is not configured for {}",
                manifest.slug,
                os_label(os)
            ),
            None,
        )
    })?;
    let art_spec = os_spec.artifact.clone().unwrap_or_default();
    let ov = profile.and_then(|p| p.os_overrides.get(os));

    // Look up existing artifact row: explicit profile artifact_id, then profile override, then pack default.
    let cached = resolve_cached_artifact(db, pack_id, profile, os).await?;

    let effective_source = match ov.and_then(|o| o.artifact_source) {
        Some(explicit) => explicit,
        None if cached
            .as_ref()
            .is_some_and(|a| a.source == ArtifactSource::Upload) =>
        {
            ArtifactSource::Upload
        }
        None => art_spec.default_source,
    };
    let effective_url = ov
        .and_then(|o| o.download_url.clone())
        .or_else(|| art_spec.default_url.clone());

    match effective_source {
        ArtifactSource::None => Err(LabError::invalid(
            format!(
                "pack '{}' install hook requires an artifact for {}, but artifact source is 'none'",
                manifest.slug,
                os_label(os)
            ),
            Some("Upload an artifact or configure a download URL on the pack or profile."),
        )),
        ArtifactSource::Upload => {
            let Some(art) = cached else {
                return Err(LabError::invalid(
                    format!(
                        "no uploaded artifact found for pack '{}' on {}",
                        manifest.slug,
                        os_label(os)
                    ),
                    Some("Upload the installer artifact first."),
                ));
            };
            let local_path = artifact_blob_path(data_dir, &art.sha256);
            if !tokio::fs::try_exists(&local_path).await.unwrap_or(false) {
                return Err(LabError::conflict(
                    format!(
                        "cached artifact blob '{}' is missing from disk",
                        art.file_name
                    ),
                    Some("Re-upload the installer artifact."),
                ));
            }
            Ok(ResolvedArtifact {
                local_path,
                file_name: art.file_name,
                sha256: art.sha256,
                guest_cleanup: art_spec.guest_cleanup,
                warning: None,
            })
        }
        ArtifactSource::Download => {
            let Some(url) = effective_url else {
                // If an uploaded artifact exists even though source is download without URL, fail clearly.
                return Err(LabError::invalid(
                    format!(
                        "pack '{}' has no download URL configured for {}",
                        manifest.slug,
                        os_label(os)
                    ),
                    Some(
                        "Configure default_url in the pack manifest or download_url on the profile.",
                    ),
                ));
            };

            let cached_valid = cached.as_ref().map(|art| {
                let path = artifact_blob_path(data_dir, &art.sha256);
                let exists = path.is_file();
                let url_matches = art.download_url.as_deref() == Some(url.as_str());
                let ttl_secs = i64::from(art_spec.cache_ttl_hours) * 3600;
                let age = (db::now() - art.fetched_at).whole_seconds();
                let fresh = ttl_secs > 0 && age >= 0 && age < ttl_secs;
                (art, path, exists, url_matches, fresh)
            });

            if let Some((art, path, true, true, true)) = cached_valid {
                return Ok(ResolvedArtifact {
                    local_path: path,
                    file_name: art.file_name.clone(),
                    sha256: art.sha256.clone(),
                    guest_cleanup: art_spec.guest_cleanup,
                    warning: None,
                });
            }

            let target_profile_id = if ov.and_then(|o| o.download_url.as_ref()).is_some() {
                profile.map(|p| p.id)
            } else {
                None
            };

            match download_artifact(
                db,
                data_dir,
                pack_id,
                target_profile_id,
                os,
                &url,
                &art_spec,
                allow_private_downloads,
            )
            .await
            {
                Ok(art) => Ok(ResolvedArtifact {
                    local_path: artifact_blob_path(data_dir, &art.sha256),
                    file_name: art.file_name,
                    sha256: art.sha256,
                    guest_cleanup: art_spec.guest_cleanup,
                    warning: None,
                }),
                Err(e) => {
                    // Stale-cache fallback: reuse existing cached copy on disk with warning.
                    if let Some((art, path, true, true, _)) = cached_valid {
                        Ok(ResolvedArtifact {
                            local_path: path,
                            file_name: art.file_name.clone(),
                            sha256: art.sha256.clone(),
                            guest_cleanup: art_spec.guest_cleanup,
                            warning: Some(format!(
                                "Couldn't refresh artifact from {url} ({e}); using cached copy '{}' ({}).",
                                art.file_name,
                                &art.sha256[..12.min(art.sha256.len())]
                            )),
                        })
                    } else {
                        Err(e)
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_checks_and_html_rejection() {
        let mut msi = MSI_MAGIC.to_vec();
        msi.extend_from_slice(b"payload");
        assert!(check_magic(MagicCheck::Msi, "a.msi", &msi).is_ok());
        assert!(check_magic(MagicCheck::Auto, "a.msi", &msi).is_ok());
        assert!(check_magic(MagicCheck::Msi, "a.msi", b"<!DOCTYPE html><html>err").is_err());
        assert!(check_magic(MagicCheck::AnyNonHtml, "a.bin", b"  <html>login").is_err());
        assert!(check_magic(MagicCheck::AnyNonHtml, "a.bin", b"binary-bytes").is_ok());
        assert!(check_magic(MagicCheck::PkgXar, "a.pkg", b"xar!\0\x1c").is_ok());
        assert!(check_magic(MagicCheck::PkgXar, "a.pkg", b"PK\x03\x04").is_err());
        assert!(check_magic(MagicCheck::ElfOrScript, "a.sh", b"#!/bin/sh\necho hi").is_ok());
        assert!(check_magic(MagicCheck::ElfOrScript, "a.bin", b"\x7fELF\x02").is_ok());
        assert!(check_magic(MagicCheck::Zip, "a.zip", b"PK\x03\x04test").is_ok());
        assert!(check_magic(MagicCheck::TarGz, "a.tar.gz", &[0x1f, 0x8b, 0x08]).is_ok());
        assert!(check_magic(MagicCheck::None, "a.html", b"<!DOCTYPE html>").is_ok());
    }
}
