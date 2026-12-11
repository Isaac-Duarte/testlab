//! Cloudflare R2 / S3-compatible [`ArtifactStore`] implementation backed by `object_store >= 0.14.2`
//! (`default-features = false, features = ["aws"]`) on `labd` ONLY (§6.1, §6.4).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, bail};
use async_trait::async_trait;
use axum::body::Bytes;
use futures_util::StreamExt as _;
use lab_core::{CompletedPart, LabError, LabResult};
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::multipart::{MultipartStore, PartId};
use object_store::path::Path as ObjPath;
use object_store::signer::{Method as SignMethod, SignedUrlOptions, Signer};
use object_store::{ObjectStore as _, ObjectStoreExt as _, PutPayload};
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::{ArtifactDownload, ArtifactMeta, ArtifactStore, PRESIGNED_URL_TTL};
use crate::config::{ArtifactBackend, ArtifactsConfig};
use crate::db::UploadTargetKind;

/// Maximum multipart parts allowed by Cloudflare R2 / S3.
const MAX_MULTIPART_PARTS: usize = 10_000;

/// Cloudflare R2 / S3-compatible central artifact store (`labd` control plane only).
pub struct R2ArtifactStore {
    client: AmazonS3,
    storage_origin: String,
    part_size_bytes: u64,
}

impl R2ArtifactStore {
    /// Construct an [`R2ArtifactStore`] from validated `[artifacts]` config.
    pub fn from_config(cfg: &ArtifactsConfig) -> anyhow::Result<Self> {
        let endpoint = cfg
            .endpoint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("artifacts.endpoint is required for R2 backend"))?;
        let bucket = cfg
            .bucket
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("artifacts.bucket is required for R2 backend"))?;
        let access_key_id = cfg
            .access_key_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("artifacts.access_key_id is required for R2 backend"))?;
        let secret_access_key = cfg.resolve_secret_access_key()?.ok_or_else(|| {
            anyhow::anyhow!("artifacts secret_access_key is required for R2 backend")
        })?;
        let storage_origin = cfg.storage_origin().ok_or_else(|| {
            anyhow::anyhow!("could not derive storage origin from artifacts.endpoint {endpoint:?}")
        })?;
        let region = cfg.region.trim();
        if region.is_empty() {
            bail!("artifacts.region must not be empty");
        }

        let client = AmazonS3Builder::new()
            .with_endpoint(endpoint)
            .with_bucket_name(bucket)
            .with_region(region)
            .with_access_key_id(access_key_id)
            .with_secret_access_key(secret_access_key.as_str())
            .with_allow_http(cfg.allow_http)
            // Path-style requests preserve the exact `Welcome.artifact_storage_origin` host
            // (`https://<account_id>.r2.cloudflarestorage.com/<bucket>/<key>`) for both R2 and
            // local S3-compatible mocks.
            .with_virtual_hosted_style_request(false)
            .with_unsigned_payload(true)
            .build()
            .context("failed to initialize R2/S3 object_store client")?;

        Ok(Self {
            client,
            storage_origin,
            part_size_bytes: cfg.part_size_bytes(),
        })
    }

    fn obj_path(key: &str) -> LabResult<ObjPath> {
        let trimmed = key.trim().trim_start_matches('/');
        if trimmed.is_empty() || trimmed.contains("..") {
            return Err(LabError::invalid(
                format!("Invalid artifact object key {key:?}"),
                None,
            ));
        }
        ObjPath::parse(trimmed).map_err(|e| {
            LabError::invalid(format!("Invalid artifact object key {key:?}: {e}"), None)
        })
    }

    fn map_err(op: &str, key: &str, err: &object_store::Error) -> LabError {
        LabError::backend(
            format!("R2/S3 {op} failed for {key}: {err}"),
            Some("Check [artifacts] R2 credentials, endpoint, bucket, and network connectivity."),
        )
    }
}

#[async_trait]
impl ArtifactStore for R2ArtifactStore {
    fn backend(&self) -> ArtifactBackend {
        ArtifactBackend::R2
    }

    fn storage_origin(&self) -> Option<String> {
        Some(self.storage_origin.clone())
    }

    async fn head(&self, key: &str) -> LabResult<Option<ArtifactMeta>> {
        let path = Self::obj_path(key)?;
        match self.client.head(&path).await {
            Ok(meta) => Ok(Some(ArtifactMeta {
                key: meta.location.to_string(),
                size_bytes: meta.size,
            })),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(Self::map_err("head", key, &e)),
        }
    }

