//! Minimal [`TartCli`] subprocess seam, `tart run` VNC process supervisor, and local
//! ownership/snapshot metadata sidecars for [`RealTartRunner`].

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use lab_core::ExecOutput;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, BufReader,
};
use tokio::process::{Child, Command};
use tokio::sync::{oneshot, watch};

use super::RealTartRunner;
use super::parse::{
    TartGetInfo, TartListEntry, is_not_found_stderr, is_vm_limit_error, parse_vnc_url_addr,
    redact_vnc_urls, validate_safe_ident,
};
use crate::node::config::{NetworkMode, resolve_tart_home_env};
use crate::{RpcError, lock_unpoison};

/// Name of the VirtioFS share mounted inside Tart guests at `/Volumes/My Shared Files/testlab-xfer`.
pub(super) const VIRTIOFS_SHARE_NAME: &str = "testlab-xfer";
/// Guest mount path of the VirtioFS transfer directory inside macOS Tart VMs.
pub(super) const GUEST_VIRTIOFS_DIR: &str = "/Volumes/My Shared Files/testlab-xfer";

/// Maximum captured stdout/stderr bytes per `tart` invocation (256 KiB).
const MAX_EXEC_CAPTURE_BYTES: usize = 256 * 1024;

/// Result of spawning a supervised `tart run` process.
pub struct SupervisedRun {
    /// Loopback VNC listener address reported by `tart run`.
    pub vnc_addr: SocketAddr,
    /// VNC passphrase reported by `tart run`.
    pub vnc_password: String,
    /// Send `()` to terminate the supervised process cleanly without PID-reuse races.
    pub kill_tx: Option<oneshot::Sender<()>>,
    /// Fires `true` once the supervised process has exited and been reaped.
    pub exit_rx: watch::Receiver<bool>,
}

/// Minimal 2-method subprocess seam for invoking the Cirrus Labs `tart` CLI.
///
/// Production uses [`ProcessTartCli`]; tests can inject an in-memory fake implementing only these
/// two methods so all [`RealTartRunner`] and [`crate::LocalTartProvider`] logic (ADR-0003 sidecars,
/// JSON parsing, rollback, staging, and RFB sessions) is exercised directly.
#[async_trait]
pub trait TartCli: Send + Sync {
    /// Run a short-lived `tart <args...>` command with optional stdin, bounded stdout capture,
    /// and timeout. Returns `(ExecOutput, stdout_truncated)`.
    async fn run(
        &self,
        args: &[String],
        stdin_bytes: Option<&[u8]>,
        max_stdout_bytes: usize,
        timeout: Duration,
    ) -> Result<(ExecOutput, bool), RpcError>;

    /// Spawn a supervised `tart run <args...>` process and wait until it reports its VNC endpoint.
    async fn spawn_supervised(
        &self,
        backend_ref: &str,
        args: &[String],
    ) -> Result<SupervisedRun, RpcError>;
}

/// Production [`TartCli`] backed by OS subprocesses (`tokio::process::Command`).
pub struct ProcessTartCli {
    tart_bin: String,
}

impl ProcessTartCli {
    /// Construct a [`ProcessTartCli`] invoking `tart_bin` (e.g. `"tart"`).
    pub fn new(tart_bin: impl Into<String>) -> Self {
        Self {
            tart_bin: tart_bin.into(),
        }
    }
}

