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
    reqwest::Client::builder()
        .user_agent(concat!("testlab-labd/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| LabError::backend(format!("can't set up downloads: {e}"), None))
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
    let list = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| net_err("the checksum list", &e))?
        .text()
        .await
        .map_err(|e| net_err("the checksum list", &e))?;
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
/// anything is written, once the server has said how big the file is.
pub async fn download(
    ctx: &JobCtx,
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    what: &str,
    expected: Option<&str>,
    room: &(dyn Fn(u64) -> LabResult<()> + Send + Sync),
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
    if let Ok(mut f) = tokio::fs::File::open(&part).await {
        ctx.update(format!("Resuming the download of {what}"), None)
            .await?;
        let mut buf = vec![0u8; 4 << 20];
        loop {
            let n = f.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            have += n as u64;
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
    let total = resp.content_length().map(|l| l + have);
    if let Some(rest) = resp.content_length() {
        room(rest)?;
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
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| net_err(what, &e))?;
        file.write_all(&chunk).await.map_err(|e| {
            LabError::backend(
                format!("can't write {}: {e}", part.display()),
                Some("Free up disk space on the host, then start the download again."),
            )
        })?;
        hasher.update(&chunk);
        done += chunk.len() as u64;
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
}
