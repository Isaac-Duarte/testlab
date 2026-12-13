//! Cloudflare R2 / S3-compatible [`ArtifactStore`] implementation backed by `object_store >= 0.14.2`
//! (`default-features = false, features = ["aws"]`) on `labd` ONLY (§6.1, §6.4).

use std::path::{Path, PathBuf};
use std::sync::Arc;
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
use object_store::{ClientOptions, ObjectStore as _, ObjectStoreExt as _, PutPayload};
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::{ArtifactByteStream, ArtifactDownload, ArtifactMeta, ArtifactStore, PRESIGNED_URL_TTL};
use crate::config::{ArtifactBackend, ArtifactsConfig};
use crate::db::UploadTargetKind;

/// Maximum multipart parts allowed by Cloudflare R2 / S3.
const MAX_MULTIPART_PARTS: usize = 10_000;

/// Drop-safe cleanup guard ensuring an in-flight R2/S3 multipart upload is aborted if
/// `put_local_file` returns an error or is cancelled/dropped before completion.
struct MultipartAbortGuard {
    client: Arc<AmazonS3>,
    path: ObjPath,
    upload_id: Option<String>,
}

impl MultipartAbortGuard {
    fn disarm(&mut self) {
        self.upload_id = None;
    }

    async fn abort_now(&mut self) {
        if let Some(ref upload_id) = self.upload_id {
            let _ = MultipartStore::abort_multipart(&*self.client, &self.path, upload_id).await;
        }
        self.upload_id = None;
    }
}

impl Drop for MultipartAbortGuard {
    fn drop(&mut self) {
        if let Some(upload_id) = self.upload_id.take() {
            let client = Arc::clone(&self.client);
            let path = self.path.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(30),
                        MultipartStore::abort_multipart(&*client, &path, &upload_id),
                    )
                    .await;
                });
            }
        }
    }
}

/// Cloudflare R2 / S3-compatible central artifact store (`labd` control plane only).
pub struct R2ArtifactStore {
    client: Arc<AmazonS3>,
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

        // object_store defaults to a 30s per-request timeout, which is too short for large R2
        // multipart completions or server-side CopyObject calls (e.g. multi-hundred-MiB packs).
        let client_options = ClientOptions::new()
            .with_allow_http(cfg.allow_http)
            .with_connect_timeout(Duration::from_secs(15))
            .with_timeout(Duration::from_secs(120));

        let client = AmazonS3Builder::new()
            .with_endpoint(endpoint)
            .with_bucket_name(bucket)
            .with_region(region)
            .with_access_key_id(access_key_id)
            .with_secret_access_key(secret_access_key.as_str())
            .with_client_options(client_options)
            // Path-style requests preserve the exact `Welcome.artifact_storage_origin` host
            // (`https://<account_id>.r2.cloudflarestorage.com/<bucket>/<key>`) for both R2 and
            // local S3-compatible mocks.
            .with_virtual_hosted_style_request(false)
            .with_unsigned_payload(true)
            .build()
            .context("failed to initialize R2/S3 object_store client")?;

