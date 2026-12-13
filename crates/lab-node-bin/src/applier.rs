//! Privileged OS applier and watchdog (`lab-node apply-staged-update`) for Linux `systemd.path`
//! and macOS `launchd` two-level verified rollouts with automatic `.lab-node.prev` rollback.

use std::io::{Read as _, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use async_trait::async_trait;
use lab_node_proto::fsutil::{
    open_regular_nofollow, set_unix_mode, sync_and_rename, sync_parent_dir,
};
use lab_node_proto::process::{BoundedCommandError, run_bounded_command};
use semver::Version;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::config::{WorkerConfig, write_atomic_file};
use crate::service::{
    DOCKER_USER_HELPER_PATH, DOCKER_USER_HELPER_PREV_PATH, DOCKER_USER_UNIT_PATH, LAUNCHD_LABEL,
};
use crate::upgrade::{
    ApplyAction, ApplyRequest, CURRENT_VERSION, EMBEDDED_RELEASE_PUBLIC_KEYS,
    MAX_RELEASE_BINARY_BYTES, MAX_RELEASE_SIG_BYTES, PendingVerify, TempFileGuard,
    UpdateLastResult, UpdateResultOutcome, apply_request_path, check_remote_version_upgrade,
    confirmed_verdict_path, host_target_triple, load_pending_verify, pending_verify_path,
    prev_binary_path, ready_verdict_path, record_failed_version, release_asset_filename,
    rollback_verdict_path, save_last_result, staging_dir, state_file_path, stream_verify_and_copy,
    updates_dir, verify_macos_codesign,
};

const DEFAULT_WATCH_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(250);
const SMOKE_CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const SUPERVISOR_CMD_TIMEOUT: Duration = Duration::from_secs(20);
const SUPERVISOR_CMD_MAX_BYTES: usize = 64 * 1024;
const MAX_VERDICT_REASON_BYTES: u64 = 4096;

/// Health classification returned by [`ServiceSupervisor::query_health`] during the post-restart
/// watch window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceHealth {
    /// Service is actively running.
    Running {
        n_restarts: Option<u64>,
        main_pid: Option<u32>,
    },
    /// Service crashed, entered `failed`/`auto-restart`, or exited non-zero.
    Crashed(String),
    /// Service is still starting up.
    Starting,
}

/// Terminal result of running [`run_applier_with_supervisor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplierOutcome {
    /// No `apply.request` file was present (spurious/duplicate path trigger).
    NoRequest,
    /// Update was confirmed (`confirmed.<nonce>` or post-watch `commit`) and `.prev` removed.
    Committed,
    /// Worker wrote `ready.<nonce>` during a transient controller outage; `.prev` and
    /// `pending-verify.json` remain armed for later post-watch commit or rollback.
    ArmedForPostWatch,
    /// Update was rolled back to `.lab-node.prev` and old binary restarted.
    RolledBack(String),
}

/// Abstract OS supervisor and privilege helper used by the applier so all watch/rollback paths
/// are deterministically unit-testable without real `systemd` or `launchd`.
#[async_trait]
pub trait ServiceSupervisor: Send + Sync {
    /// Restart `lab-node` under the OS supervisor.
    async fn restart_service(&self) -> anyhow::Result<()>;

    /// Best-effort clear failed unit state before restarting the restored binary.
    async fn reset_failed(&self) -> anyhow::Result<()>;

    /// Poll live service health for fast crash detection.
    async fn query_health(&self) -> ServiceHealth;

    /// Execute `<candidate_binary> --version` smoke check (dropped to `lab-node` UID/GID and clean
    /// env on Linux).
    async fn smoke_check(
        &self,
        candidate_binary: &Path,
        expected_version: &Version,
    ) -> anyhow::Result<()>;

    /// Refresh companion helpers (e.g. `testlab-docker-user`) if applicable; returns `Ok(true)` if
    /// modified and `.prev` backup saved.
    async fn refresh_helpers(&self, installed_binary: &Path) -> anyhow::Result<bool>;

    /// Restore companion helper `.prev` backup on rollback.
    async fn restore_helpers(&self) -> anyhow::Result<()>;

    /// Remove companion helper `.prev` backup after commit.
    async fn cleanup_helpers_prev(&self) -> anyhow::Result<()>;

    /// Adjust ownership of files written by root in `updates_dir` to the worker service user.
    async fn chown_update_file(&self, path: &Path) -> anyhow::Result<()>;
}

/// Configuration for [`run_applier_with_supervisor`].
#[derive(Debug, Clone)]
pub struct ApplierConfig {
    pub target_binary: PathBuf,
    pub updates_dir: PathBuf,
    pub public_keys: Vec<String>,
    pub current_version: Version,
    pub target_triple: String,
    pub expected_request_uid: Option<u32>,
    pub watch_timeout: Duration,
    pub poll_interval: Duration,
    pub check_magic: bool,
    pub enforce_codesign: bool,
}

impl ApplierConfig {
    /// Construct production [`ApplierConfig`] for the running `lab-node` binary.
    pub fn for_current_binary(
        data_dir: &Path,
        expected_request_uid: Option<u32>,
    ) -> anyhow::Result<Self> {
        let target_binary =
            std::env::current_exe().context("failed to determine current lab-node executable")?;
        let current_version = Version::parse(CURRENT_VERSION)
            .with_context(|| format!("invalid current semver {CURRENT_VERSION:?}"))?;
        Ok(Self {
            target_binary,
            updates_dir: updates_dir(data_dir),
            public_keys: EMBEDDED_RELEASE_PUBLIC_KEYS
                .iter()
                .map(|k| (*k).to_owned())
                .collect(),
            current_version,
            target_triple: host_target_triple().to_owned(),
            expected_request_uid,
            watch_timeout: DEFAULT_WATCH_TIMEOUT,
            poll_interval: DEFAULT_POLL_INTERVAL,
            check_magic: true,
            enforce_codesign: cfg!(target_os = "macos"),
        })
    }
}

/// Parse `(uid, gid)` for `username` from `/etc/passwd` contents.
pub fn parse_passwd_uid_gid(passwd_text: &str, username: &str) -> Option<(u32, u32)> {
    for line in passwd_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut fields = trimmed.split(':');
        let name = fields.next()?;
        if name != username {
            continue;
        }
        let _pw = fields.next()?;
        let uid = fields.next()?.parse::<u32>().ok()?;
        let gid = fields.next()?.parse::<u32>().ok()?;
        return Some((uid, gid));
    }
    None
}

/// Resolve `(uid, gid)` for a Linux system user via `/etc/passwd` (falling back to `id -u`/`id -g`).
pub async fn resolve_unix_user_ids(username: &str) -> Option<(u32, u32)> {
    if let Ok(passwd) = tokio::fs::read_to_string("/etc/passwd").await
        && let Some(ids) = parse_passwd_uid_gid(&passwd, username)
    {
        return Some(ids);
    }
    let u = run_bounded_command(
        "id",
        &["-u", username],
        None,
        SUPERVISOR_CMD_MAX_BYTES,
        SUPERVISOR_CMD_MAX_BYTES,
        Duration::from_secs(5),
    )
    .await
    .ok()
    .filter(|o| o.status.success())
    .and_then(|o| {
        String::from_utf8_lossy(&o.stdout)
            .trim()
            .parse::<u32>()
            .ok()
    })?;
    let g = run_bounded_command(
        "id",
        &["-g", username],
        None,
        SUPERVISOR_CMD_MAX_BYTES,
        SUPERVISOR_CMD_MAX_BYTES,
        Duration::from_secs(5),
    )
    .await
    .ok()
    .filter(|o| o.status.success())
    .and_then(|o| {
        String::from_utf8_lossy(&o.stdout)
            .trim()
            .parse::<u32>()
            .ok()
    })?;
    Some((u, g))
}

