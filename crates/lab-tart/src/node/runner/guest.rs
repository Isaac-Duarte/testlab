//! Offline APFS copy-on-write snapshot operations, VirtioFS / base64 guest file transfer,
//! and guest screenshot helpers for [`RealTartRunner`].

use std::io::Read as _;
use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use lab_core::{MachineState, Snapshot};
use time::OffsetDateTime;
use tokio::io::AsyncWriteExt as _;
use uuid::Uuid;

use super::RealTartRunner;
use super::parse::{
    SNAP_SEPARATOR, is_not_found_stderr, snap_vm_name, validate_safe_ident, validate_vm_ident,
};
use super::process::{
    GUEST_VIRTIOFS_DIR, SnapMetadata, ensure_private_dir, open_regular_nofollow_sync,
    write_json_atomic,
};
use crate::RpcError;

/// Maximum file size for the base64 `tart exec` fallback when VirtioFS isn't mounted (16 MiB).
const MAX_BASE64_FALLBACK_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum allowed guest screenshot size read from VirtioFS staging (matches `lab-node` 32 MiB cap).
const MAX_GUEST_SCREENSHOT_BYTES: u64 = lab_node_proto::DEFAULT_MAX_SCREENSHOT_BYTES;

impl RealTartRunner {
    /// List offline APFS snapshots recorded for `backend_ref`.
    pub async fn snapshots(&self, backend_ref: &str) -> Result<Vec<Snapshot>, RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        let dir = self.snap_dir(backend_ref);
        let Ok(mut rd) = tokio::fs::read_dir(&dir).await else {
            return Ok(Vec::new());
        };
        let mut snaps = Vec::new();
        while let Ok(Some(ent)) = rd.next_entry().await {
            let path = ent.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Ok(text) = tokio::fs::read_to_string(&path).await
                && let Ok(meta) = serde_json::from_str::<SnapMetadata>(&text)
            {
                snaps.push(Snapshot {
                    name: meta.name,
                    description: meta.description,
                    created_at: meta.created_at,
                    is_current: false,
                    created_by: None,
                    size_bytes: None,
                    packs_snapshot: Vec::new(),
                    clean_packs: Vec::new(),
                });
            }
        }
        snaps.sort_by_key(|s| s.created_at);
        Ok(snaps)
    }

    /// Take an offline APFS copy-on-write snapshot clone of a stopped Tart VM.
    pub async fn snapshot(
        &self,
        backend_ref: &str,
        name: &str,
        description: &str,
    ) -> Result<(), RpcError> {
        validate_vm_ident(backend_ref, "VM name")?;
        validate_vm_ident(name, "snapshot name")?;
        let st = self.state(backend_ref).await?;
        if st == MachineState::Hibernated {
            return Err(RpcError::conflict(
                format!("{backend_ref} is hibernated"),
                Some(
                    "Resume it or use Force stop to discard its saved state before taking a snapshot.",
                ),
            ));
        }
        if st != MachineState::Stopped {
            return Err(RpcError::unsupported(
                "Live snapshots while macOS is running",
                Some("Stop the macOS machine first to take an APFS clone snapshot."),
            ));
        }
        let clone_name = snap_vm_name(backend_ref, name);
        if self.tart_get(&clone_name).await.is_ok() {
            return Err(RpcError::conflict(
                format!("Snapshot {name:?} already exists for {backend_ref}"),
                Some("Pick a different snapshot name or delete the existing snapshot first."),
            ));
        }
        let out = self
            .run_tart(
                &["clone".into(), backend_ref.to_owned(), clone_name.clone()],
                Duration::from_secs(90),
            )
            .await?;
        if out.exit_code != 0 {
            return Err(RpcError::backend(
                format!("Couldn't create APFS snapshot clone: {}", out.stderr.trim()),
                None,
            ));
        }
        let meta = SnapMetadata {
            name: name.to_owned(),
            description: description.to_owned(),
            created_at: OffsetDateTime::now_utc(),
        };
        if let Err(err) = write_json_atomic(
            &self.snap_meta_path(backend_ref, name),
            &meta,
            "snapshot metadata",
        )
        .await
        {
            self.delete_best_effort(&clone_name).await;
            return Err(err);
        }
        Ok(())
    }

    /// Revert `backend_ref` to an offline APFS snapshot using non-destructive clone + rename swap.
    pub async fn revert(&self, backend_ref: &str, name: &str) -> Result<(), RpcError> {
        validate_vm_ident(backend_ref, "VM name")?;
        validate_vm_ident(name, "snapshot name")?;
        let clone_name = snap_vm_name(backend_ref, name);
        let _ = self
            .tart_get(&clone_name)
            .await
            .map_err(|_| RpcError::not_found(format!("Snapshot {name:?} for {backend_ref}")))?;
        let st = self.state(backend_ref).await?;
        if st == MachineState::Hibernated {
            self.discard_saved_state(backend_ref).await?;
        } else if st != MachineState::Stopped {
            self.stop(backend_ref, false, 30).await?;
        }

        // Stage the reverted VM clone BEFORE modifying or deleting the live VM so a failed
        // `tart clone` (disk full, corrupted snapshot, interrupted) never destroys the live VM.
        let suffix = Uuid::new_v4().simple().to_string();
        let staged_name = format!("{backend_ref}{SNAP_SEPARATOR}revert-{suffix}");
        let cl = self
            .run_tart(
                &["clone".into(), clone_name.clone(), staged_name.clone()],
                Duration::from_secs(90),
            )
            .await?;
        if cl.exit_code != 0 {
            self.delete_best_effort(&staged_name).await;
            return Err(RpcError::backend(
                format!("Couldn't clone snapshot back: {}", cl.stderr.trim()),
                None,
            ));
        }

        // Atomically swap live VM -> backup -> staged -> live via `tart rename`, rolling back
        // on failure and only deleting the old backup after the restored VM is in place.
        let backup_name = format!("{backend_ref}{SNAP_SEPARATOR}backup-{suffix}");
        let move_old = self
            .run_tart(
                &["rename".into(), backend_ref.to_owned(), backup_name.clone()],
                Duration::from_secs(60),
            )
            .await?;
        if move_old.exit_code == 0 {
            let move_new = self
                .run_tart(
                    &["rename".into(), staged_name.clone(), backend_ref.to_owned()],
                    Duration::from_secs(60),
                )
                .await?;
            if move_new.exit_code != 0 {
                // Roll back the live VM name so it is never lost.
                let _ = self
                    .run_tart(
                        &["rename".into(), backup_name, backend_ref.to_owned()],
                        Duration::from_secs(60),
                    )
                    .await;
                self.delete_best_effort(&staged_name).await;
                return Err(RpcError::backend(
                    format!(
                        "Couldn't promote reverted snapshot into '{backend_ref}': {}",
                        move_new.stderr.trim()
                    ),
                    None,
                ));
            }
            self.delete_best_effort(&backup_name).await;
        } else {
            self.delete_best_effort(&staged_name).await;
            return Err(RpcError::backend(
                format!(
                    "Couldn't move live VM aside during revert: {}",
                    move_old.stderr.trim()
                ),
                None,
            ));
        }

        // Clean up any stale saved memory image or VirtioFS transfer staging files while
        // preserving `<data_dir>/meta/<backend_ref>.json` instance ownership intact.
        let _ = self.discard_saved_state(backend_ref).await;
        self.cleanup_staging(backend_ref).await;
        Ok(())
    }

    /// Delete an offline APFS snapshot clone, preserving its metadata sidecar if `tart delete` fails.
    pub async fn delete_snapshot(&self, backend_ref: &str, name: &str) -> Result<(), RpcError> {
        validate_vm_ident(backend_ref, "VM name")?;
        validate_vm_ident(name, "snapshot name")?;
        let clone_name = snap_vm_name(backend_ref, name);
        let out = self
            .run_tart(&["delete".into(), clone_name], Duration::from_secs(60))
            .await?;
        if out.exit_code != 0 {
            let msg = out.stderr.trim();
            if is_not_found_stderr(msg) {
                return Err(RpcError::not_found(format!(
                    "Snapshot {name:?} for {backend_ref}"
                )));
            }
            return Err(RpcError::backend(
                format!("Couldn't delete APFS snapshot clone for {name:?}: {msg}"),
                None,
            ));
        }
        let _ = tokio::fs::remove_file(self.snap_meta_path(backend_ref, name)).await;
        Ok(())
    }

    /// Push a staged host file into the guest via VirtioFS (enforcing `0600`), falling back to
    /// `tart exec -i` base64 stdin piping (never placing secrets in argv).
    pub async fn push_staged_file(
        &self,
        backend_ref: &str,
        staged_host_path: &Path,
        guest_path: &str,
    ) -> Result<u64, RpcError> {
        validate_vm_ident(backend_ref, "VM name")?;
        let size = tokio::fs::metadata(staged_host_path)
            .await
            .map_err(|e| RpcError::backend(format!("Staged file missing: {e}"), None))?
            .len();

        let file_name = staged_host_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| RpcError::backend("Invalid staged filename", None))?;
        let guest_share_path = format!("{GUEST_VIRTIOFS_DIR}/{file_name}");

        // Primary path: VirtioFS share copy inside the guest (fast, handles large .pkg files cleanly).
        // Uses `--` before path operands and enforces `0600` mode for secret safety.
        let cp_out = self
            .exec(
                backend_ref,
                "/bin/sh",
                &[
                    "-c".into(),
                    "if [ -f \"$1\" ]; then umask 077 && sudo cp -- \"$1\" \"$2\" && sudo chmod -- 0600 \"$2\" && exit 0; else exit 44; fi"
                        .into(),
                    "sh".into(),
                    guest_share_path,
                    guest_path.to_owned(),
                ],
                120,
            )
            .await?;
        if cp_out.exit_code == 0 {
            return Ok(size);
        }

        // Fallback for VMs started without VirtioFS: pipe base64 via `tart exec -i` stdin
        // so file contents (e.g. pack registration secrets) never appear in host/guest argv.
        if cp_out.exit_code == 44 && size <= MAX_BASE64_FALLBACK_BYTES {
            let bytes = tokio::fs::read(staged_host_path)
                .await
                .map_err(|e| RpcError::backend(format!("Couldn't read staged file: {e}"), None))?;
            let encoded = B64.encode(&bytes);
            let args = vec![
                "exec".into(),
                "-i".into(),
                backend_ref.to_owned(),
                "/bin/sh".into(),
                "-c".into(),
                "umask 077 && base64 -D | sudo sh -c 'cat > \"$1\" && chmod -- 0600 \"$1\"' sh \"$1\""
                    .into(),
                "sh".into(),
                guest_path.to_owned(),
            ];
            let res = self
                .run_tart_with_stdin(&args, encoded.as_bytes(), Duration::from_secs(120))
                .await?;
            if res.exit_code != 0 {
                return Err(RpcError::backend(
                    format!(
                        "Couldn't write {guest_path} in guest via stdin fallback: {}",
                        res.stderr.trim()
                    ),
                    None,
                ));
            }
            return Ok(size);
        }

        Err(RpcError::backend(
            format!(
                "Couldn't copy file to {guest_path} in guest (exit {}): {}",
                cp_out.exit_code,
                cp_out.stderr.trim()
            ),
            None,
        ))
    }

    /// Pull a guest file into `staged_host_path` via VirtioFS (verified with `O_NOFOLLOW` +
    /// `fstat().is_file()`), falling back to bounded base64 stdout streaming up to 16 MiB.
    pub async fn pull_to_staged_file(
        &self,
        backend_ref: &str,
        guest_path: &str,
        staged_host_path: &Path,
    ) -> Result<u64, RpcError> {
        validate_vm_ident(backend_ref, "VM name")?;
        if let Some(parent) = staged_host_path.parent() {
            ensure_private_dir(parent).await?;
        }
        let file_name = staged_host_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| RpcError::backend("Invalid staged filename", None))?;
        let guest_share_path = format!("{GUEST_VIRTIOFS_DIR}/{file_name}");

        let cp_out = self
            .exec(
                backend_ref,
                "/bin/sh",
                &[
                    "-c".into(),
                    "if [ -d \"$2\" ]; then sudo cp -- \"$1\" \"$3\" && sudo chmod -- 0600 \"$3\" && exit 0; else exit 44; fi".into(),
                    "sh".into(),
                    guest_path.to_owned(),
                    GUEST_VIRTIOFS_DIR.to_owned(),
                    guest_share_path,
                ],
                120,
            )
            .await?;

        if cp_out.exit_code == 0 {
            // Verify with O_NOFOLLOW + fstat(is_file) so a malicious guest cannot plant a
            // VirtioFS symlink to a host secret file in `xfer/<vm>/pull-*.tmp`.
            let path = staged_host_path.to_path_buf();
            let len = tokio::task::spawn_blocking(move || -> Result<u64, RpcError> {
                let (_f, meta) = open_regular_nofollow_sync(&path)?;
                Ok(meta.len())
            })
            .await
            .map_err(|e| {
                RpcError::backend(format!("pull verification task panicked: {e}"), None)
            })??;
            return Ok(len);
        }

        // Base64 fallback for files up to `MAX_BASE64_FALLBACK_BYTES` when VirtioFS isn't mounted.
        // Uses a dedicated stdout cap sized for 16 MiB base64 and fails explicitly on truncation
        // instead of silently decoding a 256 KiB truncated payload.
        if cp_out.exit_code == 44 {
            let max_b64_stdout = (MAX_BASE64_FALLBACK_BYTES as usize).div_ceil(3) * 4 + 4096;
            let args = vec![
                "exec".into(),
                backend_ref.to_owned(),
                "/bin/sh".into(),
                "-c".into(),
                "sudo base64 -i \"$1\"".into(),
                "sh".into(),
                guest_path.to_owned(),
            ];
            let (b64_out, truncated) = self
                .run_tart_bounded_stdout(&args, max_b64_stdout, Duration::from_secs(60))
                .await?;
            if b64_out.exit_code != 0 {
                return Err(RpcError::backend(
                    format!(
                        "Couldn't read {guest_path} from guest: {}",
                        b64_out.stderr.trim()
                    ),
                    None,
                ));
            }
            if truncated {
                return Err(RpcError::invalid(
                    format!(
                        "Guest file {guest_path} exceeds the {MAX_BASE64_FALLBACK_BYTES}-byte base64 fallback limit"
                    ),
                    Some("Restart the VM with VirtioFS enabled or pull a smaller file."),
                ));
            }
            let compact: String = b64_out
                .stdout
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            let decoded = B64
                .decode(compact.as_bytes())
                .map_err(|e| RpcError::backend(format!("Invalid base64 from guest: {e}"), None))?;
            if (decoded.len() as u64) > MAX_BASE64_FALLBACK_BYTES {
                return Err(RpcError::invalid(
                    format!(
                        "Guest file {guest_path} ({} bytes) exceeds the {MAX_BASE64_FALLBACK_BYTES}-byte base64 fallback limit",
                        decoded.len()
                    ),
                    None,
                ));
            }
            let mut opts = tokio::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                #[expect(
                    clippy::cast_possible_wrap,
                    reason = "POSIX O_NOFOLLOW bit fits cleanly in c_int on Unix targets"
                )]
                let nofollow = rustix::fs::OFlags::NOFOLLOW.bits() as i32;
                opts.mode(0o600).custom_flags(nofollow);
            }
            let mut file = opts.open(staged_host_path).await.map_err(|e| {
                RpcError::backend(format!("Couldn't create staged file: {e}"), None)
            })?;
            file.write_all(&decoded)
                .await
                .map_err(|e| RpcError::backend(format!("Couldn't save pulled file: {e}"), None))?;
            file.flush()
                .await
                .map_err(|e| RpcError::backend(format!("Couldn't flush pulled file: {e}"), None))?;
            return Ok(decoded.len() as u64);
        }

        Err(RpcError::backend(
            format!(
                "Couldn't pull {guest_path} from guest (exit {}): {}",
                cp_out.exit_code,
                cp_out.stderr.trim()
            ),
            None,
        ))
    }

    /// Fallback guest screenshot via `/usr/sbin/screencapture` into VirtioFS staging, read safely
    /// with `O_NOFOLLOW`, 32 MiB cap, and PNG magic validation.
    pub async fn screenshot(&self, backend_ref: &str) -> Result<Vec<u8>, RpcError> {
        validate_vm_ident(backend_ref, "VM name")?;
        let dir = self.checked_staging_dir(backend_ref)?;
        ensure_private_dir(&dir).await?;
        let fname = format!("shot-{}.png", Uuid::new_v4().simple());
        let host_file = dir.join(&fname);
        let guest_file = format!("{GUEST_VIRTIOFS_DIR}/{fname}");

        let exec_res = self
            .exec(
                backend_ref,
                "/usr/sbin/screencapture",
                &["-x".into(), "-t".into(), "png".into(), guest_file],
                15,
            )
            .await;

        let out = match exec_res {
            Ok(out) => out,
            Err(err) => {
                let _ = tokio::fs::remove_file(&host_file).await;
                return Err(err);
            }
        };

        let host_file_read = host_file.clone();
        let read_res =
            tokio::task::spawn_blocking(move || read_guest_screenshot_safe(&host_file_read))
                .await
                .map_err(|e| {
                    RpcError::backend(format!("screenshot read task panicked: {e}"), None)
                })?;
        let _ = tokio::fs::remove_file(&host_file).await;

        let bytes = match read_res {
            Ok(b) => b,
            Err(e)
                if e.code == crate::RpcErrorCode::Forbidden
                    || e.code == crate::RpcErrorCode::Invalid =>
            {
                return Err(e);
            }
            Err(_) => {
                return Err(RpcError::unsupported(
                    "Screenshots on macOS",
                    Some(
                        "macOS Screen Recording permission (TCC) is required inside the guest, or open the browser VNC console instead.",
                    ),
                ));
            }
        };

        if out.exit_code == 0 && !bytes.is_empty() {
            Ok(bytes)
        } else {
            Err(RpcError::unsupported(
                "Screenshots on macOS",
                Some(
                    "macOS Screen Recording permission (TCC) is required inside the guest, or open the browser VNC console instead.",
                ),
            ))
        }
    }
}