#[async_trait]
impl TartCli for ProcessTartCli {
    async fn run(
        &self,
        args: &[String],
        stdin_bytes: Option<&[u8]>,
        max_stdout_bytes: usize,
        timeout: Duration,
    ) -> Result<(ExecOutput, bool), RpcError> {
        let mut cmd = Command::new(&self.tart_bin);
        cmd.args(args)
            .stdin(if stdin_bytes.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| {
            RpcError::backend(
                format!("Couldn't run `{}`: {e}", self.tart_bin),
                Some("Ensure Cirrus Labs Tart is installed (`brew install cirruslabs/cli/tart`)."),
            )
        })?;
        let stdin_pipe = child.stdin.take();
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();

        let (status, (stdout_bytes, stdout_truncated), (stderr_bytes, _)) =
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
                        Some(pipe) => read_bounded(pipe, MAX_EXEC_CAPTURE_BYTES).await,
                        None => Ok((Vec::new(), false)),
                    }
                };

                let (stdin_res, stdout_res, stderr_res, status_res) =
                    tokio::join!(stdin_fut, stdout_fut, stderr_fut, child.wait());
                stdin_res?;
                Ok::<_, std::io::Error>((status_res?, stdout_res?, stderr_res?))
            })
            .await
            .map_err(|_| {
                RpcError::timeout(
                    format!(
                        "`tart {}` timed out after {}s",
                        args.first().map_or("", String::as_str),
                        timeout.as_secs()
                    ),
                    None,
                )
            })?
            .map_err(|e| RpcError::backend(format!("Failed waiting for tart: {e}"), None))?;

        let exit_code = status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
        let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
        Ok((
            ExecOutput {
                exit_code,
                stdout,
                stderr,
            },
            stdout_truncated,
        ))
    }

    async fn spawn_supervised(
        &self,
        backend_ref: &str,
        args: &[String],
    ) -> Result<SupervisedRun, RpcError> {
        let mut child = Command::new(&self.tart_bin)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                RpcError::backend(
                    format!("Couldn't launch `tart run {backend_ref}`: {e}"),
                    None,
                )
            })?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| RpcError::backend("`tart run` stdout unavailable", None))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| RpcError::backend("`tart run` stderr unavailable", None))?;

        let (vnc_tx, mut vnc_rx) =
            tokio::sync::mpsc::channel::<Result<(SocketAddr, String), String>>(4);
        let vnc_tx_err = vnc_tx.clone();
        let vm_out = backend_ref.to_owned();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(parsed) = parse_vnc_url_addr(&line) {
                    let _ = vnc_tx.send(Ok(parsed)).await;
                } else if tracing::enabled!(tracing::Level::DEBUG) {
                    let safe = redact_vnc_urls(&line);
                    tracing::debug!(vm = %vm_out, "tart run stdout: {safe}");
                }
            }
        });

        let vm_err = backend_ref.to_owned();
        let stderr_handle = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            let mut buf = String::new();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(parsed) = parse_vnc_url_addr(&line) {
                    let _ = vnc_tx_err.send(Ok(parsed)).await;
                    continue;
                }
                if tracing::enabled!(tracing::Level::DEBUG) {
                    let safe = redact_vnc_urls(&line);
                    tracing::debug!(vm = %vm_err, "tart run stderr: {safe}");
                }
                if buf.len() < 4096 {
                    buf.push_str(&line);
                    buf.push('\n');
                }
                if is_vm_limit_error(&line) {
                    let _ = vnc_tx_err.send(Err(buf.clone())).await;
                }
            }
            if !buf.is_empty() {
                let _ = vnc_tx_err.send(Err(buf.clone())).await;
            }
            buf
        });

        let wait_vnc = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::select! {
                msg = vnc_rx.recv() => {
                    match msg {
                        Some(Ok(parsed)) => Ok(parsed),
                        Some(Err(err_text)) => Err(err_text),
                        None => Err("`tart run` closed stdout before starting VNC".into()),
                    }
                }
                status = child.wait() => {
                    // Drain stderr task (short 2s bound) so early-exit errors such as
                    // VZErrorVirtualMachineLimitExceeded are never lost in a select! race.
                    let drained = tokio::time::timeout(Duration::from_secs(2), stderr_handle)
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .unwrap_or_default();
                    if !drained.trim().is_empty() {
                        Err(drained)
                    } else {
                        match status {
                            Ok(s) => Err(format!("`tart run` exited early with status {s}")),
                            Err(e) => Err(format!("`tart run` wait error: {e}")),
                        }
                    }
                }
            }
        })
        .await;

        match wait_vnc {
            Ok(Ok((vnc_addr, vnc_password))) => {
                let (kill_tx, kill_rx) = oneshot::channel();
                let (exit_tx, exit_rx) = watch::channel(false);
                reap_child_in_background(backend_ref.to_owned(), child, kill_rx, exit_tx);
                Ok(SupervisedRun {
                    vnc_addr,
                    vnc_password,
                    kill_tx: Some(kill_tx),
                    exit_rx,
                })
            }
            Ok(Err(stderr_text)) => {
                let _ = child.kill().await;
                if is_vm_limit_error(&stderr_text) {
                    Err(RpcError::capacity(
                        "Apple Virtualization.framework limit reached (at most 2 concurrent macOS VMs)",
                        Some("Stop another running macOS VM on the Mac node first."),
                    ))
                } else {
                    Err(RpcError::backend(
                        format!("`tart run {backend_ref}` failed: {}", stderr_text.trim()),
                        None,
                    ))
                }
            }
            Err(_) => {
                let _ = child.kill().await;
                Err(RpcError::timeout(
                    format!("Timed out waiting for VNC URL from `tart run {backend_ref}`"),
                    Some("Check `vnc_mode` and `network_mode` in config.toml."),
                ))
            }
        }
    }
}