/// Parse `systemctl show lab-node.service --property=ActiveState,SubState,NRestarts,ExecMainStatus,MainPID`
/// into a [`ServiceHealth`] verdict.
pub fn parse_systemd_show_health(output: &str) -> ServiceHealth {
    let mut active_state = "";
    let mut sub_state = "";
    let mut n_restarts: Option<u64> = None;
    let mut exec_main_status: Option<i32> = None;
    let mut main_pid: Option<u32> = None;

    for line in output.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "ActiveState" => active_state = v,
            "SubState" => sub_state = v,
            "NRestarts" => n_restarts = v.parse().ok(),
            "ExecMainStatus" => exec_main_status = v.parse().ok(),
            "MainPID" => main_pid = v.parse().ok().filter(|&p| p > 0),
            _ => {}
        }
    }

    if active_state == "failed" {
        return ServiceHealth::Crashed(format!(
            "lab-node.service entered failed state (sub={sub_state}, status={})",
            exec_main_status.map_or_else(|| "unknown".into(), |c| c.to_string())
        ));
    }
    if active_state == "activating" && sub_state == "auto-restart" {
        return ServiceHealth::Crashed(format!(
            "lab-node.service crashed and entered auto-restart (status={})",
            exec_main_status.map_or_else(|| "unknown".into(), |c| c.to_string())
        ));
    }
    if let Some(restarts) = n_restarts
        && restarts > 0
    {
        return ServiceHealth::Crashed(format!(
            "lab-node.service restarted {restarts} time(s) after update"
        ));
    }
    if active_state == "inactive"
        && let Some(code) = exec_main_status
        && code != 0
    {
        return ServiceHealth::Crashed(format!("lab-node.service exited with status {code}"));
    }
    if active_state == "active" && sub_state == "running" {
        return ServiceHealth::Running {
            n_restarts,
            main_pid,
        };
    }
    ServiceHealth::Starting
}

/// Parse `launchctl print gui/<uid>/io.testlab.node` output into a [`ServiceHealth`] verdict.
pub fn parse_launchctl_print_health(output: &str) -> ServiceHealth {
    let mut state = "";
    let mut pid: Option<u32> = None;
    let mut runs: Option<u64> = None;
    let mut last_exit_code: Option<i32> = None;

    for line in output.lines() {
        let trimmed = line.trim();
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "state" => state = v,
            "pid" => pid = v.parse().ok().filter(|&p| p > 0),
            "runs" => runs = v.parse().ok(),
            "last exit code" => last_exit_code = v.parse().ok(),
            _ => {}
        }
    }

    if state == "running" {
        return ServiceHealth::Running {
            n_restarts: runs,
            main_pid: pid,
        };
    }
    if let Some(code) = last_exit_code
        && code != 0
        && !state.is_empty()
    {
        return ServiceHealth::Crashed(format!(
            "LaunchAgent {LAUNCHD_LABEL} is {state} with last exit code {code}"
        ));
    }
    ServiceHealth::Starting
}

/// Execute `<candidate_binary> --version` with a clean environment, optional dropped Unix
/// `(uid, gid)`, `kill_on_drop(true)`, bounded capture, and 10s timeout.
pub async fn run_version_smoke_check(
    candidate_binary: &Path,
    expected_version: &Version,
    drop_ids: Option<(u32, u32)>,
) -> anyhow::Result<()> {
    let mut cmd = tokio::process::Command::new(candidate_binary);
    cmd.arg("--version")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    #[cfg(unix)]
    if let Some((uid, gid)) = drop_ids
        && rustix::process::geteuid().is_root()
    {
        cmd.uid(uid).gid(gid);
    }
    #[cfg(not(unix))]
    let _ = drop_ids;

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn smoke check {}", candidate_binary.display()))?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let wait_fut = async {
        let out_fut = async {
            let mut buf = Vec::new();
            if let Some(mut s) = stdout_pipe {
                let _ = tokio::io::AsyncReadExt::read_to_end(
                    &mut tokio::io::AsyncReadExt::take(&mut s, SUPERVISOR_CMD_MAX_BYTES as u64),
                    &mut buf,
                )
                .await;
            }
            buf
        };
        let err_fut = async {
            let mut buf = Vec::new();
            if let Some(mut s) = stderr_pipe {
                let _ = tokio::io::AsyncReadExt::read_to_end(
                    &mut tokio::io::AsyncReadExt::take(&mut s, SUPERVISOR_CMD_MAX_BYTES as u64),
                    &mut buf,
                )
                .await;
            }
            buf
        };
        let (status, stdout, stderr) = tokio::join!(child.wait(), out_fut, err_fut);
        Ok::<_, std::io::Error>((status?, stdout, stderr))
    };

    let (status, stdout, stderr) = tokio::time::timeout(SMOKE_CHECK_TIMEOUT, wait_fut)
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "candidate binary --version smoke check timed out after {}s",
                SMOKE_CHECK_TIMEOUT.as_secs()
            )
        })?
        .context("failed awaiting candidate binary smoke check")?;

    if !status.success() {
        bail!(
            "candidate binary --version failed ({status}): {}",
            String::from_utf8_lossy(&stderr).trim()
        );
    }
    let out_str = String::from_utf8_lossy(&stdout);
    let expected_str = expected_version.to_string();
    if !out_str.contains(&expected_str) {
        bail!(
            "candidate binary --version output {:?} does not match expected version v{expected_str}",
            out_str.trim()
        );
    }
    Ok(())
}

/// Real Linux `systemd` supervisor used by `lab-node-updater.service`.
pub struct SystemdSupervisor {
    worker_ids: Option<(u32, u32)>,
}

impl SystemdSupervisor {
    /// Construct a [`SystemdSupervisor`], resolving the unprivileged `lab-node` UID/GID for
    /// privilege-dropped smoke checks and file ownership.
    pub async fn new() -> Self {
        let worker_ids = resolve_unix_user_ids("lab-node").await;
        Self { worker_ids }
    }

    /// Resolved `(uid, gid)` of the `lab-node` service user, if present.
    pub const fn worker_ids(&self) -> Option<(u32, u32)> {
        self.worker_ids
    }
}

#[async_trait]
impl ServiceSupervisor for SystemdSupervisor {
    async fn restart_service(&self) -> anyhow::Result<()> {
        run_checked_cmd(
            "systemctl",
            &["--no-ask-password", "restart", "lab-node.service"],
        )
        .await
    }

    async fn reset_failed(&self) -> anyhow::Result<()> {
        let _ = run_checked_cmd(
            "systemctl",
            &["--no-ask-password", "reset-failed", "lab-node.service"],
        )
        .await;
        Ok(())
    }

    async fn query_health(&self) -> ServiceHealth {
        match run_bounded_command(
            "systemctl",
            &[
                "--no-ask-password",
                "show",
                "lab-node.service",
                "--property=ActiveState,SubState,NRestarts,ExecMainStatus,MainPID",
            ],
            None,
            SUPERVISOR_CMD_MAX_BYTES,
            SUPERVISOR_CMD_MAX_BYTES,
            Duration::from_secs(5),
        )
        .await
        {
            Ok(out) if out.status.success() => {
                parse_systemd_show_health(&String::from_utf8_lossy(&out.stdout))
            }
            _ => ServiceHealth::Starting,
        }
    }

    async fn smoke_check(
        &self,
        candidate_binary: &Path,
        expected_version: &Version,
    ) -> anyhow::Result<()> {
        run_version_smoke_check(candidate_binary, expected_version, self.worker_ids).await
    }