    async fn delete(&self, key: &str) -> LabResult<()> {
        let path = Self::obj_path(key)?;
        match self.client.delete(&path).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(e) => Err(Self::map_err("delete", key, &e)),
        }
    }

    async fn copy(&self, from: &str, to: &str) -> LabResult<()> {
        let src = Self::obj_path(from)?;
        let dst = Self::obj_path(to)?;
        self.client
            .copy(&src, &dst)
            .await
            .map_err(|e| Self::map_err("copy", to, &e))
    }

    async fn list(&self, prefix: &str) -> LabResult<Vec<ArtifactMeta>> {
        let trimmed = prefix.trim().trim_start_matches('/');
        let parsed = if trimmed.is_empty() {
            None
        } else {
            Some(Self::obj_path(trimmed)?)
        };
        let mut stream = self.client.list(parsed.as_ref());
        let mut out = Vec::new();
        while let Some(item) = stream.next().await {
            let meta = item.map_err(|e| Self::map_err("list", prefix, &e))?;
            out.push(ArtifactMeta {
                key: meta.location.to_string(),
                size_bytes: meta.size,
            });
        }
        Ok(out)
    }

    async fn download_action(&self, key: &str) -> LabResult<ArtifactDownload> {
        let path = Self::obj_path(key)?;
        let url = self
            .client
            .signed_url(SignMethod::GET, &path, PRESIGNED_URL_TTL)
            .await
            .map_err(|e| Self::map_err("presign GET", key, &e))?;
        let expires_at =
            OffsetDateTime::now_utc() + time::Duration::seconds(PRESIGNED_URL_TTL.as_secs() as i64);
        Ok(ArtifactDownload::PresignedRedirect {
            url: url.into(),
            expires_at,
        })
    }

    async fn put_local_file(&self, key: &str, src: &Path) -> LabResult<u64> {
        let path = Self::obj_path(key)?;
        let meta = tokio::fs::metadata(src).await.map_err(|e| {
            LabError::backend(format!("Couldn't stat {}: {e}", src.display()), None)
        })?;
        let size = meta.len();
        let part_size = self.part_size_bytes.max(1) as usize;

        if size <= part_size as u64 {
            let data = tokio::fs::read(src).await.map_err(|e| {
                LabError::backend(format!("Couldn't read {}: {e}", src.display()), None)
            })?;
            self.client
                .put(&path, PutPayload::from(Bytes::from(data)))
                .await
                .map_err(|e| Self::map_err("put", key, &e))?;
            return Ok(size);
        }

        // Fixed uniform part_size_bytes multipart upload satisfying R2 rule 10048.
        let upload_id = MultipartStore::create_multipart(&self.client, &path)
            .await
            .map_err(|e| Self::map_err("create_multipart", key, &e))?;

        let upload_res = async {
            let mut file = tokio::fs::File::open(src).await.map_err(|e| {
                LabError::backend(format!("Couldn't open {}: {e}", src.display()), None)
            })?;
            let mut parts = Vec::new();
            let mut part_idx = 0usize;
            loop {
                let mut buf = Vec::with_capacity(part_size);
                let mut remaining = part_size;
                while remaining > 0 {
                    let prev_len = buf.len();
                    buf.resize(prev_len + remaining.min(256 * 1024), 0);
                    let n = file.read(&mut buf[prev_len..]).await.map_err(|e| {
                        LabError::backend(format!("Couldn't read {}: {e}", src.display()), None)
                    })?;
                    buf.truncate(prev_len + n);
                    if n == 0 {
                        break;
                    }
                    remaining -= n;
                }
                if buf.is_empty() {
                    break;
                }
                let part = MultipartStore::put_part(
                    &self.client,
                    &path,
                    &upload_id,
                    part_idx,
                    PutPayload::from(Bytes::from(buf)),
                )
                .await
                .map_err(|e| Self::map_err("put_part", key, &e))?;
                parts.push(part);
                part_idx += 1;
            }
            MultipartStore::complete_multipart(&self.client, &path, &upload_id, parts)
                .await
                .map_err(|e| Self::map_err("complete_multipart", key, &e))?;
            Ok::<(), LabError>(())
        }
        .await;

        if let Err(e) = upload_res {
            let _ = MultipartStore::abort_multipart(&self.client, &path, &upload_id).await;
            return Err(e);
        }
        Ok(size)
    }

    async fn get_to_local_file(&self, key: &str, dest: &Path) -> LabResult<u64> {
        let path = Self::obj_path(key)?;
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                LabError::backend(format!("Couldn't create {}: {e}", parent.display()), None)
            })?;
        }
        let part = dest.with_extension("r2.part");
        let resp = self
            .client
            .get(&path)
            .await
            .map_err(|e| Self::map_err("get", key, &e))?;
        let mut stream = resp.into_stream();
        let copy_res = async {
            let mut file = tokio::fs::File::create(&part).await.map_err(|e| {
                LabError::backend(format!("Couldn't create {}: {e}", part.display()), None)
            })?;
            let mut total = 0u64;
            while let Some(chunk) = stream.next().await {
                let bytes = chunk.map_err(|e| Self::map_err("get stream", key, &e))?;
                total = total.saturating_add(bytes.len() as u64);
                file.write_all(&bytes).await.map_err(|e| {
                    LabError::backend(format!("Couldn't write {}: {e}", part.display()), None)
                })?;
            }
            file.sync_all().await.map_err(|e| {
                LabError::backend(format!("Couldn't fsync {}: {e}", part.display()), None)
            })?;
            tokio::fs::rename(&part, dest).await.map_err(|e| {
                LabError::backend(format!("Couldn't promote {}: {e}", dest.display()), None)
            })?;
            Ok::<u64, LabError>(total)
        }
        .await;
        if copy_res.is_err() {
            let _ = tokio::fs::remove_file(&part).await;
        }
        copy_res
    }

    async fn create_multipart(&self, key: &str) -> LabResult<String> {
        let path = Self::obj_path(key)?;
        MultipartStore::create_multipart(&self.client, &path)
            .await
            .map_err(|e| Self::map_err("create_multipart", key, &e))
    }

    async fn presign_upload_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: u32,
        expires_in: Duration,
    ) -> LabResult<String> {
        if part_number == 0 || (part_number as usize) > MAX_MULTIPART_PARTS {
            return Err(LabError::invalid(
                format!(
                    "part_number must be between 1 and {MAX_MULTIPART_PARTS} (got {part_number})"
                ),
                None,
            ));
        }
        let path = Self::obj_path(key)?;
        let opts = SignedUrlOptions::default().with_query([
            ("partNumber", part_number.to_string()),
            ("uploadId", upload_id.to_owned()),
        ]);
        let url = self
            .client
            .signed_url_opts(SignMethod::PUT, &path, expires_in, &opts)
            .await
            .map_err(|e| Self::map_err("presign UploadPart", key, &e))?;
        Ok(url.into())
    }

    async fn complete_multipart(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[CompletedPart],
        expected_size: u64,
    ) -> LabResult<u64> {
        if parts.is_empty() || parts.len() > MAX_MULTIPART_PARTS {
            return Err(LabError::invalid(
                format!(
                    "Multipart completion requires 1..={MAX_MULTIPART_PARTS} parts (got {})",
                    parts.len()
                ),
                None,
            ));
        }
        let mut sorted: Vec<&CompletedPart> = parts.iter().collect();
        sorted.sort_by_key(|p| p.part_number);
        let mut part_ids = Vec::with_capacity(sorted.len());
        for (idx, part) in sorted.iter().enumerate() {
            let expected_num = (idx + 1) as u32;
            if part.part_number != expected_num {
                return Err(LabError::invalid(
                    format!(
                        "Multipart parts must be contiguous 1..={} (expected part {expected_num}, got {})",
                        sorted.len(),
                        part.part_number
                    ),
                    None,
                ));
            }
            let etag = part.etag.trim();
            if etag.is_empty() {
                return Err(LabError::invalid(
                    format!("Missing ETag for part {}", part.part_number),
                    None,
                ));
            }
            part_ids.push(PartId {
                content_id: etag.to_owned(),
            });
        }

        let path = Self::obj_path(key)?;
        MultipartStore::complete_multipart(&self.client, &path, &upload_id.to_owned(), part_ids)
            .await
            .map_err(|e| Self::map_err("complete_multipart", key, &e))?;

        // §6.1 / §6.4 invariant: verify HeadObject.size == expected_size before promoting DB rows.
        let head = self.head(key).await?.ok_or_else(|| {
            LabError::backend(
                format!("Object {key} not found after completing multipart upload"),
                None,
            )
        })?;
        if expected_size > 0 && head.size_bytes != expected_size {
            let _ = self.delete(key).await;
            return Err(LabError::invalid(
                format!(
                    "Uploaded object {key} size mismatch: HeadObject reported {} bytes, expected {expected_size} bytes",
                    head.size_bytes
                ),
                Some("Retry the upload so all uniform 64 MiB parts complete cleanly."),
            ));
        }
        Ok(head.size_bytes)
    }

    async fn abort_multipart(&self, key: &str, upload_id: &str) -> LabResult<()> {
        let path = Self::obj_path(key)?;
        match MultipartStore::abort_multipart(&self.client, &path, &upload_id.to_owned()).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(e) => Err(Self::map_err("abort_multipart", key, &e)),
        }
    }

    fn local_path(&self, _key: &str) -> Option<PathBuf> {
        None
    }

    fn staging_dir(&self, _target_kind: UploadTargetKind) -> LabResult<PathBuf> {
        Err(LabError::unsupported(
            "LocalFS staging directories are not used in R2 artifact mode",
        ))
    }

    async fn promote_staging(
        &self,
        _staging_path: &Path,
        _key: &str,
        _read_only: bool,
    ) -> LabResult<PathBuf> {
        Err(LabError::unsupported(
            "LocalFS staging promotion is not used in R2 artifact mode",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn presigns_get_and_upload_part_urls_with_expected_origin_and_query() {
        let cfg = ArtifactsConfig {
            backend: ArtifactBackend::R2,
            endpoint: Some("https://acct123.r2.cloudflarestorage.com".into()),
            bucket: Some("testlab-artifacts".into()),
            region: "auto".into(),
            access_key_id: Some("AKIAEXAMPLE".into()),
            secret_access_key: Some("secret-example-key".into()),
            secret_access_key_file: None,
            allow_http: false,
            test_part_size_bytes: None,
        };
        let store = R2ArtifactStore::from_config(&cfg).unwrap();
        assert_eq!(store.backend(), ArtifactBackend::R2);
        assert_eq!(
            store.storage_origin().as_deref(),
            Some("https://acct123.r2.cloudflarestorage.com")
        );

        let key = format!("goldens/sha256/{}.qcow2", "a".repeat(64));
        let ArtifactDownload::PresignedRedirect { url, .. } =
            store.download_action(&key).await.unwrap()
        else {
            panic!("expected PresignedRedirect");
        };
        let parsed = reqwest::Url::parse(&url).unwrap();
        assert_eq!(parsed.scheme(), "https");
        assert_eq!(parsed.host_str(), Some("acct123.r2.cloudflarestorage.com"));
        assert!(parsed.path().contains("/testlab-artifacts/goldens/sha256/"));
        let query: std::collections::HashMap<_, _> = parsed.query_pairs().collect();
        assert_eq!(
            query.get("X-Amz-Algorithm").map(AsRef::as_ref),
            Some("AWS4-HMAC-SHA256")
        );
        assert_eq!(query.get("X-Amz-Expires").map(AsRef::as_ref), Some("900"));
        assert!(query.contains_key("X-Amz-Signature"));

        let part_url = store
            .presign_upload_part(&key, "up-123", 3, PRESIGNED_URL_TTL)
            .await
            .unwrap();
        let part_parsed = reqwest::Url::parse(&part_url).unwrap();
        assert_eq!(
            part_parsed.host_str(),
            Some("acct123.r2.cloudflarestorage.com")
        );
        let part_query: std::collections::HashMap<_, _> = part_parsed.query_pairs().collect();
        assert_eq!(part_query.get("partNumber").map(AsRef::as_ref), Some("3"));
        assert_eq!(
            part_query.get("uploadId").map(AsRef::as_ref),
            Some("up-123")
        );
        assert!(part_query.contains_key("X-Amz-Signature"));
    }

    #[test]
    fn r2_from_config_fails_fast_on_missing_secret_access_key_file() {
        let cfg = ArtifactsConfig {
            backend: ArtifactBackend::R2,
            endpoint: Some("https://acct123.r2.cloudflarestorage.com".into()),
            bucket: Some("testlab-artifacts".into()),
            region: "auto".into(),
            access_key_id: Some("AKIA_TEST_KEY".into()),
            secret_access_key: None,
            secret_access_key_file: Some(PathBuf::from("/nonexistent/r2-secret-key")),
            allow_http: false,
            test_part_size_bytes: None,
        };
        let err = R2ArtifactStore::from_config(&cfg)
            .err()
            .expect("missing secret_access_key_file must fail fast");
        assert!(
            err.to_string().contains("secret_access_key_file")
                || err.to_string().contains("/nonexistent/r2-secret-key"),
            "unexpected error: {err}"
        );
    }
}
