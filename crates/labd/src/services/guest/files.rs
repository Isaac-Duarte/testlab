//! Guest file push and pull services.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use lab_core::{
    GuestPullFileRequest, GuestPullFileResponse, GuestPushFileRequest, LabError, LabResult,
    Machine, OsFamily, Provider,
};
use tokio::io::AsyncReadExt as _;
use uuid::Uuid;

use super::{load_running_guest, require_hitl_unpaused};
use crate::auth::CurrentUser;
use crate::services::machines::{audit, node_for_machine};
use crate::state::AppState;

/// Maximum decoded file size for guest file push and pull (16 MiB).
pub const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;

/// Default byte cap for `POST /api/machines/{id}/files/pull` (4 MiB).
pub(crate) const DEFAULT_PULL_MAX_BYTES: u32 = 4 * 1024 * 1024;

/// Axum body limit for `POST /api/machines/{id}/files/push` (fits 16 MiB base64 + JSON envelope).
pub(crate) const PUSH_BODY_LIMIT_BYTES: usize = 24 * 1024 * 1024;

const MAX_PATH_LEN: usize = 4096;

fn validate_guest_path(path: &str) -> LabResult<()> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(LabError::invalid("File path must not be empty", None).on_field("path"));
    }
    if path.len() > MAX_PATH_LEN {
        return Err(LabError::invalid(
            format!("File path exceeds {MAX_PATH_LEN} characters"),
            None,
        )
        .on_field("path"));
    }
    if path.contains('\0') {
        return Err(
            LabError::invalid("File path must not contain NUL bytes", None).on_field("path"),
        );
    }
    if path.ends_with('/') || path.ends_with('\\') {
        return Err(LabError::invalid(
            "File path must point to a file, not a directory",
            Some("Provide a full file path such as /tmp/test.txt or C:\\Temp\\test.txt."),
        )
        .on_field("path"));
    }
    Ok(())
}

/// Write a base64-encoded file into a running guest via the guest agent (max 16 MiB decoded).
pub(crate) async fn push_file(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &GuestPushFileRequest,
) -> LabResult<()> {
    validate_guest_path(&req.path)?;
    // Reject absurdly large base64 strings before allocating the decode buffer.
    let max_b64_len = (MAX_FILE_BYTES / 3 + 2) * 4 + 1024;
    if req.content_base64.len() > max_b64_len {
        return Err(LabError::invalid(
            format!("File exceeds the {} MiB limit", MAX_FILE_BYTES >> 20),
            None,
        )
        .on_field("content_base64"));
    }
    let bytes = B64.decode(&req.content_base64).map_err(|e| {
        LabError::invalid(
            format!("content_base64 is not valid base64: {e}"),
            Some("Encode the file using standard base64 without whitespace."),
        )
        .on_field("content_base64")
    })?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(LabError::invalid(
            format!("File exceeds the {} MiB limit", MAX_FILE_BYTES >> 20),
            None,
        )
        .on_field("content_base64"));
    }

    let m = load_running_guest(st, user, id).await?;
    require_hitl_unpaused(st, m.id).await?;
    let provider = node_for_machine(st, &m).await?.provider();

    let dir = tempfile::tempdir().map_err(crate::error::internal)?;
    let local = dir.path().join("payload");
    tokio::fs::write(&local, &bytes)
        .await
        .map_err(crate::error::internal)?;

    let push_res = match provider.require_guest() {
        Ok(guest) => guest.push_file(&m.backend_ref, &local, &req.path).await,
        Err(e) => Err(e),
    };
    let written = match push_res {
        Ok(n) => n,
        Err(e) => return Err(crate::guest::explain_no_agent(st, &m, e).await),
    };

    audit(
        st,
        user,
        "machine.file_push",
        &m,
        serde_json::json!({
            "path": &req.path,
            "size_bytes": written,
        }),
    )
    .await?;

    Ok(())
}