fn reap_child_in_background(
    backend_ref: String,
    mut child: Child,
    mut kill_rx: oneshot::Receiver<()>,
    exit_tx: watch::Sender<bool>,
) {
    tokio::spawn(async move {
        let mut kill_rx_done = false;
        let status = loop {
            tokio::select! {
                s = child.wait() => break s,
                res = &mut kill_rx, if !kill_rx_done => {
                    kill_rx_done = true;
                    if res.is_ok() {
                        // Owned Child handle has not been reaped yet -> zero PID reuse race.
                        let _ = child.start_kill();
                    }
                }
            }
        };
        tracing::info!(vm = %backend_ref, ?status, "tart run process exited");
        let _ = exit_tx.send(true);
    });
}

/// Create `dir` (and parents) and restrict `dir` itself to `0700` on Unix so staged guest
/// files (such as pack registration configs) are never readable by other local users.
pub(crate) async fn ensure_private_dir(dir: &Path) -> Result<(), RpcError> {
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| RpcError::backend(format!("Couldn't create transfer dir: {e}"), None))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        tokio::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .await
            .map_err(|e| {
                RpcError::backend(
                    format!("Couldn't set 0700 permissions on transfer dir: {e}"),
                    None,
                )
            })?;
    }
    Ok(())
}

/// Create a brand-new staged file with mode `0600` on Unix.
pub(crate) async fn create_private_file(path: &Path) -> Result<tokio::fs::File, RpcError> {
    let mut opts = tokio::fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    opts.mode(0o600);
    opts.open(path)
        .await
        .map_err(|e| RpcError::backend(format!("Couldn't create staged file: {e}"), None))
}

/// Atomically serialize `value` as pretty JSON into a `0600` temp file inside a `0700` parent
/// directory, `sync_all()`, and rename into `path`.
pub(super) async fn write_json_atomic<T: Serialize>(
    path: &Path,
    value: &T,
    label: &str,
) -> Result<(), RpcError> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent).await?;
    }
    let json = serde_json::to_string_pretty(value)
        .map_err(|e| RpcError::backend(format!("Couldn't encode {label}: {e}"), None))?;
    let tmp = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4().simple()));
    let write_res: Result<(), std::io::Error> = async {
        let mut f = create_private_file(&tmp)
            .await
            .map_err(|e| std::io::Error::other(e.message))?;
        f.write_all(json.as_bytes()).await?;
        f.sync_all().await?;
        Ok(())
    }
    .await;
    if let Err(e) = write_res {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(RpcError::backend(
            format!("Couldn't write {label}: {e}"),
            None,
        ));
    }
    tokio::fs::rename(&tmp, path).await.map_err(|e| {
        let tmp_cleanup = tmp.clone();
        tokio::spawn(async move {
            let _ = tokio::fs::remove_file(tmp_cleanup).await;
        });
        RpcError::backend(format!("Couldn't commit {label}: {e}"), None)
    })
}