    async fn refresh_helpers(&self, installed_binary: &Path) -> anyhow::Result<bool> {
        if !Path::new(DOCKER_USER_UNIT_PATH).exists() {
            return Ok(false);
        }
        let bin_str = installed_binary.to_string_lossy().into_owned();
        run_checked_cmd(&bin_str, &["service", "refresh-helpers"]).await?;
        Ok(Path::new(DOCKER_USER_HELPER_PREV_PATH).exists())
    }

    async fn restore_helpers(&self) -> anyhow::Result<()> {
        let prev = PathBuf::from(DOCKER_USER_HELPER_PREV_PATH);
        let dest = PathBuf::from(DOCKER_USER_HELPER_PATH);
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            if std::fs::symlink_metadata(&prev).is_ok() {
                sync_and_rename(&prev, &dest)
                    .map_err(|e| anyhow::anyhow!("failed to restore helper backup: {e}"))?;
            }
            Ok(())
        })
        .await
        .context("restore_helpers task panicked")?
    }

    async fn cleanup_helpers_prev(&self) -> anyhow::Result<()> {
        let prev = Path::new(DOCKER_USER_HELPER_PREV_PATH);
        if tokio::fs::symlink_metadata(prev).await.is_ok() {
            let _ = tokio::fs::remove_file(prev).await;
        }
        Ok(())
    }

    async fn chown_update_file(&self, path: &Path) -> anyhow::Result<()> {
        #[cfg(unix)]
        if rustix::process::geteuid().is_root()
            && let Some((uid, gid)) = self.worker_ids
        {
            let p = path.to_path_buf();
            tokio::task::spawn_blocking(move || {
                let u = rustix::fs::Uid::from_raw(uid);
                let g = rustix::fs::Gid::from_raw(gid);
                rustix::fs::chown(&p, Some(u), Some(g))
                    .with_context(|| format!("failed to chown {} to {uid}:{gid}", p.display()))
            })
            .await
            .context("chown task panicked")??;
        }
        #[cfg(not(unix))]
        let _ = path;
        Ok(())
    }
}

/// Real macOS `launchd` supervisor used by `lab-node apply-staged-update --launchd`.
pub struct LaunchdSupervisor {
    target: String,
    baseline_runs: std::sync::atomic::AtomicU64,
}