/// Best-effort pre-check of a guest file's byte length before `pull_file` copies it onto the
/// controller's temporary directory, rejecting files above [`MAX_FILE_BYTES`] upfront.
async fn preflight_guest_file_size(
    m: &Machine,
    provider: &dyn Provider,
    guest_path: &str,
) -> Option<u64> {
    let guest = provider.as_guest()?;
    let out = match m.os {
        OsFamily::Windows => {
            let b64 = B64.encode(guest_path.as_bytes());
            let script = format!(
                "$p = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{b64}')); \
                 if (Test-Path -LiteralPath $p -PathType Leaf) {{ \
                   Write-Output ('TL_SIZE=' + (Get-Item -LiteralPath $p).Length) \
                 }}"
            );
            let args = vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                script,
            ];
            guest
                .exec(
                    &m.backend_ref,
                    crate::images::golden::POWERSHELL,
                    &args,
                    Some(Duration::from_secs(10)),
                )
                .await
                .ok()?
        }
        OsFamily::Linux | OsFamily::MacOs => {
            let b64 = B64.encode(guest_path.as_bytes());
            let script = format!(
                "P=$(printf '%s' '{b64}' | base64 -d 2>/dev/null || printf '%s' '{b64}' | base64 -D 2>/dev/null); \
                 if [ -f \"$P\" ]; then \
                   SZ=$(stat -c %s -- \"$P\" 2>/dev/null || stat -f %z -- \"$P\" 2>/dev/null || true); \
                   if [ -n \"$SZ\" ]; then printf 'TL_SIZE=%s\\n' \"$SZ\"; fi; \
                 fi"
            );
            let args = vec!["-lc".into(), script];
            guest
                .exec(
                    &m.backend_ref,
                    "/bin/sh",
                    &args,
                    Some(Duration::from_secs(10)),
                )
                .await
                .ok()?
        }
    };
    if out.exit_code != 0 {
        return None;
    }
    out.stdout.lines().rev().find_map(|line| {
        line.trim()
            .strip_prefix("TL_SIZE=")
            .and_then(|v| v.trim().parse::<u64>().ok())
    })
}