        Ok(Self {
            client: Arc::new(client),
            storage_origin,
            part_size_bytes: cfg.part_size_bytes(),
        })
    }

    fn obj_path(key: &str) -> LabResult<ObjPath> {
        let normalized = super::validate_object_key(key, false)?;
        ObjPath::parse(normalized).map_err(|e| {
            LabError::invalid(format!("Invalid artifact object key {key:?}: {e}"), None)
        })
    }

    fn list_prefix_path(prefix: &str) -> LabResult<Option<ObjPath>> {
        if prefix.is_empty() {
            return Ok(None);
        }
        let normalized = super::validate_object_key(prefix, true)?;
        ObjPath::parse(normalized).map(Some).map_err(|e| {
            LabError::invalid(format!("Invalid artifact prefix {prefix:?}: {e}"), None)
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
        let parsed = Self::list_prefix_path(prefix)?;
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
        let part_size_u64 = self.part_size_bytes.max(1);
        let part_size = usize::try_from(part_size_u64).unwrap_or(usize::MAX);

        if size <= part_size_u64 {
            let data = tokio::fs::read(src).await.map_err(|e| {
                LabError::backend(format!("Couldn't read {}: {e}", src.display()), None)
            })?;
            let actual_len = data.len() as u64;
            self.client
                .put(&path, PutPayload::from(Bytes::from(data)))
                .await
                .map_err(|e| Self::map_err("put", key, &e))?;
            return Ok(actual_len);
        }

        // Preflight check before creating a billable multipart upload.
        let expected_parts = size.div_ceil(part_size_u64);
        if expected_parts > MAX_MULTIPART_PARTS as u64 {
            return Err(LabError::invalid(
                format!(
                    "File {} ({size} bytes) requires {expected_parts} multipart parts at {part_size_u64}-byte part size, exceeding R2/S3 limit of {MAX_MULTIPART_PARTS}",
                    src.display()
                ),
                None,
            ));
        }

        // Fixed uniform part_size_bytes multipart upload satisfying R2 rule 10048.
        let upload_id = MultipartStore::create_multipart(&*self.client, &path)
            .await
            .map_err(|e| Self::map_err("create_multipart", key, &e))?;
        let mut abort_guard = MultipartAbortGuard {
            client: Arc::clone(&self.client),
            path: path.clone(),
            upload_id: Some(upload_id.clone()),
        };

        let upload_res = async {
            let mut file = tokio::fs::File::open(src).await.map_err(|e| {
                LabError::backend(format!("Couldn't open {}: {e}", src.display()), None)
            })?;
            let mut parts = Vec::new();
            let mut part_idx = 0usize;
            let mut uploaded_bytes = 0u64;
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
                if part_idx >= MAX_MULTIPART_PARTS {
                    return Err(LabError::invalid(
                        format!(
                            "File {} exceeded R2/S3 multipart limit of {MAX_MULTIPART_PARTS} parts while reading",
                            src.display()
                        ),
                        None,
                    ));
                }
                let chunk_len = buf.len() as u64;
                let part = MultipartStore::put_part(
                    &*self.client,
                    &path,
                    &upload_id,
                    part_idx,
                    PutPayload::from(Bytes::from(buf)),
                )
                .await
                .map_err(|e| Self::map_err("put_part", key, &e))?;
                parts.push(part);
                part_idx += 1;
                uploaded_bytes = uploaded_bytes.saturating_add(chunk_len);
            }
            MultipartStore::complete_multipart(&*self.client, &path, &upload_id, parts)
                .await
                .map_err(|e| Self::map_err("complete_multipart", key, &e))?;
            Ok::<u64, LabError>(uploaded_bytes)
        }
        .await;

        match upload_res {
            Ok(uploaded_bytes) => {
                abort_guard.disarm();
                Ok(uploaded_bytes)
            }
            Err(e) => {
                abort_guard.abort_now().await;
                Err(e)
            }
        }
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

    async fn get_stream(&self, key: &str) -> LabResult<Option<(u64, ArtifactByteStream)>> {
        let path = Self::obj_path(key)?;
        let resp = match self.client.get(&path).await {
            Ok(r) => r,
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
            Err(e) => return Err(Self::map_err("get", key, &e)),
        };
        let size = resp.meta.size;
        let stream = resp
            .into_stream()
            .map(|res| res.map_err(|e| std::io::Error::other(e.to_string())));
        Ok(Some((size, Box::pin(stream))))
    }

    async fn create_multipart(&self, key: &str) -> LabResult<String> {
        let path = Self::obj_path(key)?;
        MultipartStore::create_multipart(&*self.client, &path)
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
        MultipartStore::complete_multipart(&*self.client, &path, &upload_id.to_owned(), part_ids)
            .await
            .map_err(|e| Self::map_err("complete_multipart", key, &e))?;

        // §6.1 / §6.4 invariant: verify HeadObject.size == expected_size before promoting DB rows.
        let head = self.head(key).await?.ok_or_else(|| {
            LabError::backend(
                format!("Object {key} not found after completing multipart upload"),
                None,
            )
        })?;
        if head.size_bytes != expected_size {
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
        match MultipartStore::abort_multipart(&*self.client, &path, &upload_id.to_owned()).await {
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

    #[test]
    fn obj_path_and_list_prefix_enforce_shared_key_validation() {
        for bad in [
            "",
            "goldens",
            "goldens/",
            "../evil",
            "goldens/../evil",
            "goldens/.",
            "goldens/./a",
            "goldens/a\0b",
            "goldens/a\nb",
            "goldens/a\rb",
            "goldens/a\\b",
            "/goldens/sha256/abc.qcow2",
        ] {
            assert!(
                R2ArtifactStore::obj_path(bad).is_err(),
                "expected obj_path({bad:?}) to fail"
            );
        }
        assert!(R2ArtifactStore::obj_path("goldens/sha256/abc.qcow2").is_ok());

        // `list_prefix_path` allows empty string and namespace roots, but still rejects traversal
        // and control characters.
        assert!(R2ArtifactStore::list_prefix_path("").unwrap().is_none());
        assert!(
            R2ArtifactStore::list_prefix_path("goldens/")
                .unwrap()
                .is_some()
        );
        assert!(R2ArtifactStore::list_prefix_path("../evil").is_err());
        assert!(R2ArtifactStore::list_prefix_path("goldens/a\0b").is_err());
        assert!(R2ArtifactStore::list_prefix_path("goldens/a\nb").is_err());
    }

    type MultipartMap =
        std::collections::HashMap<String, (String, std::collections::BTreeMap<u32, Vec<u8>>)>;

    #[derive(Clone, Default)]
    struct MiniS3State {
        objects: Arc<tokio::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>>,
        multiparts: Arc<tokio::sync::Mutex<MultipartMap>>,
        created_uploads: Arc<std::sync::atomic::AtomicUsize>,
        aborted_uploads: Arc<tokio::sync::Mutex<Vec<(String, String)>>>,
        abort_notify: Arc<tokio::sync::Notify>,
        put_part_started: Arc<tokio::sync::Notify>,
        block_put_part: Arc<std::sync::atomic::AtomicBool>,
        release_put_part: Arc<tokio::sync::Notify>,
    }

    struct MiniS3Server {
        endpoint: String,
        state: MiniS3State,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for MiniS3Server {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    #[derive(serde::Deserialize)]
    struct MiniS3Query {
        uploads: Option<String>,
        #[serde(rename = "uploadId")]
        upload_id: Option<String>,
        #[serde(rename = "partNumber")]
        part_number: Option<u32>,
    }

    impl MiniS3Server {
        async fn start() -> Self {
            use axum::extract::{Path as AxumPath, Query, State as AxumState};
            use axum::http::{HeaderValue, StatusCode, header};
            use axum::response::{IntoResponse, Response};
            use axum::routing::post;
            use std::sync::atomic::Ordering;

            async fn handle_bucket_post(
                AxumState(st): AxumState<MiniS3State>,
                AxumPath(_bucket): AxumPath<String>,
                body: Bytes,
            ) -> Response {
                use std::fmt::Write as _;

                let text = String::from_utf8_lossy(&body);
                let mut deleted = Vec::new();
                let mut rest = text.as_ref();
                while let Some(start) = rest.find("<Key>") {
                    rest = &rest[start + 5..];
                    let Some(end) = rest.find("</Key>") else {
                        break;
                    };
                    let key = rest[..end].to_owned();
                    rest = &rest[end + 6..];
                    st.objects.lock().await.remove(&key);
                    deleted.push(key);
                }

                let mut xml = String::from(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                     <DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
                );
                for k in deleted {
                    let _ = write!(xml, "<Deleted><Key>{k}</Key></Deleted>");
                }
                xml.push_str("</DeleteResult>");
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "application/xml")],
                    xml,
                )
                    .into_response()
            }

            async fn handle_post(
                AxumState(st): AxumState<MiniS3State>,
                AxumPath((bucket, key)): AxumPath<(String, String)>,
                Query(q): Query<MiniS3Query>,
            ) -> Response {
                if q.uploads.is_some() {
                    let seq = st.created_uploads.fetch_add(1, Ordering::SeqCst) + 1;
                    let upload_id = format!("up-{seq}");
                    st.multiparts.lock().await.insert(
                        upload_id.clone(),
                        (key.clone(), std::collections::BTreeMap::new()),
                    );
                    let xml = format!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                         <InitiateMultipartUploadResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                           <Bucket>{bucket}</Bucket>\
                           <Key>{key}</Key>\
                           <UploadId>{upload_id}</UploadId>\
                         </InitiateMultipartUploadResult>"
                    );
                    return (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "application/xml")],
                        xml,
                    )
                        .into_response();
                }
                if let Some(upload_id) = q.upload_id {
                    let Some((mp_key, parts)) = st.multiparts.lock().await.remove(&upload_id)
                    else {
                        return StatusCode::NOT_FOUND.into_response();
                    };
                    if mp_key != key {
                        return StatusCode::BAD_REQUEST.into_response();
                    }
                    let mut full = Vec::new();
                    for (_, chunk) in parts {
                        full.extend_from_slice(&chunk);
                    }
                    st.objects.lock().await.insert(key.clone(), full);
                    let xml = format!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                         <CompleteMultipartUploadResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                           <Location>/{bucket}/{key}</Location>\
                           <Bucket>{bucket}</Bucket>\
                           <Key>{key}</Key>\
                           <ETag>\"complete-etag\"</ETag>\
                         </CompleteMultipartUploadResult>"
                    );
                    return (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "application/xml")],
                        xml,
                    )
                        .into_response();
                }
                StatusCode::BAD_REQUEST.into_response()
            }

            async fn handle_put(
                AxumState(st): AxumState<MiniS3State>,
                AxumPath((_bucket, key)): AxumPath<(String, String)>,
                Query(q): Query<MiniS3Query>,
                body: Bytes,
            ) -> Response {
                if let (Some(upload_id), Some(part_num)) = (q.upload_id, q.part_number) {
                    if st.block_put_part.load(Ordering::SeqCst) {
                        st.put_part_started.notify_one();
                        st.release_put_part.notified().await;
                    }
                    let mut mps = st.multiparts.lock().await;
                    let Some((mp_key, parts)) = mps.get_mut(&upload_id) else {
                        return StatusCode::NOT_FOUND.into_response();
                    };
                    if *mp_key != key {
                        return StatusCode::BAD_REQUEST.into_response();
                    }
                    parts.insert(part_num, body.to_vec());
                    let mut resp = StatusCode::OK.into_response();
                    if let Ok(v) = HeaderValue::from_str(&format!("\"etag-{part_num}\"")) {
                        resp.headers_mut().insert(header::ETAG, v);
                    }
                    return resp;
                }
                st.objects.lock().await.insert(key, body.to_vec());
                let mut resp = StatusCode::OK.into_response();
                resp.headers_mut()
                    .insert(header::ETAG, HeaderValue::from_static("\"put-etag\""));
                resp
            }

            async fn handle_head(
                AxumState(st): AxumState<MiniS3State>,
                AxumPath((_bucket, key)): AxumPath<(String, String)>,
            ) -> Response {
                let objs = st.objects.lock().await;
                let Some(data) = objs.get(&key) else {
                    return StatusCode::NOT_FOUND.into_response();
                };
                let mut resp = StatusCode::OK.into_response();
                if let Ok(v) = HeaderValue::from_str(&data.len().to_string()) {
                    resp.headers_mut().insert(header::CONTENT_LENGTH, v);
                }
                resp.headers_mut()
                    .insert(header::ETAG, HeaderValue::from_static("\"complete-etag\""));
                resp
            }

            async fn handle_delete(
                AxumState(st): AxumState<MiniS3State>,
                AxumPath((_bucket, key)): AxumPath<(String, String)>,
                Query(q): Query<MiniS3Query>,
            ) -> Response {
                if let Some(upload_id) = q.upload_id {
                    st.multiparts.lock().await.remove(&upload_id);
                    st.aborted_uploads.lock().await.push((key, upload_id));
                    st.abort_notify.notify_one();
                    return StatusCode::NO_CONTENT.into_response();
                }
                st.objects.lock().await.remove(&key);
                StatusCode::NO_CONTENT.into_response()
            }

            let state = MiniS3State::default();
            let app = axum::Router::new()
                .route("/{bucket}", post(handle_bucket_post))
                .route(
                    "/{bucket}/{*key}",
                    post(handle_post)
                        .put(handle_put)
                        .head(handle_head)
                        .delete(handle_delete),
                )
                .with_state(state.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let task = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            Self {
                endpoint: format!("http://{addr}"),
                state,
                task,
            }
        }

        fn store(&self, part_size_bytes: u64) -> R2ArtifactStore {
            let cfg = ArtifactsConfig {
                backend: ArtifactBackend::R2,
                endpoint: Some(self.endpoint.clone()),
                bucket: Some("test-bucket".into()),
                region: "auto".into(),
                access_key_id: Some("AKIAEXAMPLE".into()),
                secret_access_key: Some("secret-example-key".into()),
                secret_access_key_file: None,
                allow_http: true,
                test_part_size_bytes: Some(part_size_bytes),
            };
            R2ArtifactStore::from_config(&cfg).unwrap()
        }
    }

    #[tokio::test]
    async fn put_local_file_preflight_rejects_exceeding_max_multipart_parts() {
        let s3 = MiniS3Server::start().await;
        let store = s3.store(1024);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("huge.qcow2");
        // Sparse file requiring MAX_MULTIPART_PARTS + 1 parts at 1 KiB part size.
        let f = std::fs::File::create(&file).unwrap();
        f.set_len((MAX_MULTIPART_PARTS as u64) * 1024 + 1).unwrap();

        let key = format!("goldens/sha256/{}.qcow2", "a".repeat(64));
        let err = store
            .put_local_file(&key, &file)
            .await
            .expect_err("file exceeding MAX_MULTIPART_PARTS must fail preflight");
        assert!(matches!(err, LabError::Invalid { .. }), "got {err:?}");
        assert_eq!(
            s3.state
                .created_uploads
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "must reject before creating a multipart upload"
        );
    }

    #[tokio::test]
    async fn put_local_file_cancellation_aborts_in_flight_multipart_upload() {
        let s3 = MiniS3Server::start().await;
        s3.state
            .block_put_part
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let store = s3.store(4096);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("multi.qcow2");
        std::fs::write(&file, vec![0x5a_u8; 4096 * 2 + 128]).unwrap();

        let key = format!("goldens/sha256/{}.qcow2", "b".repeat(64));
        {
            let put_fut = store.put_local_file(&key, &file);
            tokio::pin!(put_fut);

            // Poll until the mock S3 server has accepted create_multipart and entered put_part.
            tokio::select! {
                _ = &mut put_fut => panic!("put_local_file should still be blocked in put_part"),
                () = s3.state.put_part_started.notified() => {}
            }
            // Leaving this block drops the pinned future mid-upload; MultipartAbortGuard must
            // abort the active multipart upload.
        }
        s3.state.release_put_part.notify_waiters();

        tokio::time::timeout(Duration::from_secs(5), s3.state.abort_notify.notified())
            .await
            .expect("MultipartAbortGuard must abort in-flight multipart upload on drop");
        let aborted = s3.state.aborted_uploads.lock().await;
        assert_eq!(aborted.len(), 1);
        assert_eq!(aborted[0].0, key);
    }

    #[tokio::test]
    async fn complete_multipart_enforces_expected_size_even_when_zero() {
        let s3 = MiniS3Server::start().await;
        let store = s3.store(4096);
        let key = format!("goldens/sha256/{}.qcow2", "c".repeat(64));

        let upload_id = store.create_multipart(&key).await.unwrap();
        let path = R2ArtifactStore::obj_path(&key).unwrap();
        let part = MultipartStore::put_part(
            &*store.client,
            &path,
            &upload_id,
            0,
            PutPayload::from(Bytes::from_static(b"non-empty-payload")),
        )
        .await
        .unwrap();

        let err = store
            .complete_multipart(
                &key,
                &upload_id,
                &[CompletedPart {
                    part_number: 1,
                    etag: part.content_id,
                }],
                0,
            )
            .await
            .expect_err("expected_size == 0 must reject non-empty completed object");
        assert!(matches!(err, LabError::Invalid { .. }), "got {err:?}");
        assert!(
            err.to_string().contains("size mismatch"),
            "unexpected error: {err}"
        );
        // Mismatched object must be deleted immediately.
        assert!(
            !s3.state.objects.lock().await.contains_key(&key),
            "mismatched object must be deleted after size check failure"
        );
    }
}
