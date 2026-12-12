//! Streaming downloads with SHA-256 verification and resume, and hashing of local files.
//! Progress goes through the job (`JobCtx::update`), at most about once a second.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use lab_core::{LabError, LabResult};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::catalog::find_checksum;
use crate::jobs::JobCtx;

const TICK: Duration = Duration::from_secs(1);
/// Maximum size accepted for a remote checksum manifest (`sha256_url`), preventing unbounded memory use.
const MAX_CHECKSUM_BODY_BYTES: usize = 1024 * 1024;
/// How often chunked downloads (without `Content-Length`) re-check available disk headroom.
const CHUNKED_ROOM_CHECK_INTERVAL: u64 = 64 << 20;

pub fn human_bytes(n: u64) -> String {
    const GB: f64 = 1e9;
    const MB: f64 = 1e6;
    let f = n as f64;
    if f >= GB {
        format!("{:.1} GB", f / GB)
    } else {
        format!("{:.0} MB", (f / MB).max(if n > 0 { 1.0 } else { 0.0 }))
    }
}

/// Reports "`<verb> <what> (x of y)`" with progress and ETA, throttled.
struct Reporter<'a> {
    ctx: &'a JobCtx,
    verb: &'a str,
    what: &'a str,
    started: Instant,
    start_bytes: u64,
    last: Option<Instant>,
}

impl<'a> Reporter<'a> {
    fn new(ctx: &'a JobCtx, verb: &'a str, what: &'a str, start_bytes: u64) -> Self {
        Reporter {
            ctx,
            verb,
            what,
            started: Instant::now(),
            start_bytes,
            last: None,
        }
    }

    async fn tick(&mut self, done: u64, total: Option<u64>, force: bool) -> LabResult<()> {
        if !force && self.last.is_some_and(|l| l.elapsed() < TICK) {
            return Ok(());
        }
        self.last = Some(Instant::now());
        let (msg, progress, eta) = match total.filter(|t| *t > 0) {
            Some(t) => {
                let rate = (done.saturating_sub(self.start_bytes)) as f64
                    / self.started.elapsed().as_secs_f64().max(0.001);
                let eta = (rate > 0.0).then(|| ((t.saturating_sub(done)) as f64 / rate) as u64);
                (
                    format!(
                        "{} {} ({} of {})",
                        self.verb,
                        self.what,
                        human_bytes(done),
                        human_bytes(t)
                    ),
                    Some(done as f32 / t as f32),
                    eta,
                )
            }
            None => (
                format!("{} {} ({})", self.verb, self.what, human_bytes(done)),
                None,
                None,
            ),
        };
        self.ctx.update_eta(msg, progress, eta).await
    }
}