/// Open an existing regular file without following symlinks (`O_NOFOLLOW` on Unix) and verify
/// `fstat().is_file()`, mitigating guest-to-host VirtioFS symlink attacks.
pub(crate) fn open_regular_nofollow_sync(
    path: &Path,
) -> Result<(std::fs::File, std::fs::Metadata), RpcError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        #[expect(
            clippy::cast_possible_wrap,
            reason = "POSIX O_NOFOLLOW bit fits cleanly in c_int on Unix targets"
        )]
        let nofollow = rustix::fs::OFlags::NOFOLLOW.bits() as i32;
        opts.custom_flags(nofollow);
    }
    #[cfg(not(unix))]
    {
        let meta = std::fs::symlink_metadata(path)
            .map_err(|e| RpcError::backend(format!("Couldn't stat staged file: {e}"), None))?;
        if meta.file_type().is_symlink() {
            return Err(RpcError::forbidden(
                format!("Refusing symlink in guest transfer dir: {}", path.display()),
                None,
            ));
        }
    }
    let file = opts.open(path).map_err(|e| {
        #[cfg(unix)]
        if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) {
            return RpcError::forbidden(
                format!("Refusing symlink in guest transfer dir: {}", path.display()),
                None,
            );
        }
        RpcError::backend(format!("Couldn't open staged file: {e}"), None)
    })?;
    let meta = file
        .metadata()
        .map_err(|e| RpcError::backend(format!("Couldn't fstat staged file: {e}"), None))?;
    if !meta.file_type().is_file() {
        return Err(RpcError::forbidden(
            format!(
                "Refusing non-regular file in guest transfer dir: {}",
                path.display()
            ),
            None,
        ));
    }
    Ok((file, meta))
}

pub(super) struct VncRuntime {
    pub(super) run_id: u64,
    pub(super) addr: SocketAddr,
    pub(super) password: String,
    pub(super) kill_tx: Option<oneshot::Sender<()>>,
    pub(super) exit_rx: watch::Receiver<bool>,
}

/// Ownership metadata sidecar stored at `<data_dir>/meta/<backend_ref>.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct VmMetadata {
    pub(super) instance_id: String,
    pub(super) oci_image: Option<String>,
    /// Source VM name if this VM was forked via `clone_machine` (informational lineage only;
    /// APFS copy-on-write clones are fully independent once created).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) cloned_from: Option<String>,
    /// Source snapshot name if forked from an offline APFS snapshot/checkpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) cloned_from_snapshot: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub(super) created_at: OffsetDateTime,
}

/// Snapshot metadata sidecar stored at `<data_dir>/snapshots/<backend_ref>/<name>.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SnapMetadata {
    pub(super) name: String,
    pub(super) description: String,
    #[serde(with = "time::serde::rfc3339")]
    pub(super) created_at: OffsetDateTime,
}

impl RealTartRunner {
    pub(super) fn meta_path(&self, backend_ref: &str) -> PathBuf {
        self.data_dir
            .join("meta")
            .join(format!("{backend_ref}.json"))
    }

    pub(super) fn snap_dir(&self, backend_ref: &str) -> PathBuf {
        self.data_dir.join("snapshots").join(backend_ref)
    }

    pub(super) fn snap_meta_path(&self, backend_ref: &str, name: &str) -> PathBuf {
        self.snap_dir(backend_ref).join(format!("{name}.json"))
    }

