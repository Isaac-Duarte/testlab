//! Offline APFS copy-on-write snapshot operations, VirtioFS / base64 guest file transfer,
//! and guest screenshot helpers for [`RealTartRunner`].

use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use lab_core::{MachineState, Snapshot};
use time::OffsetDateTime;
use uuid::Uuid;

use super::parse::{SNAP_SEPARATOR, is_snapshot_clone, snap_vm_name, validate_safe_ident};
use super::process::{GUEST_VIRTIOFS_DIR, SnapMetadata, create_private_file, ensure_private_dir};
use super::{RealTartRunner, TartRunner as _};
use crate::RpcError;
use tokio::io::AsyncWriteExt as _;

/// Maximum file size for the base64 `tart exec` fallback when VirtioFS isn't mounted (16 MiB).
const MAX_BASE64_FALLBACK_BYTES: u64 = 16 * 1024 * 1024;

impl RealTartRunner {
    pub(super) async fn snapshots_impl(
        &self,
        backend_ref: &str,
    ) -> Result<Vec<Snapshot>, RpcError> {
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

    pub(super) async fn snapshot_impl(
        &self,
        backend_ref: &str,
        name: &str,
        description: &str,
    ) -> Result<(), RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        validate_safe_ident(name, "snapshot name")?;
        if is_snapshot_clone(backend_ref) || is_snapshot_clone(name) {
            return Err(RpcError::invalid(
                "VM and snapshot names must not contain reserved snapshot separator",
                None,
            ));
        }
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
        let write_res: Result<(), RpcError> = async {
            tokio::fs::create_dir_all(self.snap_dir(backend_ref))
                .await
                .map_err(|e| {
                    RpcError::backend(format!("Couldn't create snapshot dir: {e}"), None)
                })?;
            let meta = SnapMetadata {
                name: name.to_owned(),
                description: description.to_owned(),
                created_at: OffsetDateTime::now_utc(),
            };
            let json = serde_json::to_string_pretty(&meta).map_err(|e| {
                RpcError::backend(format!("Couldn't encode snapshot metadata: {e}"), None)
            })?;
            tokio::fs::write(self.snap_meta_path(backend_ref, name), json)
                .await
                .map_err(|e| {
                    RpcError::backend(format!("Couldn't write snapshot metadata: {e}"), None)
                })
        }
        .await;
        if let Err(err) = write_res {
            let _ = self
                .run_tart(&["delete".into(), clone_name], Duration::from_secs(30))
                .await;
            return Err(err);
        }
        Ok(())
    }