/// Read a file from a running guest via the guest agent, returning base64 contents.
pub(crate) async fn pull_file(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &GuestPullFileRequest,
) -> LabResult<GuestPullFileResponse> {
    validate_guest_path(&req.path)?;
    let max_bytes = req.max_bytes.unwrap_or(DEFAULT_PULL_MAX_BYTES);
    let max_allowed = MAX_FILE_BYTES as u32;
    if !(1..=max_allowed).contains(&max_bytes) {
        return Err(LabError::invalid(
            format!("max_bytes must be between 1 and {max_allowed}"),
            None,
        )
        .on_field("max_bytes"));
    }

    let m = load_running_guest(st, user, id).await?;
    require_hitl_unpaused(st, m.id).await?;
    let provider = node_for_machine(st, &m).await?.provider();

    // Reject multi-GiB guest files BEFORE streaming them onto controller `/tmp`.
    if let Some(remote_size) = preflight_guest_file_size(&m, provider.as_ref(), &req.path).await
        && remote_size > MAX_FILE_BYTES as u64
    {
        return Err(LabError::invalid(
            format!(
                "Guest file exceeds the {} MiB pull limit ({remote_size} bytes)",
                MAX_FILE_BYTES >> 20
            ),
            Some("Inspect or compress large files inside the guest before pulling them."),
        )
        .on_field("path"));
    }

    let dir = tempfile::tempdir().map_err(crate::error::internal)?;
    let local = dir.path().join("pulled");
    let pull_res = match provider.require_guest() {
        Ok(guest) => guest.pull_file(&m.backend_ref, &req.path, &local).await,
        Err(e) => Err(e),
    };
    if let Err(e) = pull_res {
        return Err(crate::guest::explain_no_agent(st, &m, e).await);
    }

    let size_bytes = tokio::fs::metadata(&local)
        .await
        .map_err(crate::error::internal)?
        .len();
    if size_bytes > MAX_FILE_BYTES as u64 {
        return Err(LabError::invalid(
            format!(
                "Guest file exceeds the {} MiB pull limit ({size_bytes} bytes)",
                MAX_FILE_BYTES >> 20
            ),
            Some("Inspect or compress large files inside the guest before pulling them."),
        )
        .on_field("path"));
    }
    let cap = u64::from(max_bytes);
    let mut buf = Vec::with_capacity(size_bytes.min(cap) as usize);
    let f = tokio::fs::File::open(&local)
        .await
        .map_err(crate::error::internal)?;
    f.take(cap)
        .read_to_end(&mut buf)
        .await
        .map_err(crate::error::internal)?;

    let truncated = size_bytes > cap;
    let content_base64 = B64.encode(&buf);

    audit(
        st,
        user,
        "machine.file_pull",
        &m,
        serde_json::json!({
            "path": &req.path,
            "size_bytes": size_bytes,
            "truncated": truncated,
        }),
    )
    .await?;

    Ok(GuestPullFileResponse {
        content_base64,
        size_bytes,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use lab_core::{ExecOutput, HitlRequest, MachineState, ProviderKind, Resources};

    use super::*;
    use crate::auth::{AuthMethod, CurrentUser};
    use crate::capacity::FixedProbe;
    use crate::config::Config;
    use crate::db::{self, TestDb};
    use crate::fake::FakeProvider;
    use crate::images::FakeImages;
    use crate::providers::{NodeHandle, NodeRegistry};
    use crate::secrets::SecretBox;
    use crate::state::Deps;
    use crate::test_support::{HeaderIdentity, roomy_host};

    #[tokio::test]
    async fn push_and_pull_enforce_hitl_pause_and_pull_size_cap() {
        let dir = tempfile::tempdir().unwrap();
        let test_db = TestDb::create().await.unwrap();
        let config = Config {
            data_dir: dir.path().to_owned(),
            database_url: test_db.url.clone(),
            ..Config::default()
        };
        let db = test_db.pool.clone();
        db::ensure_local_node(&db, ProviderKind::Libvirt, config.memory_reserve_mib)
            .await
            .unwrap();
        let provider = Arc::new(FakeProvider::new());
        let nodes = Arc::new(NodeRegistry::new());
        nodes.register(Arc::new(NodeHandle::local(
            "local",
            "Local",
            provider.clone(),
            config.memory_reserve_mib,
        )));
        let st = AppState::try_new(Deps {
            config,
            db: db.clone(),
            nodes,
            auth: Arc::new(HeaderIdentity),
            probe: Arc::new(FixedProbe::new(roomy_host())),
            images: Arc::new(FakeImages),
            secrets: Arc::new(SecretBox::ephemeral()),
        })
        .unwrap();
        let (user, _) = db::upsert_user(&db, "alice@example.com", "Alice")
            .await
            .unwrap();
        let cur = CurrentUser::new(user.clone(), AuthMethod::Dev);
        let mid = Uuid::new_v4();
        let bref = "tl-alice-files-hitl";
        provider.add_ours(
            bref,
            MachineState::Running,
            Resources {
                vcpus: 2,
                memory_mib: 2048,
                disk_gib: 25,
            },
        );
        let now = db::now();
        let m = Machine {
            id: mid,
            name: "files-hitl".into(),
            owner_id: user.id,
            owner_login: user.login,
            os: OsFamily::Linux,
            os_variant: "ubuntu-24.04-server".into(),
            provider: ProviderKind::Libvirt,
            node_id: "local".into(),
            node_name: "Local".into(),
            backend_ref: bref.into(),
            state: MachineState::Running,
            resources: Resources {
                vcpus: 2,
                memory_mib: 2048,
                disk_gib: 25,
            },
            packs: Vec::new(),
            ip_address: Some("192.168.122.11".into()),
            notes: String::new(),
            shared: false,
            imported: false,
            created_at: now,
            expires_at: None,
            keep_running: false,
            last_activity_at: None,
            idle_stop_at: None,
            idle_stopped_hours: None,
            state_changed_at: now,
            disk_used_gib: None,
            archive: None,
            network_condition: lab_core::NetworkCondition::normal(),
            network_error: None,
            stats: None,
            active_consoles: Vec::new(),
            forked_from_machine_id: None,
            forked_from_machine_name: None,
            forked_from_snapshot: None,
            iso_boot: false,
            attached_media: Vec::new(),
            hardware: None,
            thermal: None,
            battery: None,
            wifi: None,
            visibility: lab_core::MachineVisibility::Private,
            group_id: None,
            group_name: None,
            tags: Vec::new(),
            shares: Vec::new(),
            can_control: true,
        };
        db::insert_machine_on_node(&db, &m, "local").await.unwrap();

        // 1. Oversized guest file (> 16 MiB) is rejected BEFORE `pull_file` runs.
        let oversize = (MAX_FILE_BYTES as u64) + 1024;
        *provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_prog, _args| {
            Some(ExecOutput {
                exit_code: 0,
                stdout: format!("TL_SIZE={oversize}\n"),
                stderr: String::new(),
            })
        }));
        let err = pull_file(
            &st,
            &cur,
            mid,
            &GuestPullFileRequest {
                path: "/tmp/huge.bin".into(),
                max_bytes: None,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, LabError::Invalid { .. }), "{err:?}");
        assert!(
            !provider.calls().iter().any(|c| c.starts_with("pull_file:")),
            "provider.pull_file must not be called when preflight size exceeds MAX_FILE_BYTES"
        );

        // 2. When HITL-paused, both push_file and pull_file fail with 409 hitl_paused.
        crate::services::hitl::request_human(
            &st,
            &cur,
            mid,
            &HitlRequest {
                reason: "operator takeover".into(),
                action_summary: None,
            },
        )
        .await
        .unwrap();

        let push_err = push_file(
            &st,
            &cur,
            mid,
            &GuestPushFileRequest {
                path: "/tmp/a.txt".into(),
                content_base64: B64.encode(b"hi"),
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(push_err, LabError::Conflict { ref message, .. } if message.contains("hitl_paused")),
            "{push_err:?}"
        );

        let pull_err = pull_file(
            &st,
            &cur,
            mid,
            &GuestPullFileRequest {
                path: "/tmp/a.txt".into(),
                max_bytes: None,
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(pull_err, LabError::Conflict { ref message, .. } if message.contains("hitl_paused")),
            "{pull_err:?}"
        );
    }
}