/// Safely read a guest-written PNG screenshot from the VirtioFS transfer directory using
/// `O_NOFOLLOW` + regular-file verification, bounding total bytes to [`MAX_GUEST_SCREENSHOT_BYTES`]
/// and validating [`lab_core::png::PNG_MAGIC`].
pub(crate) fn read_guest_screenshot_safe(path: &Path) -> Result<Vec<u8>, RpcError> {
    let (file, meta) = open_regular_nofollow_sync(path)?;
    if meta.len() > MAX_GUEST_SCREENSHOT_BYTES {
        return Err(RpcError::invalid(
            format!(
                "Guest screenshot ({} bytes) exceeds the {MAX_GUEST_SCREENSHOT_BYTES}-byte limit",
                meta.len()
            ),
            None,
        ));
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(4 * 1024 * 1024));
    let cap = MAX_GUEST_SCREENSHOT_BYTES.saturating_add(1);
    file.take(cap)
        .read_to_end(&mut bytes)
        .map_err(|e| RpcError::backend(format!("Couldn't read guest screenshot: {e}"), None))?;
    if (bytes.len() as u64) > MAX_GUEST_SCREENSHOT_BYTES {
        return Err(RpcError::invalid(
            format!("Guest screenshot exceeded the {MAX_GUEST_SCREENSHOT_BYTES}-byte limit"),
            None,
        ));
    }
    if !bytes.starts_with(lab_core::png::PNG_MAGIC) {
        return Err(RpcError::invalid(
            "Guest screenshot is not a valid PNG image",
            None,
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::super::process::tests::runner_for_script;
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn revert_does_not_delete_live_vm_when_clone_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let log_file = tmp.path().join("tart.log");
        let runner = runner_for_script(
            tmp.path(),
            "fake-tart.sh",
            &format!(
                "#!/bin/sh\n\
                 echo \"$*\" >> '{}'\n\
                 case \"$1\" in\n\
                   get) echo '{{\"CPU\":4,\"Memory\":8192,\"Disk\":50,\"State\":\"stopped\",\"Running\":false,\"OS\":\"darwin\"}}'; exit 0 ;;\n\
                   clone) echo 'simulated ENOSPC during clone' >&2; exit 1 ;;\n\
                   *) exit 0 ;;\n\
                 esac\n",
                log_file.display()
            ),
        );

        let err = runner.revert("tl-live-vm", "clean").await.unwrap_err();
        assert!(
            err.message.contains("Couldn't clone snapshot back"),
            "{err:?}"
        );
        let calls = std::fs::read_to_string(&log_file).unwrap();
        assert!(
            !calls.lines().any(|l| l == "delete tl-live-vm"),
            "revert must never delete live VM when clone fails; calls:\n{calls}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn virtiofs_symlink_is_rejected_for_screenshot_and_pull_and_b64_over_192kib_roundtrips() {
        let tmp = tempfile::tempdir().unwrap();
        let secret_file = tmp.path().join("host-secret.txt");
        std::fs::write(&secret_file, b"TOP_SECRET_TOKEN").unwrap();

        // 1. Symlink in screenshot staging is rejected via O_NOFOLLOW; non-PNG rejected via PNG_MAGIC.
        let sym_shot = tmp.path().join("shot-sym.png");
        std::os::unix::fs::symlink(&secret_file, &sym_shot).unwrap();
        let err = read_guest_screenshot_safe(&sym_shot).unwrap_err();
        assert_eq!(err.code, crate::RpcErrorCode::Forbidden, "{err:?}");

        let bad_png = tmp.path().join("shot-bad.png");
        std::fs::write(&bad_png, b"not a png file").unwrap();
        let err = read_guest_screenshot_safe(&bad_png).unwrap_err();
        assert_eq!(err.code, crate::RpcErrorCode::Invalid, "{err:?}");

        let mut good_png_bytes = Vec::from(lab_core::png::PNG_MAGIC);
        good_png_bytes.extend_from_slice(b"rest-of-png");
        let good_png = tmp.path().join("shot-ok.png");
        std::fs::write(&good_png, &good_png_bytes).unwrap();
        assert_eq!(
            read_guest_screenshot_safe(&good_png).unwrap(),
            good_png_bytes
        );

        // 2. Base64 fallback > 192 KiB (256 KiB payload) round-trips byte-exact without truncation!
        let payload: Vec<u8> = (0..(256 * 1024))
            .map(|i| ((i * 31 + 7) % 251) as u8)
            .collect();
        let b64_file = tmp.path().join("payload.b64");
        std::fs::write(&b64_file, B64.encode(&payload)).unwrap();

        let runner = runner_for_script(
            tmp.path(),
            "fake-tart-b64.sh",
            &format!(
                "#!/bin/sh\n\
                 case \"$*\" in\n\
                   *\"base64 -i\"*) cat '{}'; exit 0 ;;\n\
                   *\"sudo cp --\"*) exit 44 ;;\n\
                   *) exit 1 ;;\n\
                 esac\n",
                b64_file.display()
            ),
        );

        let staged_out = tmp.path().join("data/xfer/tl-vm1/pull-big.tmp");
        let n = runner
            .pull_to_staged_file("tl-vm1", "/tmp/big.bin", &staged_out)
            .await
            .unwrap();
        assert_eq!(n, payload.len() as u64);
        assert_eq!(std::fs::read(&staged_out).unwrap(), payload);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn guest_file_transfer_commands_use_bsd_compatible_chmod_and_base64() {
        let tmp = tempfile::tempdir().unwrap();
        let argv_log = tmp.path().join("argv.log");
        let staged_in = tmp.path().join("params.json");
        std::fs::write(&staged_in, b"{}").unwrap();

        let runner = runner_for_script(
            tmp.path(),
            "fake-tart-bsd.sh",
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{}'\n\
                 case \"$*\" in\n\
                   *\"base64 -i\"*) printf 'e30='; exit 0 ;;\n\
                   *\"base64 -D\"*) cat >/dev/null; exit 0 ;;\n\
                   *\"sudo cp --\"*) exit 44 ;;\n\
                   *) exit 0 ;;\n\
                 esac\n",
                argv_log.display()
            ),
        );

        runner
            .push_staged_file("tl-vm1", &staged_in, "/var/tmp/params.json")
            .await
            .unwrap();
        let staged_out = tmp.path().join("data/xfer/tl-vm1/pull.tmp");
        runner
            .pull_to_staged_file("tl-vm1", "/var/tmp/params.json", &staged_out)
            .await
            .unwrap();

        let logged = std::fs::read_to_string(&argv_log).unwrap();
        assert!(
            logged.contains("chmod -- 0600"),
            "missing BSD chmod:\n{logged}"
        );
        assert!(
            logged.contains("base64 -i \"$1\""),
            "missing BSD base64:\n{logged}"
        );
        assert!(
            !logged.contains("chmod 0600 --"),
            "GNU-only chmod syntax:\n{logged}"
        );
        assert!(
            !logged.contains("chmod 600 --"),
            "GNU-only chmod syntax:\n{logged}"
        );
        assert!(
            !logged.contains("base64 -i --"),
            "invalid BSD base64 syntax:\n{logged}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delete_and_delete_snapshot_preserve_metadata_when_tart_delete_fails_and_reject_snap_names()
     {
        let tmp = tempfile::tempdir().unwrap();
        let runner = runner_for_script(
            tmp.path(),
            "fake-tart-fail-del.sh",
            "#!/bin/sh\n\
             case \"$1\" in\n\
               get) echo '{\"CPU\":4,\"Memory\":8192,\"Disk\":50,\"State\":\"stopped\",\"Running\":false,\"OS\":\"darwin\"}'; exit 0 ;;\n\
               delete) echo 'disk busy' >&2; exit 1 ;;\n\
               *) exit 0 ;;\n\
             esac\n",
        );

        // Reject --snap-- names on start/delete/resize/revert/delete_snapshot.
        assert_eq!(
            runner
                .start("tl-vm1--snap--clean", 1)
                .await
                .unwrap_err()
                .code,
            crate::RpcErrorCode::Invalid
        );
        assert_eq!(
            runner.delete("tl-vm1--snap--clean").await.unwrap_err().code,
            crate::RpcErrorCode::Invalid
        );
        assert_eq!(
            runner
                .resize(
                    "tl-vm1--snap--clean",
                    &lab_core::Resources {
                        vcpus: 4,
                        memory_mib: 8192,
                        disk_gib: 50,
                    }
                )
                .await
                .unwrap_err()
                .code,
            crate::RpcErrorCode::Invalid
        );
        assert_eq!(
            runner
                .revert("tl-vm1--snap--clean", "s1")
                .await
                .unwrap_err()
                .code,
            crate::RpcErrorCode::Invalid
        );
        assert_eq!(
            runner
                .delete_snapshot("tl-vm1--snap--clean", "s1")
                .await
                .unwrap_err()
                .code,
            crate::RpcErrorCode::Invalid
        );

        // Write VM metadata + snapshot metadata.
        runner
            .write_meta(
                "tl-vm1",
                &super::super::process::VmMetadata {
                    instance_id: "inst-1".into(),
                    oci_image: None,
                    cloned_from: None,
                    cloned_from_snapshot: None,
                    created_at: OffsetDateTime::now_utc(),
                },
            )
            .await
            .unwrap();
        let snap_meta = runner.snap_meta_path("tl-vm1", "clean");
        std::fs::create_dir_all(snap_meta.parent().unwrap()).unwrap();
        std::fs::write(&snap_meta, "{}").unwrap();

        // Failing `tart delete` on snapshot MUST fail and preserve snapshot metadata.
        assert!(runner.delete_snapshot("tl-vm1", "clean").await.is_err());
        assert!(
            snap_meta.exists(),
            "snapshot metadata must be preserved on failed tart delete"
        );

        // Failing `tart delete` on VM MUST fail and preserve VM ownership metadata.
        assert!(runner.delete("tl-vm1").await.is_err());
        assert!(
            runner.meta_path("tl-vm1").exists(),
            "VM ownership metadata must be preserved when tart delete fails"
        );
    }
}