    pub(super) async fn revert_impl(&self, backend_ref: &str, name: &str) -> Result<(), RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        validate_safe_ident(name, "snapshot name")?;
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
            let _ = self
                .run_tart(&["delete".into(), staged_name], Duration::from_secs(30))
                .await;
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
                let _ = self
                    .run_tart(&["delete".into(), staged_name], Duration::from_secs(30))
                    .await;
                return Err(RpcError::backend(
                    format!(
                        "Couldn't promote reverted snapshot into '{backend_ref}': {}",
                        move_new.stderr.trim()
                    ),
                    None,
                ));
            }
            let _ = self
                .run_tart(&["delete".into(), backup_name], Duration::from_secs(60))
                .await;
        } else {
            // `tart rename` failed: keep the live VM intact and clean up our staging clone.
            let _ = self
                .run_tart(&["delete".into(), staged_name], Duration::from_secs(30))
                .await;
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
        if let Ok(dir) = self.checked_staging_dir(backend_ref) {
            let _ = tokio::fs::remove_dir_all(dir).await;
        }
        Ok(())
    }

    pub(super) async fn delete_snapshot_impl(
        &self,
        backend_ref: &str,
        name: &str,
    ) -> Result<(), RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        validate_safe_ident(name, "snapshot name")?;
        let clone_name = snap_vm_name(backend_ref, name);
        let _ = self
            .run_tart(&["delete".into(), clone_name], Duration::from_secs(60))
            .await?;
        let _ = tokio::fs::remove_file(self.snap_meta_path(backend_ref, name)).await;
        Ok(())
    }

    pub(super) async fn push_staged_file_impl(
        &self,
        backend_ref: &str,
        staged_host_path: &Path,
        guest_path: &str,
    ) -> Result<u64, RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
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
        let cp_out = self
            .exec(
                backend_ref,
                "/bin/sh",
                &[
                    "-c".into(),
                    "if [ -f \"$1\" ]; then sudo cp \"$1\" \"$2\" && exit 0; else exit 44; fi"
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
                "umask 077 && base64 -D | sudo sh -c 'cat > \"$1\" && chmod 0600 \"$1\"' sh \"$1\""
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

    pub(super) async fn pull_to_staged_file_impl(
        &self,
        backend_ref: &str,
        guest_path: &str,
        staged_host_path: &Path,
    ) -> Result<u64, RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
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
                    "if [ -d \"$2\" ]; then sudo cp \"$1\" \"$3\" && sudo chmod 600 \"$3\" && exit 0; else exit 44; fi".into(),
                    "sh".into(),
                    guest_path.to_owned(),
                    GUEST_VIRTIOFS_DIR.to_owned(),
                    guest_share_path,
                ],
                120,
            )
            .await?;

        if cp_out.exit_code == 0 {
            let meta = tokio::fs::metadata(staged_host_path).await.map_err(|e| {
                RpcError::backend(format!("Pulled file missing in staging dir: {e}"), None)
            })?;
            return Ok(meta.len());
        }

        // Base64 fallback for small files when VirtioFS share isn't mounted.
        if cp_out.exit_code == 44 {
            let b64_out = self
                .exec(
                    backend_ref,
                    "/bin/sh",
                    &[
                        "-c".into(),
                        "sudo base64 -i \"$1\"".into(),
                        "sh".into(),
                        guest_path.to_owned(),
                    ],
                    60,
                )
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
            let compact: String = b64_out
                .stdout
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            let decoded = B64
                .decode(compact.as_bytes())
                .map_err(|e| RpcError::backend(format!("Invalid base64 from guest: {e}"), None))?;
            let mut file = create_private_file(staged_host_path).await?;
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

    pub(super) async fn screenshot_impl(&self, backend_ref: &str) -> Result<Vec<u8>, RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        let dir = self.checked_staging_dir(backend_ref)?;
        ensure_private_dir(&dir).await?;
        let fname = format!("shot-{}.png", Uuid::new_v4().simple());
        let host_file = dir.join(&fname);
        let guest_file = format!("{GUEST_VIRTIOFS_DIR}/{fname}");

        let out = self
            .exec(
                backend_ref,
                "screencapture",
                &["-x".into(), "-t".into(), "png".into(), guest_file],
                15,
            )
            .await?;

        let png = tokio::fs::read(&host_file).await.ok();
        let _ = tokio::fs::remove_file(&host_file).await;

        match png {
            Some(bytes) if out.exit_code == 0 && !bytes.is_empty() => Ok(bytes),
            _ => Err(RpcError::unsupported(
                "Screenshots on macOS",
                Some(
                    "macOS Screen Recording permission (TCC) is required inside the guest, or open the browser VNC console instead.",
                ),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::config::NodeConfig;

    #[cfg(unix)]
    #[tokio::test]
    async fn revert_does_not_delete_live_vm_when_clone_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let log_file = tmp.path().join("tart.log");
        let script = tmp.path().join("fake-tart.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 echo \"$*\" >> '{}'\n\
                 case \"$1\" in\n\
                   get)\n\
                     echo '{{\"CPU\":4,\"Memory\":8192,\"Disk\":50,\"State\":\"stopped\",\"Running\":false,\"OS\":\"darwin\"}}'\n\
                     exit 0\n\
                     ;;\n\
                   clone)\n\
                     echo 'simulated ENOSPC during clone' >&2\n\
                     exit 1\n\
                     ;;\n\
                   delete)\n\
                     exit 0\n\
                     ;;\n\
                   *)\n\
                     exit 0\n\
                     ;;\n\
                 esac\n",
                log_file.display()
            ),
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
        let runner = RealTartRunner::new(&cfg).with_tart_home(tmp.path().join("tart-home"));

        let err = runner.revert_impl("tl-live-vm", "clean").await.unwrap_err();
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
}