impl LaunchdSupervisor {
    /// Construct a [`LaunchdSupervisor`] targeting `gui/<uid>/io.testlab.node`.
    pub fn new() -> Self {
        #[cfg(unix)]
        let uid = rustix::process::getuid().as_raw();
        #[cfg(not(unix))]
        let uid = 0u32;
        Self {
            target: format!("gui/{uid}/{LAUNCHD_LABEL}"),
            baseline_runs: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

impl Default for LaunchdSupervisor {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ServiceSupervisor for LaunchdSupervisor {
    async fn restart_service(&self) -> anyhow::Result<()> {
        if let ServiceHealth::Running {
            n_restarts: Some(runs),
            ..
        } = self.query_health().await
        {
            self.baseline_runs
                .store(runs, std::sync::atomic::Ordering::Relaxed);
        }
        run_checked_cmd("launchctl", &["kickstart", "-k", &self.target]).await
    }

    async fn reset_failed(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn query_health(&self) -> ServiceHealth {
        match run_bounded_command(
            "launchctl",
            &["print", &self.target],
            None,
            SUPERVISOR_CMD_MAX_BYTES,
            SUPERVISOR_CMD_MAX_BYTES,
            Duration::from_secs(5),
        )
        .await
        {
            Ok(out) if out.status.success() => {
                let h = parse_launchctl_print_health(&String::from_utf8_lossy(&out.stdout));
                let baseline = self
                    .baseline_runs
                    .load(std::sync::atomic::Ordering::Relaxed);
                if let ServiceHealth::Running {
                    n_restarts: Some(runs),
                    ..
                } = &h
                    && baseline > 0
                    && *runs > baseline + 1
                {
                    return ServiceHealth::Crashed(format!(
                        "LaunchAgent {LAUNCHD_LABEL} restarted repeatedly (runs={runs}, baseline={baseline})"
                    ));
                }
                h
            }
            _ => ServiceHealth::Starting,
        }
    }

    async fn smoke_check(
        &self,
        candidate_binary: &Path,
        expected_version: &Version,
    ) -> anyhow::Result<()> {
        run_version_smoke_check(candidate_binary, expected_version, None).await
    }

    async fn refresh_helpers(&self, _installed_binary: &Path) -> anyhow::Result<bool> {
        Ok(false)
    }

    async fn restore_helpers(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn cleanup_helpers_prev(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn chown_update_file(&self, _path: &Path) -> anyhow::Result<()> {
        Ok(())
    }
}

async fn run_checked_cmd(program: &str, args: &[&str]) -> anyhow::Result<()> {
    let out = run_bounded_command(
        program,
        args,
        None,
        SUPERVISOR_CMD_MAX_BYTES,
        SUPERVISOR_CMD_MAX_BYTES,
        SUPERVISOR_CMD_TIMEOUT,
    )
    .await
    .map_err(|e| match e {
        BoundedCommandError::Timeout(d) => {
            anyhow::anyhow!(
                "`{program} {}` timed out after {}s",
                args.join(" "),
                d.as_secs()
            )
        }
        BoundedCommandError::Spawn(err) | BoundedCommandError::Io(err) => {
            anyhow::anyhow!("failed to run `{program} {}`: {err}", args.join(" "))
        }
    })?;
    if !out.status.success() {
        bail!(
            "`{program} {}` exited with {}: {}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Step 1: Open `apply.request` via `O_NOFOLLOW` + regular-file + owner UID check, immediately
/// unlink it BEFORE validation so `PathExists=` can never trigger-loop, and parse JSON.
fn consume_apply_request(
    updates_root: &Path,
    expected_uid: Option<u32>,
) -> anyhow::Result<Option<ApplyRequest>> {
    let req_path = apply_request_path(updates_root);
    match std::fs::symlink_metadata(&req_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("failed to stat {}", req_path.display())),
        Ok(_) => {}
    }

    // Open with O_NOFOLLOW before unlinking, then ALWAYS unlink BEFORE validating contents.
    let open_res = open_regular_nofollow(&req_path);
    let _ = std::fs::remove_file(&req_path);
    sync_parent_dir(&req_path);

    let (file, meta) = open_res.map_err(|e| anyhow::anyhow!("rejected apply.request: {e}"))?;

    #[cfg(unix)]
    if let Some(want_uid) = expected_uid {
        use std::os::unix::fs::MetadataExt as _;
        if meta.uid() != want_uid {
            bail!(
                "refusing apply.request owned by uid {} (expected {want_uid})",
                meta.uid()
            );
        }
    }
    #[cfg(not(unix))]
    let _ = (expected_uid, meta);

    let mut raw = String::new();
    file.take(MAX_RELEASE_SIG_BYTES as u64 + 1)
        .read_to_string(&mut raw)
        .context("failed to read apply.request")?;
    if raw.len() > MAX_RELEASE_SIG_BYTES {
        bail!("apply.request exceeds size limit");
    }
    let req: ApplyRequest = serde_json::from_str(&raw).context("invalid JSON in apply.request")?;
    Ok(Some(req))
}

async fn write_last_result_and_chown(
    updates_root: &Path,
    result: &UpdateLastResult,
    supervisor: &dyn ServiceSupervisor,
) {
    let root = updates_root.to_path_buf();
    let cloned = result.clone();
    if let Ok(Ok(())) = tokio::task::spawn_blocking(move || save_last_result(&root, &cloned)).await
    {
        let _ = supervisor
            .chown_update_file(&crate::upgrade::last_result_path(updates_root))
            .await;
    }
}

async fn cleanup_verdicts_and_pending(updates_root: &Path, nonce: &str) {
    for p in [
        pending_verify_path(updates_root),
        confirmed_verdict_path(updates_root, nonce),
        ready_verdict_path(updates_root, nonce),
        rollback_verdict_path(updates_root, nonce),
    ] {
        let _ = tokio::fs::remove_file(p).await;
    }
}

async fn execute_rollback(
    cfg: &ApplierConfig,
    supervisor: &dyn ServiceSupervisor,
    update_id: Uuid,
    from_version: &str,
    attempted_version: &str,
    nonce: Option<&str>,
    reason: &str,
) -> anyhow::Result<ApplierOutcome> {
    let prev = prev_binary_path(&cfg.target_binary);
    let target = cfg.target_binary.clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let _ = open_regular_nofollow(&prev).map_err(|e| {
            anyhow::anyhow!("missing or invalid rollback backup {}: {e}", prev.display())
        })?;
        sync_and_rename(&prev, &target)
            .map_err(|e| anyhow::anyhow!("failed to restore rollback backup: {e}"))?;
        Ok(())
    })
    .await
    .context("rollback restore task panicked")??;

    if let Err(e) = supervisor.restore_helpers().await {
        tracing::warn!(error = %e, "best-effort helper rollback failed");
    }

    let root = cfg.updates_dir.clone();
    let attempted = attempted_version.to_owned();
    if let Ok(Ok(())) =
        tokio::task::spawn_blocking(move || record_failed_version(&root, &attempted)).await
    {
        let _ = supervisor
            .chown_update_file(&state_file_path(&cfg.updates_dir))
            .await;
    }

    let result = UpdateLastResult {
        update_id,
        outcome: UpdateResultOutcome::RolledBack,
        from_version: from_version.to_owned(),
        attempted_version: attempted_version.to_owned(),
        reason: reason.to_owned(),
        timestamp_unix: OffsetDateTime::now_utc().unix_timestamp(),
        reported: false,
    };
    write_last_result_and_chown(&cfg.updates_dir, &result, supervisor).await;

    if let Some(n) = nonce {
        cleanup_verdicts_and_pending(&cfg.updates_dir, n).await;
    } else {
        let _ = tokio::fs::remove_file(pending_verify_path(&cfg.updates_dir)).await;
    }

    let _ = supervisor.reset_failed().await;
    supervisor
        .restart_service()
        .await
        .context("failed to restart service after restoring .lab-node.prev")?;

    Ok(ApplierOutcome::RolledBack(reason.to_owned()))
}

/// Core applier & watchdog driver shared by Linux `systemd.path`, macOS `--launchd`, and
/// deterministic mock-supervisor tests.
pub async fn run_applier_with_supervisor(
    cfg: &ApplierConfig,
    supervisor: &dyn ServiceSupervisor,
    action_override: Option<ApplyAction>,
) -> anyhow::Result<ApplierOutcome> {
    let root = cfg.updates_dir.clone();
    let expected_uid = cfg.expected_request_uid;
    let maybe_req = tokio::task::spawn_blocking(move || consume_apply_request(&root, expected_uid))
        .await
        .context("consume_apply_request task panicked")?;

    let req = match maybe_req {
        Ok(Some(r)) => r,
        Ok(None) => return Ok(ApplierOutcome::NoRequest),
        Err(e) => {
            let err_result = UpdateLastResult {
                update_id: Uuid::nil(),
                outcome: UpdateResultOutcome::Failed,
                from_version: cfg.current_version.to_string(),
                attempted_version: String::new(),
                reason: format!("{e:#}"),
                timestamp_unix: OffsetDateTime::now_utc().unix_timestamp(),
                reported: true,
            };
            write_last_result_and_chown(&cfg.updates_dir, &err_result, supervisor).await;
            return Err(e);
        }
    };

    if let Some(override_action) = action_override
        && req.action != override_action
    {
        bail!(
            "apply.request action {:?} does not match --action {:?}",
            req.action,
            override_action
        );
    }

    match req.action {
        ApplyAction::Commit => handle_post_watch_commit(cfg, supervisor, req.update_id).await,
        ApplyAction::Rollback => {
            handle_post_watch_rollback(cfg, supervisor, req.update_id, req.reason.as_deref()).await
        }
        ApplyAction::Apply => handle_apply_update(cfg, supervisor, &req).await,
    }
}

async fn handle_post_watch_commit(
    cfg: &ApplierConfig,
    supervisor: &dyn ServiceSupervisor,
    update_id: Uuid,
) -> anyhow::Result<ApplierOutcome> {
    let root = cfg.updates_dir.clone();
    let pending = tokio::task::spawn_blocking(move || load_pending_verify(&root))
        .await
        .context("load_pending_verify panicked")??
        .ok_or_else(|| anyhow::anyhow!("no pending-verify.json found for commit"))?;
    if pending.update_id != update_id {
        bail!(
            "commit update_id {update_id} does not match pending-verify.json {}",
            pending.update_id
        );
    }

    let _ = tokio::fs::remove_file(prev_binary_path(&cfg.target_binary)).await;
    let _ = supervisor.cleanup_helpers_prev().await;
    cleanup_verdicts_and_pending(&cfg.updates_dir, &pending.nonce).await;

    let result = UpdateLastResult {
        update_id,
        outcome: UpdateResultOutcome::Succeeded,
        from_version: pending.from_version,
        attempted_version: pending.to_version,
        reason: "Update confirmed".into(),
        timestamp_unix: OffsetDateTime::now_utc().unix_timestamp(),
        reported: true,
    };
    write_last_result_and_chown(&cfg.updates_dir, &result, supervisor).await;
    Ok(ApplierOutcome::Committed)
}

async fn handle_post_watch_rollback(
    cfg: &ApplierConfig,
    supervisor: &dyn ServiceSupervisor,
    update_id: Uuid,
    reason: Option<&str>,
) -> anyhow::Result<ApplierOutcome> {
    let root = cfg.updates_dir.clone();
    let pending = tokio::task::spawn_blocking(move || load_pending_verify(&root))
        .await
        .context("load_pending_verify panicked")??
        .ok_or_else(|| anyhow::anyhow!("refusing rollback without active pending-verify.json"))?;
    if pending.update_id != update_id {
        bail!(
            "rollback update_id {update_id} does not match pending-verify.json {}",
            pending.update_id
        );
    }

    let why = reason.unwrap_or("Controller requested rollback");
    execute_rollback(
        cfg,
        supervisor,
        update_id,
        &pending.from_version,
        &pending.to_version,
        Some(&pending.nonce),
        why,
    )
    .await
}

async fn handle_apply_update(
    cfg: &ApplierConfig,
    supervisor: &dyn ServiceSupervisor,
    req: &ApplyRequest,
) -> anyhow::Result<ApplierOutcome> {
    let pre_swap = prepare_and_verify_candidate(cfg, req).await;
    let (target_ver, filename, tmp_path, mut tmp_guard) = match pre_swap {
        Ok(v) => v,
        Err(e) => {
            let failed = UpdateLastResult {
                update_id: req.update_id,
                outcome: UpdateResultOutcome::Failed,
                from_version: cfg.current_version.to_string(),
                attempted_version: req.target_version.clone().unwrap_or_default(),
                reason: format!("{e:#}"),
                timestamp_unix: OffsetDateTime::now_utc().unix_timestamp(),
                reported: true,
            };
            write_last_result_and_chown(&cfg.updates_dir, &failed, supervisor).await;
            return Err(e);
        }
    };

    // macOS codesign check on the root/target-dir copy before smoke-checking or swapping.
    if cfg.enforce_codesign
        && let Err(e) = verify_macos_codesign(&tmp_path).await
    {
        let failed = UpdateLastResult {
            update_id: req.update_id,
            outcome: UpdateResultOutcome::Failed,
            from_version: cfg.current_version.to_string(),
            attempted_version: target_ver.to_string(),
            reason: format!("{e:#}"),
            timestamp_unix: OffsetDateTime::now_utc().unix_timestamp(),
            reported: true,
        };
        write_last_result_and_chown(&cfg.updates_dir, &failed, supervisor).await;
        return Err(e);
    }

    // Set 0755 + fsync on candidate temp binary before running `--version` smoke check.
    let chmod_path = tmp_path.clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        set_unix_mode(&chmod_path, 0o755)
            .map_err(|e| anyhow::anyhow!("failed to set 0755 on candidate binary: {e}"))?;
        let f = std::fs::File::open(&chmod_path)?;
        f.sync_all()?;
        Ok(())
    })
    .await
    .context("chmod candidate task panicked")??;

    // Dropped-privilege `<temp> --version` smoke check BEFORE modifying the installed binary.
    if let Err(e) = supervisor.smoke_check(&tmp_path, &target_ver).await {
        let failed = UpdateLastResult {
            update_id: req.update_id,
            outcome: UpdateResultOutcome::Failed,
            from_version: cfg.current_version.to_string(),
            attempted_version: target_ver.to_string(),
            reason: format!("smoke check failed: {e:#}"),
            timestamp_unix: OffsetDateTime::now_utc().unix_timestamp(),
            reported: true,
        };
        write_last_result_and_chown(&cfg.updates_dir, &failed, supervisor).await;
        return Err(e);
    }

    // Backup current binary -> `.lab-node.prev`, then atomically rename candidate -> `target_binary`.
    let target_bin = cfg.target_binary.clone();
    let prev_bin = prev_binary_path(&cfg.target_binary);
    let cand_bin = tmp_path.clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        // Copy current binary to sibling temp file and atomically promote to `.lab-node.prev`
        // so `target_bin` is never absent even briefly.
        let parent = target_bin
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let prev_tmp = parent.join(format!(".lab-node.prev.{}.tmp", Uuid::new_v4().simple()));
        let mut prev_guard = TempFileGuard::new(prev_tmp.clone());
        let (mut src, _) = open_regular_nofollow(&target_bin)
            .map_err(|e| anyhow::anyhow!("failed to open current binary for backup: {e}"))?;
        let mut dst = create_private_file_sync(&prev_tmp)?;
        std::io::copy(&mut src, &mut dst).context("failed copying current binary to backup")?;
        dst.sync_all()?;
        drop(dst);
        set_unix_mode(&prev_tmp, 0o755)
            .map_err(|e| anyhow::anyhow!("failed to chmod backup binary: {e}"))?;
        sync_and_rename(&prev_tmp, &prev_bin)
            .map_err(|e| anyhow::anyhow!("failed to promote .lab-node.prev: {e}"))?;
        prev_guard.disarm();

        // Atomic swap of new binary (AMFI-safe brand-new inode rename).
        sync_and_rename(&cand_bin, &target_bin)
            .map_err(|e| anyhow::anyhow!("failed to atomically swap lab-node binary: {e}"))?;
        Ok(())
    })
    .await
    .context("atomic swap task panicked")??;
    tmp_guard.disarm();

    let from_ver_str = cfg.current_version.to_string();
    let to_ver_str = target_ver.to_string();

    // Refresh companion helpers if applicable; roll back immediately on failure.
    if let Err(e) = supervisor.refresh_helpers(&cfg.target_binary).await {
        let reason = format!("helper refresh failed: {e:#}");
        return execute_rollback(
            cfg,
            supervisor,
            req.update_id,
            &from_ver_str,
            &to_ver_str,
            None,
            &reason,
        )
        .await;
    }

    // Arm `pending-verify.json` with a fresh random nonce before restarting `lab-node`.
    let nonce = Uuid::new_v4().simple().to_string();
    let deadline_unix =
        OffsetDateTime::now_utc().unix_timestamp() + cfg.watch_timeout.as_secs() as i64;
    let pending = PendingVerify {
        update_id: req.update_id,
        from_version: from_ver_str.clone(),
        to_version: to_ver_str.clone(),
        nonce: nonce.clone(),
        deadline_unix,
    };
    let pv_path = pending_verify_path(&cfg.updates_dir);
    let pv_bytes = serde_json::to_vec_pretty(&pending)?;
    let pv_path_write = pv_path.clone();
    tokio::task::spawn_blocking(move || write_atomic_file(&pv_path_write, &pv_bytes, 0o644))
        .await
        .context("write pending-verify task panicked")??;
    supervisor.chown_update_file(&pv_path).await?;

    // Restart the worker service; roll back immediately if supervisor restart fails.
    if let Err(e) = supervisor.restart_service().await {
        let reason = format!("service restart failed: {e:#}");
        return execute_rollback(
            cfg,
            supervisor,
            req.update_id,
            &from_ver_str,
            &to_ver_str,
            Some(&nonce),
            &reason,
        )
        .await;
    }

    // Watch window (default 60s): poll verdicts (`confirmed`, `rollback`, `ready`) + fast crash check.
    let confirmed_path = confirmed_verdict_path(&cfg.updates_dir, &nonce);
    let ready_path = ready_verdict_path(&cfg.updates_dir, &nonce);
    let rollback_path = rollback_verdict_path(&cfg.updates_dir, &nonce);
    let deadline = Instant::now() + cfg.watch_timeout;

    loop {
        // 1. Confirmed verdict takes top priority.
        if tokio::fs::symlink_metadata(&confirmed_path).await.is_ok() {
            let _ = tokio::fs::remove_file(prev_binary_path(&cfg.target_binary)).await;
            let _ = supervisor.cleanup_helpers_prev().await;
            cleanup_verdicts_and_pending(&cfg.updates_dir, &nonce).await;
            let stage_root = cfg.updates_dir.join("staging");
            let _ = tokio::fs::remove_file(stage_root.join(&filename)).await;
            let _ = tokio::fs::remove_file(stage_root.join(format!("{filename}.minisig"))).await;

            let result = UpdateLastResult {
                update_id: req.update_id,
                outcome: UpdateResultOutcome::Succeeded,
                from_version: from_ver_str,
                attempted_version: to_ver_str,
                reason: "Update confirmed".into(),
                timestamp_unix: OffsetDateTime::now_utc().unix_timestamp(),
                reported: true,
            };
            write_last_result_and_chown(&cfg.updates_dir, &result, supervisor).await;
            return Ok(ApplierOutcome::Committed);
        }

        // 2. Explicit controller rollback verdict.
        if tokio::fs::symlink_metadata(&rollback_path).await.is_ok() {
            let rb_path = rollback_path.clone();
            let reason = tokio::task::spawn_blocking(move || read_verdict_reason(&rb_path))
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| "Controller requested rollback".into());
            return execute_rollback(
                cfg,
                supervisor,
                req.update_id,
                &from_ver_str,
                &to_ver_str,
                Some(&nonce),
                &reason,
            )
            .await;
        }

        // 3. Local-ready grace verdict (concurrent `labd` restart): exit 0 keeping `.prev` +
        //    `pending-verify.json` + `ready.<nonce>` armed for post-watch resolution.
        if tokio::fs::symlink_metadata(&ready_path).await.is_ok() {
            return Ok(ApplierOutcome::ArmedForPostWatch);
        }

        // 4. Fast crash detection via supervisor.
        if let ServiceHealth::Crashed(reason) = supervisor.query_health().await {
            return execute_rollback(
                cfg,
                supervisor,
                req.update_id,
                &from_ver_str,
                &to_ver_str,
                Some(&nonce),
                &reason,
            )
            .await;
        }

        if Instant::now() >= deadline {
            let reason = format!(
                "Timed out waiting {}s for v{to_ver_str} to confirm readiness",
                cfg.watch_timeout.as_secs()
            );
            return execute_rollback(
                cfg,
                supervisor,
                req.update_id,
                &from_ver_str,
                &to_ver_str,
                Some(&nonce),
                &reason,
            )
            .await;
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        tokio::time::sleep(cfg.poll_interval.min(remaining)).await;
    }
}

fn read_verdict_reason(path: &Path) -> Option<String> {
    let (file, _) = open_regular_nofollow(path).ok()?;
    let mut s = String::new();
    file.take(MAX_VERDICT_REASON_BYTES)
        .read_to_string(&mut s)
        .ok()?;
    let trimmed = s.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn create_private_file_sync(path: &Path) -> anyhow::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    opts.open(path)
        .with_context(|| format!("failed to create private temp file {}", path.display()))
}

async fn prepare_and_verify_candidate(
    cfg: &ApplierConfig,
    req: &ApplyRequest,
) -> anyhow::Result<(Version, String, PathBuf, TempFileGuard)> {
    let target_str = req
        .target_version
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("apply.request missing target_version"))?;
    let expected_sha_raw = req
        .expected_sha256
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("apply.request missing expected_sha256"))?;
    let expected_sha = lab_node_proto::normalize_sha256(expected_sha_raw)
        .map_err(|e| anyhow::anyhow!("invalid expected_sha256 in apply.request: {e}"))?;

    let target_ver = Version::parse(target_str.trim().trim_start_matches('v'))
        .with_context(|| format!("invalid target_version {target_str:?}"))?;
    check_remote_version_upgrade(&cfg.current_version, &target_ver)?;

    let filename = release_asset_filename(&target_ver, &cfg.target_triple);
    if let Some(req_file) = &req.staged_filename
        && req_file != &filename
    {
        bail!("staged_filename {req_file:?} does not match expected {filename:?}");
    }

    let stage_root = cfg.updates_dir.join("staging");
    let staged_bin = stage_root.join(&filename);
    let staged_sig = stage_root.join(format!("{filename}.minisig"));

    let target_dir = cfg
        .target_binary
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let tmp_path = target_dir.join(format!(".lab-node-apply-{}.tmp", Uuid::new_v4().simple()));

    let keys = cfg.public_keys.clone();
    let expected_uid = cfg.expected_request_uid;
    let triple = cfg.target_triple.clone();
    let fname = filename.clone();
    let tver = target_ver.clone();
    let check_magic = cfg.check_magic;
    let tmp_for_blocking = tmp_path.clone();

    tokio::task::spawn_blocking(move || -> anyhow::Result<TempFileGuard> {
        let guard = TempFileGuard::new(tmp_for_blocking.clone());

        // Open `.minisig` via O_NOFOLLOW + UID check.
        let (sig_file, sig_meta) = open_regular_nofollow(&staged_sig)
            .map_err(|e| anyhow::anyhow!("failed to open staged .minisig: {e}"))?;
        check_owner_uid(&sig_meta, expected_uid, &staged_sig)?;
        let mut minisig_text = String::new();
        sig_file
            .take(MAX_RELEASE_SIG_BYTES as u64 + 1)
            .read_to_string(&mut minisig_text)
            .context("failed to read staged .minisig")?;
        if minisig_text.len() > MAX_RELEASE_SIG_BYTES {
            bail!("staged .minisig exceeds maximum size");
        }

        // Open staged binary via O_NOFOLLOW + UID check and stream-copy into sibling temp file
        // in target_dir (`0600`, O_CREAT|O_EXCL), verifying Minisign + trusted comment + magic +
        // SHA-256 on the fly with zero 256 MiB RAM buffer.
        let (bin_file, bin_meta) = open_regular_nofollow(&staged_bin)
            .map_err(|e| anyhow::anyhow!("failed to open staged binary: {e}"))?;
        check_owner_uid(&bin_meta, expected_uid, &staged_bin)?;

        let mut dst = create_private_file_sync(&tmp_for_blocking)?;
        let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
        let (actual_sha, _bytes) = stream_verify_and_copy(
            bin_file,
            Some(&mut dst),
            MAX_RELEASE_BINARY_BYTES,
            &key_refs,
            &tver,
            &triple,
            &fname,
            &minisig_text,
            check_magic,
        )?;
        dst.sync_all()
            .context("failed to fsync copied candidate binary")?;
        drop(dst);

        if actual_sha != expected_sha {
            bail!("staged binary SHA-256 mismatch: expected {expected_sha}, got {actual_sha}");
        }
        Ok(guard)
    })
    .await
    .context("verify candidate task panicked")?
    .map(|guard| (target_ver, filename, tmp_path, guard))
}

fn check_owner_uid(
    meta: &std::fs::Metadata,
    expected_uid: Option<u32>,
    path: &Path,
) -> anyhow::Result<()> {
    #[cfg(unix)]
    if let Some(want_uid) = expected_uid {
        use std::os::unix::fs::MetadataExt as _;
        if meta.uid() != want_uid {
            bail!(
                "refusing staged file {} owned by uid {} (expected {want_uid})",
                path.display(),
                meta.uid()
            );
        }
    }
    #[cfg(not(unix))]
    let _ = (meta, expected_uid, path);
    Ok(())
}

/// CLI entrypoint for `lab-node apply-staged-update [--launchd] [--action apply|rollback|commit] --config <path>`.
pub async fn run_apply_staged_update(
    config_path: &Path,
    launchd: bool,
    action_str: Option<&str>,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    // In detached macOS LaunchAgent watchdog mode, immediately start a new session (`setsid`)
    // so `launchctl kickstart -k` of `io.testlab.node` cannot terminate this watchdog.
    #[cfg(unix)]
    if launchd {
        let _ = rustix::process::setsid();
    }

    let action_override = match action_str {
        Some("apply") => Some(ApplyAction::Apply),
        Some("commit") => Some(ApplyAction::Commit),
        Some("rollback") => Some(ApplyAction::Rollback),
        Some(other) => bail!("invalid --action {other:?}; expected apply, commit, or rollback"),
        None => None,
    };

    let cfg = WorkerConfig::load_unvalidated(config_path)?;
    // Ensure staging dir exists so helper probes work cleanly.
    let _ = staging_dir(&cfg.data_dir);

    let outcome = if launchd || cfg!(target_os = "macos") {
        let applier_cfg = ApplierConfig::for_current_binary(&cfg.data_dir, None)?;
        let supervisor = LaunchdSupervisor::new();
        run_applier_with_supervisor(&applier_cfg, &supervisor, action_override).await?
    } else {
        let supervisor = SystemdSupervisor::new().await;
        let expected_uid = {
            #[cfg(unix)]
            {
                if rustix::process::geteuid().is_root() {
                    supervisor.worker_ids().map(|(u, _)| u)
                } else {
                    None
                }
            }
            #[cfg(not(unix))]
            {
                None
            }
        };
        let applier_cfg = ApplierConfig::for_current_binary(&cfg.data_dir, expected_uid)?;
        run_applier_with_supervisor(&applier_cfg, &supervisor, action_override).await?
    };

    writeln!(out, "apply-staged-update completed: {outcome:?}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use sha2::{Digest as _, Sha256};

    use super::*;
    use crate::upgrade::test_helpers::{fake_elf_binary, make_test_keypair_and_sig};
    use crate::upgrade::{load_last_result, load_update_state};

    struct MockSupervisor {
        restarts: AtomicUsize,
        reset_failed_calls: AtomicUsize,
        helpers_refreshed: AtomicBool,
        helpers_restored: AtomicBool,
        helpers_cleaned: AtomicBool,
        smoke_should_fail: AtomicBool,
        health: Mutex<ServiceHealth>,
    }

    impl MockSupervisor {
        fn new(health: ServiceHealth) -> Self {
            Self {
                restarts: AtomicUsize::new(0),
                reset_failed_calls: AtomicUsize::new(0),
                helpers_refreshed: AtomicBool::new(false),
                helpers_restored: AtomicBool::new(false),
                helpers_cleaned: AtomicBool::new(false),
                smoke_should_fail: AtomicBool::new(false),
                health: Mutex::new(health),
            }
        }
    }

    #[async_trait]
    impl ServiceSupervisor for MockSupervisor {
        async fn restart_service(&self) -> anyhow::Result<()> {
            self.restarts.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn reset_failed(&self) -> anyhow::Result<()> {
            self.reset_failed_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn query_health(&self) -> ServiceHealth {
            self.health.lock().unwrap().clone()
        }
        async fn smoke_check(
            &self,
            _candidate_binary: &Path,
            _expected_version: &Version,
        ) -> anyhow::Result<()> {
            if self.smoke_should_fail.load(Ordering::SeqCst) {
                bail!("mock smoke check failed");
            }
            Ok(())
        }
        async fn refresh_helpers(&self, _installed_binary: &Path) -> anyhow::Result<bool> {
            self.helpers_refreshed.store(true, Ordering::SeqCst);
            Ok(true)
        }
        async fn restore_helpers(&self) -> anyhow::Result<()> {
            self.helpers_restored.store(true, Ordering::SeqCst);
            Ok(())
        }
        async fn cleanup_helpers_prev(&self) -> anyhow::Result<()> {
            self.helpers_cleaned.store(true, Ordering::SeqCst);
            Ok(())
        }
        async fn chown_update_file(&self, _path: &Path) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct TestFixture {
        tmp: tempfile::TempDir,
        cfg: ApplierConfig,
        update_id: Uuid,
        old_bytes: Vec<u8>,
        new_bytes: Vec<u8>,
        new_sha: String,
        filename: String,
    }

    fn setup_fixture(watch_timeout: Duration) -> TestFixture {
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        let upd_dir = tmp.path().join("updates");
        let stg_dir = upd_dir.join("staging");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&stg_dir).unwrap();

        let target_binary = bin_dir.join("lab-node");
        let old_bytes = fake_elf_binary(b"old-v0.3.0");
        std::fs::write(&target_binary, &old_bytes).unwrap();

        let new_bytes = fake_elf_binary(b"new-v0.4.0");
        let new_sha = hex::encode(Sha256::digest(&new_bytes));
        let target_ver = Version::parse("0.4.0").unwrap();
        let triple = "x86_64-unknown-linux-gnu";
        let filename = release_asset_filename(&target_ver, triple);
        let trusted =
            format!("timestamp:1760000000\tversion:{target_ver}\ttarget:{triple}\tfile:{filename}");
        let (pubkey_b64, minisig) =
            make_test_keypair_and_sig([1, 2, 3, 4, 5, 6, 7, 8], &new_bytes, &trusted);

        std::fs::write(stg_dir.join(&filename), &new_bytes).unwrap();
        std::fs::write(stg_dir.join(format!("{filename}.minisig")), &minisig).unwrap();

        let update_id = Uuid::new_v4();
        let req = ApplyRequest {
            action: ApplyAction::Apply,
            update_id,
            target_version: Some("0.4.0".into()),
            expected_sha256: Some(new_sha.clone()),
            staged_filename: Some(filename.clone()),
            reason: None,
        };
        std::fs::write(
            apply_request_path(&upd_dir),
            serde_json::to_vec(&req).unwrap(),
        )
        .unwrap();

        let cfg = ApplierConfig {
            target_binary,
            updates_dir: upd_dir,
            public_keys: vec![pubkey_b64],
            current_version: Version::parse("0.3.0").unwrap(),
            target_triple: triple.into(),
            expected_request_uid: None,
            watch_timeout,
            poll_interval: Duration::from_millis(15),
            check_magic: true,
            enforce_codesign: false,
        };

        TestFixture {
            tmp,
            cfg,
            update_id,
            old_bytes,
            new_bytes,
            new_sha,
            filename,
        }
    }

    #[test]
    fn parses_systemd_show_launchctl_print_and_passwd_cleanly() {
        assert_eq!(
            parse_systemd_show_health(
                "ActiveState=active\nSubState=running\nNRestarts=0\nExecMainStatus=0\nMainPID=4242\n"
            ),
            ServiceHealth::Running {
                n_restarts: Some(0),
                main_pid: Some(4242)
            }
        );
        assert!(matches!(
            parse_systemd_show_health("ActiveState=failed\nSubState=failed\nExecMainStatus=1\n"),
            ServiceHealth::Crashed(_)
        ));
        assert!(matches!(
            parse_systemd_show_health(
                "ActiveState=activating\nSubState=auto-restart\nNRestarts=0\n"
            ),
            ServiceHealth::Crashed(_)
        ));
        assert!(matches!(
            parse_systemd_show_health("ActiveState=active\nSubState=running\nNRestarts=1\n"),
            ServiceHealth::Crashed(_)
        ));

        assert_eq!(
            parse_launchctl_print_health(
                "state = running\npid = 900\nruns = 2\nlast exit code = 0\n"
            ),
            ServiceHealth::Running {
                n_restarts: Some(2),
                main_pid: Some(900)
            }
        );
        assert!(matches!(
            parse_launchctl_print_health("state = waiting\nlast exit code = 1\n"),
            ServiceHealth::Crashed(_)
        ));

        let passwd =
            "root:x:0:0:root:/root:/bin/bash\nlab-node:x:991:992::/nonexistent:/usr/sbin/nologin\n";
        assert_eq!(parse_passwd_uid_gid(passwd, "lab-node"), Some((991, 992)));
        assert_eq!(parse_passwd_uid_gid(passwd, "missing"), None);
    }

    #[tokio::test]
    async fn applier_commits_on_confirmed_verdict_and_cleans_prev() {
        let fx = setup_fixture(Duration::from_secs(5));
        let sup = MockSupervisor::new(ServiceHealth::Running {
            n_restarts: Some(0),
            main_pid: Some(1234),
        });

        // Background task simulates new worker writing `confirmed.<nonce>` once `pending-verify.json` appears.
        let upd_dir = fx.cfg.updates_dir.clone();
        let writer = tokio::spawn(async move {
            loop {
                if let Ok(Some(pv)) = load_pending_verify(&upd_dir) {
                    std::fs::write(confirmed_verdict_path(&upd_dir, &pv.nonce), b"ok").unwrap();
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });

        let outcome = run_applier_with_supervisor(&fx.cfg, &sup, None)
            .await
            .unwrap();
        writer.await.unwrap();

        assert_eq!(outcome, ApplierOutcome::Committed);
        assert_eq!(std::fs::read(&fx.cfg.target_binary).unwrap(), fx.new_bytes);
        assert!(!prev_binary_path(&fx.cfg.target_binary).exists());
        assert!(!pending_verify_path(&fx.cfg.updates_dir).exists());
        assert!(!apply_request_path(&fx.cfg.updates_dir).exists());
        assert!(sup.helpers_refreshed.load(Ordering::SeqCst));
        assert!(sup.helpers_cleaned.load(Ordering::SeqCst));
        assert_eq!(sup.restarts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn applier_exits_cleanly_on_ready_verdict_and_supports_post_watch_commit_and_rollback() {
        // 1. Test ready -> post-watch commit.
        let fx = setup_fixture(Duration::from_secs(5));
        let sup = MockSupervisor::new(ServiceHealth::Running {
            n_restarts: Some(0),
            main_pid: Some(1234),
        });
        let upd_dir = fx.cfg.updates_dir.clone();
        let writer = tokio::spawn(async move {
            loop {
                if let Ok(Some(pv)) = load_pending_verify(&upd_dir) {
                    std::fs::write(ready_verdict_path(&upd_dir, &pv.nonce), b"ready").unwrap();
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        let outcome = run_applier_with_supervisor(&fx.cfg, &sup, None)
            .await
            .unwrap();
        writer.await.unwrap();
        assert_eq!(outcome, ApplierOutcome::ArmedForPostWatch);
        assert!(prev_binary_path(&fx.cfg.target_binary).exists());
        assert!(pending_verify_path(&fx.cfg.updates_dir).exists());

        // Mismatched update_id rollback must be refused!
        let bad_rb = ApplyRequest {
            action: ApplyAction::Rollback,
            update_id: Uuid::new_v4(),
            target_version: None,
            expected_sha256: None,
            staged_filename: None,
            reason: Some("spoofed".into()),
        };
        std::fs::write(
            apply_request_path(&fx.cfg.updates_dir),
            serde_json::to_vec(&bad_rb).unwrap(),
        )
        .unwrap();
        assert!(
            run_applier_with_supervisor(&fx.cfg, &sup, None)
                .await
                .is_err()
        );
        assert!(pending_verify_path(&fx.cfg.updates_dir).exists());

        // Valid post-watch rollback restores old binary + helpers + records failed_versions!
        let good_rb = ApplyRequest {
            action: ApplyAction::Rollback,
            update_id: fx.update_id,
            target_version: None,
            expected_sha256: None,
            staged_filename: None,
            reason: Some("Doctor failed after labd returned".into()),
        };
        std::fs::write(
            apply_request_path(&fx.cfg.updates_dir),
            serde_json::to_vec(&good_rb).unwrap(),
        )
        .unwrap();
        let rb_outcome = run_applier_with_supervisor(&fx.cfg, &sup, None)
            .await
            .unwrap();
        assert!(matches!(rb_outcome, ApplierOutcome::RolledBack(_)));
        assert_eq!(std::fs::read(&fx.cfg.target_binary).unwrap(), fx.old_bytes);
        assert!(sup.helpers_restored.load(Ordering::SeqCst));
        assert!(!pending_verify_path(&fx.cfg.updates_dir).exists());
        assert_eq!(
            load_update_state(&fx.cfg.updates_dir)
                .unwrap()
                .failed_versions,
            vec!["0.4.0".to_owned()]
        );
        let last = load_last_result(&fx.cfg.updates_dir).unwrap().unwrap();
        assert_eq!(last.outcome, UpdateResultOutcome::RolledBack);
        assert!(!last.reported);
    }

    #[tokio::test]
    async fn applier_rolls_back_immediately_on_crash_rollback_verdict_or_timeout() {
        // 1. Immediate crash detection rollback.
        let fx_crash = setup_fixture(Duration::from_secs(5));
        let sup_crash = MockSupervisor::new(ServiceHealth::Crashed("segfault".into()));
        let res = run_applier_with_supervisor(&fx_crash.cfg, &sup_crash, None)
            .await
            .unwrap();
        assert!(matches!(res, ApplierOutcome::RolledBack(ref r) if r.contains("segfault")));
        assert_eq!(
            std::fs::read(&fx_crash.cfg.target_binary).unwrap(),
            fx_crash.old_bytes
        );
        assert_eq!(sup_crash.restarts.load(Ordering::SeqCst), 2);
        assert_eq!(sup_crash.reset_failed_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            load_update_state(&fx_crash.cfg.updates_dir)
                .unwrap()
                .failed_versions,
            vec!["0.4.0".to_owned()]
        );

        // 2. Rollback verdict during watch window.
        let fx_rb = setup_fixture(Duration::from_secs(5));
        let sup_rb = MockSupervisor::new(ServiceHealth::Running {
            n_restarts: Some(0),
            main_pid: Some(555),
        });
        let upd_dir = fx_rb.cfg.updates_dir.clone();
        let writer = tokio::spawn(async move {
            loop {
                if let Ok(Some(pv)) = load_pending_verify(&upd_dir) {
                    std::fs::write(
                        rollback_verdict_path(&upd_dir, &pv.nonce),
                        b"doctor regression",
                    )
                    .unwrap();
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        let res_rb = run_applier_with_supervisor(&fx_rb.cfg, &sup_rb, None)
            .await
            .unwrap();
        writer.await.unwrap();
        assert!(
            matches!(res_rb, ApplierOutcome::RolledBack(ref r) if r.contains("doctor regression"))
        );
        assert_eq!(
            std::fs::read(&fx_rb.cfg.target_binary).unwrap(),
            fx_rb.old_bytes
        );

        // 3. Watch timeout rollback.
        let fx_to = setup_fixture(Duration::from_millis(60));
        let sup_to = MockSupervisor::new(ServiceHealth::Running {
            n_restarts: Some(0),
            main_pid: Some(555),
        });
        let res_to = run_applier_with_supervisor(&fx_to.cfg, &sup_to, None)
            .await
            .unwrap();
        assert!(matches!(res_to, ApplierOutcome::RolledBack(ref r) if r.contains("Timed out")));
        assert_eq!(
            std::fs::read(&fx_to.cfg.target_binary).unwrap(),
            fx_to.old_bytes
        );
    }

    #[tokio::test]
    async fn applier_unlinks_invalid_request_before_failing_and_rejects_symlinks() {
        let fx = setup_fixture(Duration::from_secs(1));
        let sup = MockSupervisor::new(ServiceHealth::Running {
            n_restarts: Some(0),
            main_pid: Some(1),
        });

        // 1. Corrupt apply.request must be unlinked immediately so systemd.path never loops.
        std::fs::write(apply_request_path(&fx.cfg.updates_dir), b"{not-json").unwrap();
        assert!(
            run_applier_with_supervisor(&fx.cfg, &sup, None)
                .await
                .is_err()
        );
        assert!(
            !apply_request_path(&fx.cfg.updates_dir).exists(),
            "apply.request MUST be unlinked even on parse failure"
        );
        let last = load_last_result(&fx.cfg.updates_dir).unwrap().unwrap();
        assert_eq!(last.outcome, UpdateResultOutcome::Failed);

        // 2. Symlinked staged binary must be rejected via O_NOFOLLOW without swapping target.
        #[cfg(unix)]
        {
            let fx_sym = setup_fixture(Duration::from_secs(1));
            let staged_bin = fx_sym
                .cfg
                .updates_dir
                .join("staging")
                .join(&fx_sym.filename);
            let decoy = fx_sym.tmp.path().join("decoy");
            std::fs::write(&decoy, &fx_sym.new_bytes).unwrap();
            std::fs::remove_file(&staged_bin).unwrap();
            std::os::unix::fs::symlink(&decoy, &staged_bin).unwrap();

            let err = run_applier_with_supervisor(&fx_sym.cfg, &sup, None)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("symlink"), "{err}");
            assert_eq!(
                std::fs::read(&fx_sym.cfg.target_binary).unwrap(),
                fx_sym.old_bytes
            );
            assert_eq!(sup.restarts.load(Ordering::SeqCst), 0);
        }

        // 3. Smoke-check failure prevents binary swap.
        let fx_smoke = setup_fixture(Duration::from_secs(1));
        let sup_smoke = MockSupervisor::new(ServiceHealth::Running {
            n_restarts: Some(0),
            main_pid: Some(1),
        });
        sup_smoke.smoke_should_fail.store(true, Ordering::SeqCst);
        let err = run_applier_with_supervisor(&fx_smoke.cfg, &sup_smoke, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("smoke check"), "{err}");
        assert_eq!(
            std::fs::read(&fx_smoke.cfg.target_binary).unwrap(),
            fx_smoke.old_bytes
        );
        assert_eq!(sup_smoke.restarts.load(Ordering::SeqCst), 0);
        assert!(!fx_smoke.new_sha.is_empty());
    }
}
