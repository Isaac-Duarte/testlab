//! Subprocess helpers, `tart run` VNC process supervisor, and local ownership/snapshot
//! metadata sidecars for [`RealTartRunner`].

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use lab_core::ExecOutput;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, BufReader,
};
use tokio::process::{Child, Command};
use tokio::sync::watch;

use super::parse::{
    TartGetInfo, TartListEntry, is_vm_limit_error, parse_vnc_url_line, validate_safe_ident,
};
use super::{RealTartRunner, TartRunner as _};
use crate::node::config::NetworkMode;
use crate::{RpcError, lock_unpoison};

/// Name of the VirtioFS share mounted inside Tart guests at `/Volumes/My Shared Files/testlab-xfer`.
pub(super) const VIRTIOFS_SHARE_NAME: &str = "testlab-xfer";
/// Guest mount path of the VirtioFS transfer directory inside macOS Tart VMs.
pub(super) const GUEST_VIRTIOFS_DIR: &str = "/Volumes/My Shared Files/testlab-xfer";

/// Maximum captured stdout/stderr bytes per `tart` invocation (256 KiB).
const MAX_EXEC_CAPTURE_BYTES: usize = 256 * 1024;

/// Create `dir` (and parents) and restrict `dir` itself to `0700` on Unix so staged guest
/// files (such as pack registration configs) are never readable by other local users.
pub(crate) async fn ensure_private_dir(dir: &std::path::Path) -> Result<(), RpcError> {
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
pub(crate) async fn create_private_file(
    path: &std::path::Path,
) -> Result<tokio::fs::File, RpcError> {
    let mut opts = tokio::fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    opts.mode(0o600);
    opts.open(path)
        .await
        .map_err(|e| RpcError::backend(format!("Couldn't create staged file: {e}"), None))
}

pub(super) struct VncRuntime {
    pub(super) port: u16,
    pub(super) password: String,
    pub(super) child_pid: Option<u32>,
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
        if let Some(dir) = std::env::var_os("TART_HOME").filter(|v| !v.is_empty()) {
            return Ok(PathBuf::from(dir));
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return Ok(PathBuf::from(home).join(".tart"));
        }
        Err(RpcError::backend(
            "Neither TART_HOME nor HOME is set in the node environment",
            None,
        ))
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

    pub(super) fn read_meta(&self, backend_ref: &str) -> Option<VmMetadata> {
        let text = std::fs::read_to_string(self.meta_path(backend_ref)).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub(super) fn write_meta(&self, backend_ref: &str, meta: &VmMetadata) -> Result<(), RpcError> {
        let path = self.meta_path(backend_ref);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                RpcError::backend(format!("Couldn't create metadata dir: {e}"), None)
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        let json = serde_json::to_string_pretty(meta)
            .map_err(|e| RpcError::backend(format!("Couldn't encode metadata: {e}"), None))?;
        let tmp = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4().simple()));
        std::fs::write(&tmp, json)
            .map_err(|e| RpcError::backend(format!("Couldn't write metadata: {e}"), None))?;
        std::fs::rename(&tmp, &path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            RpcError::backend(format!("Couldn't commit metadata: {e}"), None)
        })
    }

    pub(super) async fn run_tart(
        &self,
        args: &[String],
        timeout: Duration,
    ) -> Result<ExecOutput, RpcError> {
        self.run_tart_inner(args, None, timeout).await
    }

    pub(super) async fn run_tart_with_stdin(
        &self,
        args: &[String],
        stdin_bytes: &[u8],
        timeout: Duration,
    ) -> Result<ExecOutput, RpcError> {
        self.run_tart_inner(args, Some(stdin_bytes), timeout).await
    }

    async fn run_tart_inner(
        &self,
        args: &[String],
        stdin_bytes: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<ExecOutput, RpcError> {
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

        let (status, stdout_bytes, stderr_bytes) = tokio::time::timeout(timeout, async {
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
                    Some(pipe) => read_bounded(pipe, MAX_EXEC_CAPTURE_BYTES).await,
                    None => Ok(Vec::new()),
                }
            };
            let stderr_fut = async move {
                match stderr_pipe {
                    Some(pipe) => read_bounded(pipe, MAX_EXEC_CAPTURE_BYTES).await,
                    None => Ok(Vec::new()),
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
        Ok(ExecOutput {
            exit_code,
            stdout,
            stderr,
        })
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
            if msg.to_ascii_lowercase().contains("does not exist")
                || msg.to_ascii_lowercase().contains("not found")
            {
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

        let mut child = Command::new(&self.tart_bin)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                RpcError::backend(
                    format!("Couldn't launch `tart run {backend_ref}`: {e}"),
                    None,
                )
            })?;

        let child_pid = child.id();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| RpcError::backend("`tart run` stdout unavailable", None))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| RpcError::backend("`tart run` stderr unavailable", None))?;

        let (vnc_tx, mut vnc_rx) = tokio::sync::mpsc::channel::<Result<(u16, String), String>>(4);
        let vnc_tx_err = vnc_tx.clone();
        let vm_out = backend_ref.to_owned();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(parsed) = parse_vnc_url_line(&line) {
                    let _ = vnc_tx.send(Ok(parsed)).await;
                } else {
                    tracing::debug!(vm = %vm_out, "tart run stdout: {line}");
                }
            }
        });

        let vm_err = backend_ref.to_owned();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            let mut buf = String::new();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(parsed) = parse_vnc_url_line(&line) {
                    let _ = vnc_tx_err.send(Ok(parsed)).await;
                    continue;
                }
                tracing::debug!(vm = %vm_err, "tart run stderr: {line}");
                if buf.len() < 4096 {
                    buf.push_str(&line);
                    buf.push('\n');
                }
                if is_vm_limit_error(&line) {
                    let _ = vnc_tx_err.send(Err(buf.clone())).await;
                }
            }
            if !buf.is_empty() {
                let _ = vnc_tx_err.send(Err(buf)).await;
            }
        });

        let wait_vnc = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::select! {
                msg = vnc_rx.recv() => {
                    match msg {
                        Some(Ok((port, password))) => Ok((port, password)),
                        Some(Err(err_text)) => Err(err_text),
                        None => Err("`tart run` closed stdout before starting VNC".into()),
                    }
                }
                status = child.wait() => {
                    match status {
                        Ok(s) => Err(format!("`tart run` exited early with status {s}")),
                        Err(e) => Err(format!("`tart run` wait error: {e}")),
                    }
                }
            }
        })
        .await;

        match wait_vnc {
            Ok(Ok((port, password))) => {
                let (exit_tx, exit_rx) = watch::channel(false);
                let runtime = VncRuntime {
                    port,
                    password,
                    child_pid,
                    exit_rx,
                };
                self.watch_child(backend_ref.to_owned(), child, port, exit_tx);
                Ok(runtime)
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
                    Some("Check `vnc_mode` and `network_mode` in lab-tart-node.toml."),
                ))
            }
        }
    }

    fn watch_child(
        &self,
        backend_ref: String,
        mut child: Child,
        expected_port: u16,
        exit_tx: watch::Sender<bool>,
    ) {
        let running = self.running.clone();
        tokio::spawn(async move {
            let status = child.wait().await;
            tracing::info!(vm = %backend_ref, ?status, "tart run process exited");
            let mut map = lock_unpoison(&running);
            if map
                .get(&backend_ref)
                .is_some_and(|r| r.port == expected_port)
            {
                map.remove(&backend_ref);
            }
            let _ = exit_tx.send(true);
        });
    }
}