/// SHA-256 of a file, reporting progress as `"Checking <what>"`.
pub async fn hash_file(ctx: Option<&JobCtx>, path: &Path, what: &str) -> LabResult<(u64, String)> {
    let mut f = tokio::fs::File::open(path).await.map_err(|e| {
        LabError::invalid(
            format!("can't read {}: {e}", path.display()),
            Some("Check the path, and that the file is readable by the user labd runs as."),
        )
    })?;
    let total = f.metadata().await.map(|m| m.len()).ok();
    let mut rep = ctx.map(|c| Reporter::new(c, "Checking", what, 0));
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 4 << 20];
    let mut done = 0u64;
    loop {
        let n = f.read(&mut buf).await.map_err(|e| {
            LabError::backend(format!("reading {} failed: {e}", path.display()), None)
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        done += n as u64;
        if let Some(r) = rep.as_mut() {
            r.tick(done, total, false).await?;
        }
    }
    Ok((done, hex::encode(hasher.finalize())))
}

pub fn client() -> LabResult<reqwest::Client> {
    client_with_policy(false)
}

pub(crate) fn client_with_policy(allow_private: bool) -> LabResult<reqwest::Client> {
    crate::ssrf::build_download_client(
        allow_private,
        Duration::from_secs(20),
        Duration::from_secs(60),
    )
}

/// The size the server announces for `url` (a quick HEAD request), if it says.
pub async fn content_length(client: &reqwest::Client, url: &str) -> Option<u64> {
    let resp = tokio::time::timeout(Duration::from_secs(8), client.head(url).send())
        .await
        .ok()?
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.headers()
        .get(reqwest::header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

fn net_err(what: &str, e: &reqwest::Error) -> LabError {
    LabError::backend(
        format!("downloading {what} failed: {e}"),
        Some(
            "Check the host's internet connection, then start the download again; it resumes where it stopped.",
        ),
    )
}

/// The expected hash: the catalog's `sha256`, or the `file` line of the list at `sha256_url`.
pub async fn expected_sha256(
    client: &reqwest::Client,
    sha256: Option<&str>,
    sha256_url: Option<&str>,
    file: &str,
) -> LabResult<Option<String>> {
    if let Some(h) = sha256 {
        return Ok(Some(h.trim().to_ascii_lowercase()));
    }
    let Some(url) = sha256_url else {
        return Ok(None);
    };
    let resp = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| net_err("the checksum list", &e))?;
    if let Some(len) = resp.content_length()
        && len > MAX_CHECKSUM_BODY_BYTES as u64
    {
        return Err(LabError::backend(
            format!(
                "the checksum list at {url} ({len} bytes) exceeds the {MAX_CHECKSUM_BODY_BYTES}-byte limit"
            ),
            Some("Check the sha256_url in catalog.toml."),
        ));
    }
    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| net_err("the checksum list", &e))?;
        if buf.len().saturating_add(chunk.len()) > MAX_CHECKSUM_BODY_BYTES {
            return Err(LabError::backend(
                format!(
                    "the checksum list at {url} exceeded the {MAX_CHECKSUM_BODY_BYTES}-byte limit"
                ),
                Some("Check the sha256_url in catalog.toml."),
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    let list = String::from_utf8(buf).map_err(|e| {
        LabError::backend(
            format!("the checksum list at {url} is not valid UTF-8: {e}"),
            Some("Check the sha256_url in catalog.toml."),
        )
    })?;
    find_checksum(&list, file).map(Some).ok_or_else(|| {
        LabError::backend(
            format!("the checksum list at {url} has no entry for {file}"),
            Some("The publisher may have renamed the file. Ask an admin to update catalog.toml."),
        )
    })
}

pub fn mismatch(what: &str, expected: &str, got: &str) -> LabError {
    LabError::backend(
        format!(
            "{what} is damaged or isn't the file Testlab expects: its SHA-256 checksum is {got}, \
             but it should be {expected}"
        ),
        Some(
            "Start the download again (the damaged file was removed). If it fails the same way, \
             the publisher has probably released a new version: ask an admin to update catalog.toml.",
        ),
    )
}

/// Download `url` to `dest` (via `dest.part`, resumed if present), verify it, and rename it
/// into place. Returns (size, sha256). `room(bytes still to fetch)` is asked before
/// anything is written, once the server has said how big the file is, and periodically
/// during chunked transfers without `Content-Length`.
pub async fn download(
    ctx: &JobCtx,
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    what: &str,
    expected: Option<&str>,
    room: &(dyn Fn(u64) -> LabResult<()> + Send + Sync),
) -> LabResult<(u64, String)> {
    download_with_room_interval(
        ctx,
        client,
        url,
        dest,
        what,
        expected,
        room,
        CHUNKED_ROOM_CHECK_INTERVAL,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper adds configurable room-check interval for deterministic tests"
)]
async fn download_with_room_interval(
    ctx: &JobCtx,
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    what: &str,
    expected: Option<&str>,
    room: &(dyn Fn(u64) -> LabResult<()> + Send + Sync),
    room_check_interval: u64,
) -> LabResult<(u64, String)> {
    let part: PathBuf = {
        let mut p = dest.as_os_str().to_owned();
        p.push(".part");
        p.into()
    };
    if let Some(d) = dest.parent() {
        tokio::fs::create_dir_all(d)
            .await
            .map_err(|e| LabError::backend(format!("can't create {}: {e}", d.display()), None))?;
    }
    // Resume: hash what's already there, then ask for the rest.
    let mut hasher = Sha256::new();
    let mut have = 0u64;
    match tokio::fs::File::open(&part).await {
        Ok(mut f) => {
            ctx.update(format!("Resuming the download of {what}"), None)
                .await?;
            let mut buf = vec![0u8; 4 << 20];
            loop {
                let n = f.read(&mut buf).await.map_err(|e| {
                    LabError::backend(
                        format!("reading partial download {} failed: {e}", part.display()),
                        Some(
                            "Check disk health or remove the partial file and start the download again.",
                        ),
                    )
                })?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                have = have.checked_add(n as u64).ok_or_else(|| {
                    LabError::backend(
                        format!("partial download {} size overflowed", part.display()),
                        None,
                    )
                })?;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(LabError::backend(
                format!("can't open partial download {}: {e}", part.display()),
                Some("Check permissions on the host's images folder."),
            ));
        }
    }
    let mut req = client.get(url);
    if have > 0 {
        req = req.header(reqwest::header::RANGE, format!("bytes={have}-"));
    }
    let resp = req.send().await.map_err(|e| net_err(what, &e))?;
    let status = resp.status();
    let resumed = status == reqwest::StatusCode::PARTIAL_CONTENT && have > 0;
    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
        // Nothing left to fetch: the earlier attempt got the whole file but stopped before
        // renaming it. Accept it if it verifies.
        let got = hex::encode(hasher.clone().finalize());
        if expected.is_some_and(|e| e.eq_ignore_ascii_case(&got)) {
            tokio::fs::rename(&part, dest).await.map_err(|e| {
                LabError::backend(format!("can't move the download into place: {e}"), None)
            })?;
            return Ok((have, got));
        }
        // Otherwise our partial file is longer than the server's: start over.
        let _ = tokio::fs::remove_file(&part).await;
        return Err(LabError::backend(
            format!("the partial download of {what} didn't match the server's file"),
            Some("Start the download again; it will begin from scratch."),
        ));
    }
    let resp = resp.error_for_status().map_err(|e| net_err(what, &e))?;
    if !resumed {
        hasher = Sha256::new();
        have = 0;
    }
    let content_len = resp.content_length();
    let total = match content_len {
        Some(l) => Some(l.checked_add(have).ok_or_else(|| {
            LabError::backend(
                format!(
                    "the server reported an invalid Content-Length ({l}) while downloading {what}"
                ),
                Some("Check the download source URL and try again."),
            )
        })?),
        None => None,
    };
    if let Some(rest) = content_len {
        room(rest)?;
    } else {
        room(0)?;
    }
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(resumed)
        .truncate(!resumed)
        .open(&part)
        .await
        .map_err(|e| LabError::backend(format!("can't write {}: {e}", part.display()), None))?;
    let mut rep = Reporter::new(ctx, "Downloading", what, have);
    let mut stream = resp.bytes_stream();
    let mut done = have;
    let mut since_room_check = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| net_err(what, &e))?;
        if content_len.is_none() {
            since_room_check = since_room_check.saturating_add(chunk.len() as u64);
            if since_room_check >= room_check_interval {
                room(chunk.len() as u64)?;
                since_room_check = 0;
            }
        }
        file.write_all(&chunk).await.map_err(|e| {
            LabError::backend(
                format!("can't write {}: {e}", part.display()),
                Some("Free up disk space on the host, then start the download again."),
            )
        })?;
        hasher.update(&chunk);
        done = done.checked_add(chunk.len() as u64).ok_or_else(|| {
            LabError::backend(
                format!("download of {what} exceeded maximum file size"),
                None,
            )
        })?;
        rep.tick(done, total, false).await?;
    }
    file.flush().await.ok();
    file.sync_all().await.ok();
    drop(file);
    rep.tick(done, total, true).await?;
    let got = hex::encode(hasher.finalize());
    if let Some(exp) = expected
        && !exp.eq_ignore_ascii_case(&got)
    {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(mismatch(what, exp, &got));
    }
    tokio::fs::rename(&part, dest)
        .await
        .map_err(|e| LabError::backend(format!("can't move the download into place: {e}"), None))?;
    Ok((done, got))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(human_bytes(0), "0 MB");
        assert_eq!(human_bytes(1), "1 MB");
        assert_eq!(human_bytes(600_000_000), "600 MB");
        assert_eq!(human_bytes(6_200_000_000), "6.2 GB");
    }

    #[test]
    fn mismatch_message_says_what_to_do() {
        let e = mismatch("Ubuntu Server 24.04", "aa", "bb");
        assert!(e.to_string().contains("checksum"));
        assert!(e.hint().unwrap().contains("Start the download again"));
    }

    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    async fn spawn_raw_http_server(raw_response: Vec<u8>) -> (String, AbortOnDrop) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let resp = raw_response.clone();
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 2048];
                    let _ = stream.read(&mut req_buf).await;
                    let _ = stream.write_all(&resp).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (format!("http://{addr}/item"), AbortOnDrop(handle))
    }

    #[tokio::test]
    async fn expected_sha256_rejects_oversized_manifest() {
        let client = client_with_policy(true).unwrap();

        // 1. Content-Length > 1 MiB rejected immediately.
        let header_only = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            MAX_CHECKSUM_BODY_BYTES + 1
        );
        let (url, _srv1) = spawn_raw_http_server(header_only.into_bytes()).await;
        let err = expected_sha256(&client, None, Some(&url), "ubuntu.img")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("limit"), "{err}");

        // 2. Chunked body exceeding 1 MiB rejected while streaming.
        let chunk_payload = vec![b'a'; 64 * 1024];
        let mut raw =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
        for _ in 0..17 {
            raw.extend_from_slice(format!("{:x}\r\n", chunk_payload.len()).as_bytes());
            raw.extend_from_slice(&chunk_payload);
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(b"0\r\n\r\n");
        let (url2, _srv2) = spawn_raw_http_server(raw).await;
        let err = expected_sha256(&client, None, Some(&url2), "ubuntu.img")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("limit"), "{err}");
    }

    #[tokio::test]
    async fn download_rejects_206_content_length_overflow() {
        let app = crate::test_support::test_app().await;
        let (owner, _) = crate::db::upsert_user(&app.state.db, "dl@test.local", "DL")
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("ubuntu.img");
        let part = dir.path().join("ubuntu.img.part");
        std::fs::write(&part, b"already-have-some-bytes").unwrap();

        // 1. `206` with `Content-Length: u64::MAX - 5` + existing 23-byte `.part` overflows `u64`.
        let raw_near_max = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            u64::MAX - 5
        );
        let (url, _srv) = spawn_raw_http_server(raw_near_max.into_bytes()).await;
        let client = client_with_policy(true).unwrap();

        let (tx, rx) = tokio::sync::oneshot::channel();
        let client_for_job = client.clone();
        let dest_for_job = dest.clone();
        let _ = app
            .state
            .jobs
            .submit(
                lab_core::JobKind::DownloadImage,
                None,
                owner.id,
                "overflow test near max",
                move |ctx| async move {
                    let r = download(
                        &ctx,
                        &client_for_job,
                        &url,
                        &dest_for_job,
                        "test",
                        None,
                        &|_| Ok(()),
                    )
                    .await;
                    let _ = tx.send(r);
                    Ok(())
                },
            )
            .await
            .unwrap();
        let err = rx.await.unwrap().unwrap_err();
        assert!(
            err.to_string().contains("Content-Length"),
            "expected checked_add overflow error, got: {err}"
        );

        // 2. `206` with `Content-Length: u64::MAX` is also rejected cleanly without wrapping/panic.
        let raw_max = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            u64::MAX
        );
        let (url2, _srv2) = spawn_raw_http_server(raw_max.into_bytes()).await;
        let (tx2, rx2) = tokio::sync::oneshot::channel();
        let _ = app
            .state
            .jobs
            .submit(
                lab_core::JobKind::DownloadImage,
                None,
                owner.id,
                "overflow test max",
                move |ctx| async move {
                    let r = download(&ctx, &client, &url2, &dest, "test", None, &|_| Ok(())).await;
                    let _ = tx2.send(r);
                    Ok(())
                },
            )
            .await
            .unwrap();
        let err2 = rx2.await.unwrap().unwrap_err();
        assert!(
            err2.to_string().contains("Content-Length")
                || err2.to_string().contains("downloading test failed"),
            "expected clean rejection of u64::MAX Content-Length, got: {err2}"
        );
    }

    #[tokio::test]
    async fn download_propagates_part_read_errors_and_rechecks_chunked_room() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let app = crate::test_support::test_app().await;
        let (owner, _) = crate::db::upsert_user(&app.state.db, "dl2@test.local", "DL2")
            .await
            .unwrap();
        let client = client_with_policy(true).unwrap();

        // 1. Directory at `.part` produces a non-NotFound read error rather than silent 0 bytes.
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("bad.img");
        std::fs::create_dir(dir.path().join("bad.img.part")).unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let client_clone = client.clone();
        let _ = app
            .state
            .jobs
            .submit(
                lab_core::JobKind::DownloadImage,
                None,
                owner.id,
                "part io error test",
                move |ctx| async move {
                    let r = download(
                        &ctx,
                        &client_clone,
                        "http://127.0.0.1:9/unused",
                        &dest,
                        "test",
                        None,
                        &|_| Ok(()),
                    )
                    .await;
                    let _ = tx.send(r);
                    Ok(())
                },
            )
            .await
            .unwrap();
        let err = rx.await.unwrap().unwrap_err();
        assert!(
            err.to_string().contains("partial download"),
            "expected propagated partial-file error, got: {err}"
        );

        // 2. Chunked download (no Content-Length) re-checks room() periodically and aborts.
        let mut raw =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
        let piece = vec![b'x'; 512];
        for _ in 0..8 {
            raw.extend_from_slice(format!("{:x}\r\n", piece.len()).as_bytes());
            raw.extend_from_slice(&piece);
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(b"0\r\n\r\n");
        let (url, _srv) = spawn_raw_http_server(raw).await;
        let dest2 = dir.path().join("chunked.img");
        let (tx2, rx2) = tokio::sync::oneshot::channel();
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let calls_for_cb = calls.clone();
        let _ = app
            .state
            .jobs
            .submit(
                lab_core::JobKind::DownloadImage,
                None,
                owner.id,
                "chunked room test",
                move |ctx| async move {
                    let r = download_with_room_interval(
                        &ctx,
                        &client,
                        &url,
                        &dest2,
                        "test",
                        None,
                        &move |_| {
                            let n = calls_for_cb.fetch_add(1, Ordering::SeqCst);
                            if n >= 2 {
                                Err(LabError::Capacity {
                                    message: "disk full mid-stream".into(),
                                    hint: None,
                                })
                            } else {
                                Ok(())
                            }
                        },
                        1024,
                    )
                    .await;
                    let _ = tx2.send(r);
                    Ok(())
                },
            )
            .await
            .unwrap();
        let err = rx2.await.unwrap().unwrap_err();
        assert!(err.to_string().contains("disk full mid-stream"), "{err}");
        assert!(
            calls.load(Ordering::SeqCst) >= 3,
            "room() must be checked upfront and periodically during chunked transfer"
        );
    }
}