    /// Resolve Tart's root home directory (`$TART_HOME`, falling back to `$HOME/.tart`).
    pub(super) fn tart_home_dir(&self) -> Result<PathBuf, RpcError> {
        if let Some(dir) = &self.tart_home {
            return Ok(dir.clone());
        }
        resolve_tart_home_env().ok_or_else(|| {
            RpcError::backend(
                "Neither TART_HOME nor HOME is set in the node environment",
                None,
            )
        })
    }

    /// Checked path to a Tart VM's saved hibernation memory image
    /// (`$TART_HOME/vms/<backend_ref>/state.vzvmsave`).
    pub(super) fn saved_state_path(&self, backend_ref: &str) -> Result<PathBuf, RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        Ok(self
            .tart_home_dir()?
            .join("vms")
            .join(backend_ref)
            .join("state.vzvmsave"))
    }

    /// Read a VM's ownership metadata sidecar, failing closed on I/O or JSON parse errors.
    ///
    /// Returns `Ok(None)` ONLY when `<data_dir>/meta/<backend_ref>.json` does not exist
    /// (`ErrorKind::NotFound`), ensuring corrupt or unreadable sidecars can NEVER downgrade a
    /// `Foreign` VM to `Ownership::Unmanaged` (ADR-0003).
    pub(super) async fn read_meta(
        &self,
        backend_ref: &str,
    ) -> Result<Option<VmMetadata>, RpcError> {
        let path = self.meta_path(backend_ref);
        let text = match tokio::fs::read_to_string(&path).await {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(RpcError::backend(
                    format!("Couldn't read ownership metadata {}: {e}", path.display()),
                    None,
                ));
            }
        };
        let meta = serde_json::from_str::<VmMetadata>(&text).map_err(|e| {
            RpcError::backend(
                format!("Corrupt ownership metadata {}: {e}", path.display()),
                Some("Inspect or repair the metadata sidecar before operating on this VM."),
            )
        })?;
        Ok(Some(meta))
    }

    pub(super) async fn write_meta(
        &self,
        backend_ref: &str,
        meta: &VmMetadata,
    ) -> Result<(), RpcError> {
        write_json_atomic(&self.meta_path(backend_ref), meta, "metadata").await
    }

    pub(super) async fn run_tart(
        &self,
        args: &[String],
        timeout: Duration,
    ) -> Result<ExecOutput, RpcError> {
        let (out, _) = self
            .cli
            .run(args, None, MAX_EXEC_CAPTURE_BYTES, timeout)
            .await?;
        Ok(out)
    }

    pub(super) async fn run_tart_with_stdin(
        &self,
        args: &[String],
        stdin_bytes: &[u8],
        timeout: Duration,
    ) -> Result<ExecOutput, RpcError> {
        let (out, _) = self
            .cli
            .run(args, Some(stdin_bytes), MAX_EXEC_CAPTURE_BYTES, timeout)
            .await?;
        Ok(out)
    }

    pub(super) async fn run_tart_bounded_stdout(
        &self,
        args: &[String],
        max_stdout_bytes: usize,
        timeout: Duration,
    ) -> Result<(ExecOutput, bool), RpcError> {
        self.cli.run(args, None, max_stdout_bytes, timeout).await
    }

    pub(super) async fn delete_best_effort(&self, vm_name: &str) {
        let _ = self
            .run_tart(
                &["delete".into(), vm_name.to_owned()],
                Duration::from_secs(30),
            )
            .await;
    }

    pub(super) async fn cleanup_staging(&self, backend_ref: &str) {
        if let Ok(dir) = self.checked_staging_dir(backend_ref) {
            let _ = tokio::fs::remove_dir_all(dir).await;
        }
    }

    pub(super) async fn tart_list_raw(&self) -> Result<Vec<TartListEntry>, RpcError> {
        let out = self
            .run_tart(
                &["list".into(), "--format".into(), "json".into()],
                Duration::from_secs(20),
            )
            .await?;
        if out.exit_code != 0 {
            return Err(RpcError::backend(
                format!("`tart list` failed: {}", out.stderr.trim()),
                None,
            ));
        }
        serde_json::from_str(&out.stdout)
            .map_err(|e| RpcError::backend(format!("Couldn't parse `tart list` JSON: {e}"), None))
    }

    pub(super) async fn tart_get(&self, backend_ref: &str) -> Result<TartGetInfo, RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        let out = self
            .run_tart(
                &[
                    "get".into(),
                    backend_ref.to_owned(),
                    "--format".into(),
                    "json".into(),
                ],
                Duration::from_secs(15),
            )
            .await?;
        if out.exit_code != 0 {
            let msg = out.stderr.trim();
            if is_not_found_stderr(msg) {
                return Err(RpcError::not_found(backend_ref));
            }
            return Err(RpcError::backend(
                format!("`tart get {backend_ref}` failed: {msg}"),
                None,
            ));
        }
        serde_json::from_str(&out.stdout)
            .map_err(|e| RpcError::backend(format!("Couldn't parse `tart get` JSON: {e}"), None))
    }

    pub(super) async fn spawn_supervised_run(
        &self,
        backend_ref: &str,
    ) -> Result<VncRuntime, RpcError> {
        let xfer_dir = self.checked_staging_dir(backend_ref)?;
        ensure_private_dir(&xfer_dir).await?;

        let mut args = vec![
            "run".to_owned(),
            "--no-graphics".to_owned(),
            self.vnc_mode.cli_flag().to_owned(),
            format!("--dir={VIRTIOFS_SHARE_NAME}:{}", xfer_dir.display()),
        ];
        if self.network_mode == NetworkMode::Softnet {
            args.push("--net-softnet".to_owned());
        }
        if self.suspendable {
            args.push("--suspendable".to_owned());
        }
        args.push(backend_ref.to_owned());

        let run = self.cli.spawn_supervised(backend_ref, &args).await?;
        let run_id = self.next_run_id.fetch_add(1, Ordering::Relaxed);
        let mut watch_rx = run.exit_rx.clone();
        let running = self.running.clone();
        let vm = backend_ref.to_owned();
        tokio::spawn(async move {
            let _ = watch_rx.wait_for(|&exited| exited).await;
            let mut map = lock_unpoison(&running);
            if map.get(&vm).is_some_and(|r| r.run_id == run_id) {
                map.remove(&vm);
            }
        });

        Ok(VncRuntime {
            run_id,
            addr: run.vnc_addr,
            password: run.vnc_password,
            kill_tx: run.kill_tx,
            exit_rx: run.exit_rx,
        })
    }
}

