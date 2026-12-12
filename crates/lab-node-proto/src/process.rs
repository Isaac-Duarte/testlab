//! Bounded, timeout-enforced async subprocess runner shared across `lab-node-worker`,
//! `lab-node-bin`, and `lab-tart`.
//!
//! Guarantees every child process:
//! - sets `.kill_on_drop(true)` so timeouts and future cancellation never orphan children,
//! - never inherits the parent's stdin (`Stdio::null()` unless `stdin_bytes` is supplied),
//! - writes stdin and drains stdout + stderr concurrently to EOF (preventing pipe deadlocks),
//! - caps in-memory stdout/stderr capture to caller-specified byte limits while still draining
//!   excess bytes and reporting truncation accurately.

use std::ffi::OsStr;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Command;

/// Captured result of [`run_bounded_command`].
#[derive(Debug, Clone)]
pub struct BoundedOutput {
    /// Child process exit status.
    pub status: ExitStatus,
    /// Captured stdout bytes (up to `max_stdout_bytes`).
    pub stdout: Vec<u8>,
    /// Captured stderr bytes (up to `max_stderr_bytes`).
    pub stderr: Vec<u8>,
    /// `true` when stdout exceeded `max_stdout_bytes` and trailing bytes were discarded.
    pub stdout_truncated: bool,
    /// `true` when stderr exceeded `max_stderr_bytes` and trailing bytes were discarded.
    pub stderr_truncated: bool,
}

/// Failure modes returned by [`run_bounded_command`].
#[derive(Debug)]
pub enum BoundedCommandError {
    /// Failed to spawn the subprocess (inspect `err.kind() == ErrorKind::NotFound` for missing bin).
    Spawn(std::io::Error),
    /// Subprocess did not finish within `timeout` and was terminated via `kill_on_drop`.
    Timeout(Duration),
    /// I/O error while piping stdin/stdout/stderr or waiting for process exit.
    Io(std::io::Error),
}

impl std::fmt::Display for BoundedCommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "failed to spawn subprocess: {e}"),
            Self::Timeout(d) => write!(f, "subprocess timed out after {}s", d.as_secs()),
            Self::Io(e) => write!(f, "subprocess I/O failed: {e}"),
        }
    }
}

impl std::error::Error for BoundedCommandError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn(e) | Self::Io(e) => Some(e),
            Self::Timeout(_) => None,
        }
    }
}

/// Run an async subprocess with `.kill_on_drop(true)`, optional piped stdin, concurrent bounded
/// stdout/stderr draining, and a hard timeout.
///
/// `BrokenPipe` errors while writing `stdin_bytes` are ignored so early child exit still drains
/// stdout/stderr and returns the real exit status.
pub async fn run_bounded_command<P, A>(
    program: P,
    args: &[A],
    stdin_bytes: Option<&[u8]>,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
    timeout: Duration,
) -> Result<BoundedOutput, BoundedCommandError>
where
    P: AsRef<OsStr>,
    A: AsRef<OsStr>,
{
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(BoundedCommandError::Spawn)?;
    let stdin_pipe = child.stdin.take();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let (status, (stdout, stdout_truncated), (stderr, stderr_truncated)) =
        tokio::time::timeout(timeout, async {
            let stdin_fut = async move {
                if let (Some(mut pipe), Some(bytes)) = (stdin_pipe, stdin_bytes) {
                    if let Err(e) = pipe.write_all(bytes).await
                        && e.kind() != std::io::ErrorKind::BrokenPipe
                    {
                        return Err(e);
                    }
                    let _ = pipe.shutdown().await;
                    drop(pipe);
                }
                Ok::<(), std::io::Error>(())
            };
            let stdout_fut = async move {
                match stdout_pipe {
                    Some(pipe) => read_bounded(pipe, max_stdout_bytes).await,
                    None => Ok((Vec::new(), false)),
                }
            };
            let stderr_fut = async move {
                match stderr_pipe {
                    Some(pipe) => read_bounded(pipe, max_stderr_bytes).await,
                    None => Ok((Vec::new(), false)),
                }
            };

            let (stdin_res, stdout_res, stderr_res, status_res) =
                tokio::join!(stdin_fut, stdout_fut, stderr_fut, child.wait());
            stdin_res?;
            Ok::<_, std::io::Error>((status_res?, stdout_res?, stderr_res?))
        })
        .await
        .map_err(|_| BoundedCommandError::Timeout(timeout))?
        .map_err(BoundedCommandError::Io)?;

    Ok(BoundedOutput {
        status,
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
    })
}

/// Read up to `limit` bytes into memory while continuing to drain `reader` to EOF so child
/// processes never deadlock on full pipes and memory stays strictly bounded.
pub async fn read_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut captured = Vec::new();
    let mut truncated = false;
    let mut chunk = vec![0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        if captured.len() < limit {
            let take = (limit - captured.len()).min(n);
            captured.extend_from_slice(&chunk[..take]);
            if take < n {
                truncated = true;
            }
        } else {
            truncated = true;
        }
    }
    Ok((captured, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn run_bounded_command_reports_not_found() {
        let err = run_bounded_command(
            "/nonexistent-testlab-binary-99999",
            &["--version"],
            None,
            1024,
            1024,
            Duration::from_secs(2),
        )
        .await
        .unwrap_err();
        match err {
            BoundedCommandError::Spawn(io_err) => {
                assert_eq!(io_err.kind(), std::io::ErrorKind::NotFound);
            }
            other => panic!("expected Spawn(NotFound), got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_bounded_command_caps_output_handles_broken_pipe_and_times_out() {
        // 1. Concurrent stdin + large stdout/stderr without deadlock, reporting truncation.
        let big_stdin = vec![b'x'; 128 * 1024];
        let out = run_bounded_command(
            "sh",
            &[
                "-c",
                "head -c 20000 /dev/zero | tr '\\0' 'A'; head -c 20000 /dev/zero | tr '\\0' 'E' >&2; cat >/dev/null",
            ],
            Some(&big_stdin),
            4096,
            2048,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), 4096);
        assert!(out.stdout_truncated);
        assert_eq!(out.stderr.len(), 2048);
        assert!(out.stderr_truncated);

        // 2. BrokenPipe on early exit still captures stderr and exit code.
        let out = run_bounded_command(
            "sh",
            &["-c", "echo early-fail >&2; exit 7"],
            Some(&big_stdin),
            1024,
            1024,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(out.status.code(), Some(7));
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), "early-fail");
        assert!(!out.stderr_truncated);

        // 3. Timeout kills child cleanly.
        let err = run_bounded_command(
            "sh",
            &["-c", "sleep 30"],
            None,
            1024,
            1024,
            Duration::from_millis(100),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, BoundedCommandError::Timeout(_)));
    }
}