/// Read up to `limit` bytes into memory while continuing to drain the pipe to EOF so the child
/// process can never deadlock on a full pipe and memory stays bounded.
async fn read_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
) -> std::io::Result<Vec<u8>> {
    let mut captured = Vec::new();
    let mut chunk = vec![0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        if captured.len() < limit {
            let take = (limit - captured.len()).min(n);
            captured.extend_from_slice(&chunk[..take]);
        }
    }
    Ok(captured)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::config::NodeConfig;

    #[cfg(unix)]
    #[tokio::test]
    async fn run_tart_with_stdin_drains_pipes_concurrently_without_deadlock_and_caps_capture() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("chatty-tart.sh");
        // Simultaneously emits >300 KiB to stdout AND >300 KiB to stderr BEFORE draining stdin,
        // which deadlocks if stdin is written sequentially before reading stdout/stderr.
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             head -c 350000 /dev/zero | tr '\\0' 'A'\n\
             head -c 350000 /dev/zero | tr '\\0' 'E' >&2\n\
             cat >/dev/null\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let cfg = NodeConfig {
            tart_bin: script.to_string_lossy().into_owned(),
            data_dir: tmp.path().join("data"),
            ..NodeConfig::default()
        };
        let runner = RealTartRunner::new(&cfg);

        let big_stdin = vec![b'x'; 256 * 1024];
        let out = runner
            .run_tart_with_stdin(&["exec".into()], &big_stdin, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout.len(), MAX_EXEC_CAPTURE_BYTES);
        assert_eq!(out.stderr.len(), MAX_EXEC_CAPTURE_BYTES);
    }
}