/// Read up to `limit` bytes into memory while continuing to drain the pipe to EOF so the child
/// process can never deadlock on a full pipe and memory stays bounded.
///
/// Returns `(captured_bytes, truncated)` so callers that cannot tolerate silent truncation (such
/// as base64 file pulls) can fail loudly.
async fn read_bounded<R: AsyncRead + Unpin>(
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
pub(super) mod tests {
    use super::*;

    #[cfg(unix)]
    pub(in crate::node::runner) fn runner_for_script(
        tmp: &Path,
        name: &str,
        body: &str,
    ) -> RealTartRunner {
        use std::os::unix::fs::PermissionsExt as _;
        let script = tmp.join(name);
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cfg = crate::node::config::NodeConfig {
            tart_bin: script.to_string_lossy().into_owned(),
            data_dir: tmp.join("data"),
            ..crate::node::config::NodeConfig::default()
        };
        RealTartRunner::new(&cfg).with_tart_home(tmp.join("tart-home"))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_tart_with_stdin_drains_pipes_concurrently_without_deadlock_and_caps_capture() {
        let tmp = tempfile::tempdir().unwrap();
        // Simultaneously emits >300 KiB to stdout AND >300 KiB to stderr BEFORE draining stdin,
        // which deadlocks if stdin is written sequentially before reading stdout/stderr.
        let runner = runner_for_script(
            tmp.path(),
            "chatty-tart.sh",
            "#!/bin/sh\n\
             head -c 350000 /dev/zero | tr '\\0' 'A'\n\
             head -c 350000 /dev/zero | tr '\\0' 'E' >&2\n\
             cat >/dev/null\n",
        );

        let big_stdin = vec![b'x'; 256 * 1024];
        let out = runner
            .run_tart_with_stdin(&["exec".into()], &big_stdin, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout.len(), MAX_EXEC_CAPTURE_BYTES);
        assert_eq!(out.stderr.len(), MAX_EXEC_CAPTURE_BYTES);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_meta_fails_closed_on_corrupt_json_and_early_exit_drains_stderr_for_capacity() {
        let tmp = tempfile::tempdir().unwrap();
        let runner = runner_for_script(
            tmp.path(),
            "fake-tart-limit.sh",
            "#!/bin/sh\n\
             case \"$1\" in\n\
               run)\n\
                 echo 'Error Domain=VZErrorDomain Code=6 \"VZErrorVirtualMachineLimitExceeded\"' >&2\n\
                 exit 1\n\
                 ;;\n\
               list)\n\
                 echo '[{\"Source\":\"local\",\"Name\":\"tl-corrupt\",\"Disk\":50,\"Size\":10,\"State\":\"stopped\",\"Running\":false}]'\n\
                 exit 0\n\
                 ;;\n\
               *) exit 0 ;;\n\
             esac\n",
        );

        // 1. Corrupt meta JSON must fail closed (never downgrade to None/Unmanaged).
        let meta_path = runner.meta_path("tl-corrupt");
        std::fs::create_dir_all(meta_path.parent().unwrap()).unwrap();
        std::fs::write(&meta_path, "{corrupt json").unwrap();
        assert!(runner.read_meta("tl-corrupt").await.is_err());
        assert!(runner.vm_ownership("tl-corrupt", "inst-1").await.is_err());
        assert!(runner.list("inst-1").await.unwrap().is_empty());

        // 2. Missing meta JSON returns Ok(None) (genuinely unmanaged).
        assert!(runner.read_meta("tl-absent").await.unwrap().is_none());

        // 3. Early exit from `tart run` drains stderr and classifies VZErrorVirtualMachineLimitExceeded as Capacity.
        let Err(err) = runner.spawn_supervised_run("tl-vm1").await else {
            panic!("expected spawn_supervised_run to fail with Capacity");
        };
        assert_eq!(
            err.code,
            crate::RpcErrorCode::Capacity,
            "expected Capacity, got {err:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn force_stop_terminates_supervised_child_via_oneshot_start_kill() {
        let tmp = tempfile::tempdir().unwrap();
        let runner = runner_for_script(
            tmp.path(),
            "fake-tart-run.sh",
            "#!/bin/sh\n\
             case \"$1\" in\n\
               run)\n\
                 trap '' TERM\n\
                 echo 'VNC server is running at vnc://:test-pw@127.0.0.1:59199'\n\
                 sleep 60\n\
                 ;;\n\
               get)\n\
                 echo '{\"CPU\":4,\"Memory\":8192,\"Disk\":50,\"State\":\"running\",\"Running\":true,\"OS\":\"darwin\"}'\n\
                 exit 0\n\
                 ;;\n\
               *) exit 0 ;;\n\
             esac\n",
        );

        let rt = runner.spawn_supervised_run("tl-force").await.unwrap();
        let mut exit_rx = rt.exit_rx.clone();
        lock_unpoison(&runner.running).insert("tl-force".into(), rt);

        runner.stop("tl-force", true, 1).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), exit_rx.wait_for(|&exited| exited))
            .await
            .expect("supervised child must exit promptly via start_kill")
            .unwrap();
    }
}
