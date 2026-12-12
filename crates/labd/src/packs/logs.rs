//! 3-layer hybrid diagnostic log collector and runbook bundle packager (§9.5).
//!
//! Composes:
//! 1. Declarative paths/globs (`logs.paths[]`, always including `$LAB_LOG_DIR`):
//!    - Windows: `[System.IO.FileShare]::ReadWrite -bor [System.IO.FileShare]::Delete` (reads locked logs)
//!    - Linux: `find -xdev` (never crosses filesystems)
//!    - macOS: BSD-safe `stat -f '%m\t%z\t%N'` (never GNU `find -printf`)
//! 2. Declarative OS-native collectors (`logs.native`):
//!    - `windows_event_log` (`Get-WinEvent`)
//!    - `journald` (`journalctl -u`)
//!    - `macos_unified_log` (`/usr/bin/log show`)
//! 3. Optional custom `logs.script` writing files into `$LAB_BUNDLE_DIR/custom/`.
//!
//! Enforces `MAX_FILES = 200`, `TAIL_BYTES = 20 MiB`, `MAX_TOTAL = 300 MiB`,
//! `STAGE_TIMEOUT = 10m`, symlink-escape refusal, zip-slip-safe entry names, `MANIFEST.txt`,
//! UTF-8 + UTF-16LE secret scrubbing, atomic `.zip.part` -> `.zip` promotion, and guaranteed
//! guest staging cleanup.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use lab_core::{
    LabResult, LogCollectorSpec, LogPathRule, Machine, OsFamily, PackShell, Provider, SoftwarePack,
};
use serde::Deserialize;
use uuid::Uuid;
use zip::CompressionMethod;
use zip::write::SimpleFileOptions;

use super::runner::{GuestScriptRunner, ScriptRunSpec, exec_ps, guest_log_dir, ps_quote, sh_quote};
use super::scrub::Scrub;
use super::{pack_logs_dir, pack_logs_zip, store};
use crate::error::internal;
use crate::jobs::JobCtx;
use crate::secrets::redact_bytes;
use crate::state::AppState;

/// Per-file byte cap (tail kept when exceeded): 20 MiB.
pub const TAIL_BYTES: u64 = 20 << 20;
/// Whole-collection byte cap: 300 MiB.
pub const MAX_TOTAL: u64 = 300 << 20;
/// Maximum files staged per collection (newest by mtime).
pub const MAX_FILES: usize = 200;
const STAGE_TIMEOUT: Duration = Duration::from_mins(10);

pub fn steps() -> Vec<String> {
    vec![
        "Finding log files".to_owned(),
        "Copying logs from the machine".to_owned(),
        "Packing the zip".to_owned(),
    ]
}

/// One staged guest file reported by the guest staging script.
#[derive(Debug, Clone, Deserialize)]
pub struct StagedFile {
    pub staged: String,
    pub source: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub copied: u64,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub error: Option<String>,
}

/// Collect diagnostic logs for `(machine, pack)` across all 3 hybrid layers and write a
/// scrubbed zip to `<data_dir>/packs/logs/<machine_id>/<pack_id>/<job_id>.zip`.
pub async fn collect_pack_logs(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    machine: &Machine,
    pack: &SoftwarePack,
    params: &BTreeMap<String, String>,
    options: &BTreeMap<String, String>,
) -> LabResult<String> {
    let scrub = super::scrub::all_secrets(st, Some(machine.id)).await;
    let stage_id = Uuid::new_v4();
    let stage_dir = match machine.os {
        OsFamily::Windows => format!(r"C:\Windows\Temp\testlab-logs-{stage_id}"),
        OsFamily::Linux | OsFamily::MacOs => format!("/var/tmp/testlab-logs-{stage_id}"),
    };
    let tmp =
        pack_logs_dir(&st.config.data_dir, machine.id, pack.id).join(format!("{}.tmp", ctx.id()));

    let runner = GuestScriptRunner::new(provider);
    let result = collect_pack_logs_inner(
        st, ctx, provider, &runner, machine, pack, params, options, &scrub, &stage_dir, &tmp,
    )
    .await;

    let _ = tokio::fs::remove_dir_all(&tmp).await;
    runner
        .cleanup_dir(&machine.backend_ref, machine.os, &stage_dir)
        .await;
    result.map_err(|e| scrub.err(e))
}

#[expect(
    clippy::too_many_arguments,
    reason = "inner pipeline shares pre-created staging paths for guaranteed cleanup"
)]
async fn collect_pack_logs_inner(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    runner: &GuestScriptRunner<'_>,
    machine: &Machine,
    pack: &SoftwarePack,
    params: &BTreeMap<String, String>,
    options: &BTreeMap<String, String>,
    scrub: &Scrub,
    stage_dir: &str,
    tmp: &Path,
) -> LabResult<String> {
    ctx.step(0, None).await?;
    let os_spec = pack.manifest.os.get(machine.os);
    let log_spec = os_spec.and_then(|s| s.logs.clone()).unwrap_or_default();

    // Always include `$LAB_LOG_DIR` automatically as the first Layer 1 path rule.
    let mut rules = vec![LogPathRule {
        root: guest_log_dir(machine.os, &pack.manifest.slug),
        extensions: vec![],
        include_rotated: true,
        max_depth: Some(4),
        path_regex: None,
    }];
    rules.extend(log_spec.paths.clone());

    // Stage Layer 1 (paths) + Layer 2 (OS-native collectors).
    let stage_out = match machine.os {
        OsFamily::Windows => {
            let script = build_windows_stage_script(&rules, &log_spec, stage_dir);
            exec_ps(provider, &machine.backend_ref, &script, STAGE_TIMEOUT).await?
        }
        OsFamily::Linux => {
            let script = build_linux_stage_script(&rules, &log_spec, stage_dir);
            provider
                .require_guest()?
                .exec(
                    &machine.backend_ref,
                    "/bin/sh",
                    &["-c".to_owned(), script],
                    Some(STAGE_TIMEOUT),
                )
                .await?
        }
        OsFamily::MacOs => {
            let script = build_macos_stage_script(&rules, &log_spec, stage_dir);
            provider
                .require_guest()?
                .exec(
                    &machine.backend_ref,
                    "/bin/sh",
                    &["-c".to_owned(), script],
                    Some(STAGE_TIMEOUT),
                )
                .await?
        }
    };

    let mut files = parse_staged_files(&stage_out.stdout).unwrap_or_default();

    // Layer 3: optional custom `logs.script` writing files into `$LAB_BUNDLE_DIR/custom/`.
    let mut custom_out_dir: Option<String> = None;
    if let Some(custom_hook) = &log_spec.script {
        let shell = custom_hook
            .shell
            .or_else(|| os_spec.and_then(|s| s.shell))
            .unwrap_or(match machine.os {
                OsFamily::Windows => PackShell::Powershell,
                OsFamily::Linux | OsFamily::MacOs => PackShell::Sh,
            });
        let timeout = Duration::from_secs(u64::from(custom_hook.timeout_secs.unwrap_or(300)));
        let custom_run = runner
            .run(
                &ScriptRunSpec {
                    backend_ref: machine.backend_ref.clone(),
                    os: machine.os,
                    shell,
                    slug: pack.manifest.slug.clone(),
                    hook_name: "logs-custom".to_owned(),
                    script: custom_hook.script.clone(),
                    params: params.clone(),
                    options: options.clone(),
                    artifact: None,
                    timeout,
                    tee_to_log_dir: false,
                    want_result_file: false,
                    want_bundle_dir: true,
                    cancellation: Some(ctx.cancellation().clone()),
                },
                scrub,
            )
            .await;

        match custom_run {
            Ok(outcome) => {
                custom_out_dir = outcome.out_dir.clone();
                if let Some(ref bdir) = outcome.bundle_dir {
                    let custom_files =
                        enumerate_bundle_dir(provider, &machine.backend_ref, machine.os, bdir)
                            .await;
                    for mut cf in custom_files {
                        if !cf.source.starts_with("custom/") {
                            cf.source = format!("custom/{}", cf.source.trim_start_matches('/'));
                        }
                        files.push(cf);
                    }
                }
            }
            Err(e) => {
                ctx.log(format!(
                    "Custom log script failed (continuing with declarative logs): {}",
                    scrub.text(&e.to_string())
                ))
                .await?;
            }
        }
    }

    // Enforce global caps even across combined layers.
    if files.len() > MAX_FILES {
        files.truncate(MAX_FILES);
    }

    let ok_count = files.iter().filter(|f| f.error.is_none()).count();
    let total_copied: u64 = files
        .iter()
        .filter(|f| f.error.is_none())
        .map(|f| f.copied)
        .sum();
    ctx.log(format!(
        "Found {ok_count} log file(s), {:.1} MB to copy",
        total_copied as f64 / 1e6
    ))
    .await?;

    ctx.step(1, None).await?;
    tokio::fs::create_dir_all(tmp).await.map_err(internal)?;
    let mut pulled: Vec<(String, PathBuf)> = Vec::new();
    let mut manifest = String::from(
        "Testlab software pack log collection\n\
         Known secrets are replaced with <redacted> (UTF-8 and UTF-16LE).\n\
         Oversized files keep only their last 20 MiB.\n\n",
    );
    let _ = writeln!(
        manifest,
        "Machine: {} ({})",
        machine.name, machine.backend_ref
    );
    let _ = writeln!(manifest, "Pack: {} ({})", pack.name, pack.slug);
    let _ = writeln!(
        manifest,
        "Collected: {}\n",
        crate::db::fmt_ts(crate::db::now())
    );

    let mut total_pulled_bytes: u64 = 0;
    for (idx, f) in files.iter().enumerate() {
        let source = scrub.text(&f.source);
        if let Some(err) = &f.error {
            let _ = writeln!(manifest, "SKIPPED {source}: {}", scrub.text(err));
            continue;
        }
        if ctx.cancellation().is_cancelled() {
            break;
        }
        if total_pulled_bytes >= MAX_TOTAL {
            let _ = writeln!(manifest, "SKIPPED {source}: collection total cap reached");
            continue;
        }
        let local = tmp.join(format!("{idx:04}.bin"));
        match provider
            .require_guest()?
            .pull_file(&machine.backend_ref, &f.staged, &local)
            .await
        {
            Ok(bytes) => {
                total_pulled_bytes = total_pulled_bytes.saturating_add(bytes);
                let tail_note = if f.truncated {
                    format!(", last {bytes} kept")
                } else {
                    String::new()
                };
                let _ = writeln!(manifest, "{source}  ({} bytes{tail_note})", f.size);
                if let Some(entry_name) = normalize_zip_name(&source) {
                    pulled.push((entry_name, local));
                } else {
                    let _ = writeln!(manifest, "SKIPPED {source}: unsafe zip path");
                }
            }
            Err(e) => {
                let msg = scrub.text(&e.to_string());
                ctx.log(format!("Couldn't copy {source}: {msg}")).await?;
                let _ = writeln!(manifest, "FAILED {source}: {msg}");
            }
        }
    }

    if let Some(ref od) = custom_out_dir {
        runner
            .cleanup_dir(&machine.backend_ref, machine.os, od)
            .await;
    }

    // Append current recorded pack status to MANIFEST.txt.
    if let Ok(Some(mp)) = store::get_machine_pack(&st.db, machine.id, pack.id).await {
        let _ = writeln!(
            manifest,
            "\nPack state: {:?} (healthy: {}, deferred_start: {})",
            mp.state, mp.healthy, mp.deferred_start
        );
        if let Some(v) = &mp.version {
            let _ = writeln!(manifest, "Version: {v}");
        }
        if let Some(s) = &mp.summary {
            let _ = writeln!(manifest, "Summary: {s}");
        }
    }

    ctx.step(2, None).await?;
    let zip_path = pack_logs_zip(&st.config.data_dir, machine.id, pack.id, ctx.id());
    if let Some(parent) = zip_path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(internal)?;
    }
    let part = zip_path.with_extension("zip.part");
    let part_clone = part.clone();
    let secrets: Vec<String> = scrub.values().into_iter().map(str::to_owned).collect();
    let (size, redactions) = tokio::task::spawn_blocking(move || {
        write_scrubbed_zip(&part_clone, &manifest, &pulled, &secrets)
    })
    .await
    .map_err(internal)??;
    tokio::fs::rename(&part, &zip_path)
        .await
        .map_err(internal)?;

    if redactions > 0 {
        ctx.log(format!(
            "Replaced {redactions} secret occurrence(s) in collected logs with <redacted>"
        ))
        .await?;
    }

    if let Some(old_job) =
        store::set_machine_pack_logs(&st.db, machine.id, pack.id, ctx.id(), size).await?
        && old_job != ctx.id()
    {
        let _ = tokio::fs::remove_file(pack_logs_zip(
            &st.config.data_dir,
            machine.id,
            pack.id,
            old_job,
        ))
        .await;
    }
    let _ = crate::services::machines::emit_machine(st, machine.id).await;
    Ok(format!(
        "Collected {ok_count} file(s) into a {:.1} MB zip",
        size as f64 / 1e6
    ))
}

/// Pull all regular files from a runbook's `$LAB_BUNDLE_DIR` (refusing symlinks), scrub in
/// UTF-8 and UTF-16LE, and atomically write a zip to `dest_zip`. Returns `Some(size_bytes)` if
/// at least one file was captured, or `None` if `$LAB_BUNDLE_DIR` was empty.
pub async fn collect_runbook_bundle(
    provider: &Arc<dyn Provider>,
    machine: &Machine,
    runbook_slug: &str,
    bundle_dir: &str,
    dest_zip: &Path,
    scrub: &Scrub,
) -> LabResult<Option<u64>> {
    let files = enumerate_bundle_dir(provider, &machine.backend_ref, machine.os, bundle_dir).await;
    if files.is_empty() {
        return Ok(None);
    }
    let tmp = tempfile::tempdir().map_err(internal)?;
    let mut pulled: Vec<(String, PathBuf)> = Vec::new();
    let mut manifest = format!(
        "Testlab runbook diagnostic bundle\nRunbook: {runbook_slug}\nMachine: {} ({})\nCollected: {}\n\n",
        machine.name,
        machine.backend_ref,
        crate::db::fmt_ts(crate::db::now())
    );
    let mut total_bytes = 0u64;
    for (idx, f) in files.iter().take(MAX_FILES).enumerate() {
        let source = scrub.text(&f.source);
        if let Some(err) = &f.error {
            let _ = writeln!(manifest, "SKIPPED {source}: {}", scrub.text(err));
            continue;
        }
        if total_bytes >= MAX_TOTAL {
            break;
        }
        let local = tmp.path().join(format!("{idx:04}.bin"));
        match provider
            .require_guest()?
            .pull_file(&machine.backend_ref, &f.staged, &local)
            .await
        {
            Ok(bytes) => {
                total_bytes = total_bytes.saturating_add(bytes);
                let _ = writeln!(manifest, "{source}  ({bytes} bytes)");
                if let Some(entry_name) = normalize_zip_name(&source) {
                    pulled.push((entry_name, local));
                }
            }
            Err(e) => {
                let _ = writeln!(manifest, "FAILED {source}: {}", scrub.text(&e.to_string()));
            }
        }
    }
    if pulled.is_empty() {
        return Ok(None);
    }
    if let Some(parent) = dest_zip.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(internal)?;
    }
    let part = dest_zip.with_extension("zip.part");
    let part_clone = part.clone();
    let secrets: Vec<String> = scrub.values().into_iter().map(str::to_owned).collect();
    let (size, _) = tokio::task::spawn_blocking(move || {
        write_scrubbed_zip(&part_clone, &manifest, &pulled, &secrets)
    })
    .await
    .map_err(internal)??;
    tokio::fs::rename(&part, dest_zip).await.map_err(internal)?;
    Ok(Some(size))
}

/// Normalize an arbitrary guest path into a safe, relative zip entry name (zip-slip defense).
///
/// Strips Windows drive prefixes (`C:`), leading slashes, backslashes -> `/`, and rejects any
/// path containing `..`, `.`, NUL bytes, or no valid components.
pub fn normalize_zip_name(raw: &str) -> Option<String> {
    if raw.contains('\0') {
        return None;
    }
    let replaced = raw.replace('\\', "/");
    let trimmed = replaced.trim();
    // Strip Windows drive letter prefix like `C:/...`
    let without_drive = if trimmed.len() >= 2
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':'
    {
        &trimmed[2..]
    } else {
        trimmed
    };
    let mut parts = Vec::new();
    for seg in without_drive.split('/') {
        let s = seg.trim();
        if s.is_empty() {
            continue;
        }
        if s == "." || s == ".." {
            return None;
        }
        parts.push(s);
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// Write a deflated zip (`MANIFEST.txt` first) with UTF-8 and UTF-16LE scrubbing and entry
/// deduplication. Returns `(zip_size_bytes, total_redactions)`.
pub fn write_scrubbed_zip(
    path: &Path,
    manifest: &str,
    files: &[(String, PathBuf)],
    secrets: &[String],
) -> LabResult<(u64, usize)> {
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let file = std::fs::File::create(path).map_err(internal)?;
    let mut writer = zip::ZipWriter::new(file);
    let opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .large_file(true);

    let mut redactions = 0usize;
    let mut used_names = HashSet::new();
    used_names.insert("MANIFEST.txt".to_owned());

    let mut manifest_bytes = manifest.as_bytes().to_vec();
    redactions += redact_bytes(&mut manifest_bytes, &refs);
    writer.start_file("MANIFEST.txt", opts).map_err(internal)?;
    writer.write_all(&manifest_bytes).map_err(internal)?;

    for (raw_name, local_path) in files {
        let Some(clean_name) = normalize_zip_name(raw_name) else {
            continue;
        };
        let mut data = std::fs::read(local_path).map_err(internal)?;
        redactions += redact_bytes(&mut data, &refs);
        let mut entry = clean_name.clone();
        let mut k = 1u32;
        while !used_names.insert(entry.clone()) {
            k += 1;
            entry = format!("{clean_name}.{k}");
        }
        writer.start_file(entry, opts).map_err(internal)?;
        writer.write_all(&data).map_err(internal)?;
    }

    let finished = writer.finish().map_err(internal)?;
    let size = finished.metadata().map_err(internal)?.len();
    Ok((size, redactions))
}

/// Parse JSON output (`StagedFile` array or single object) emitted by a guest staging script.
pub fn parse_staged_files(stdout: &str) -> Option<Vec<StagedFile>> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Some(Vec::new());
    }
    if let Ok(list) = serde_json::from_str::<Vec<StagedFile>>(trimmed) {
        return Some(list);
    }
    if let Ok(one) = serde_json::from_str::<StagedFile>(trimmed) {
        return Some(vec![one]);
    }
    // Extract trailing JSON array if noisy lines preceded it.
    let start = trimmed.find('[')?;
    let end = trimmed.rfind(']')?;
    if end > start
        && let Ok(list) = serde_json::from_str::<Vec<StagedFile>>(&trimmed[start..=end])
    {
        return Some(list);
    }
    None
}

async fn enumerate_bundle_dir(
    provider: &Arc<dyn Provider>,
    backend_ref: &str,
    os: OsFamily,
    bundle_dir: &str,
) -> Vec<StagedFile> {
    let out = match os {
        OsFamily::Windows => {
            let script = format!(
                "$ErrorActionPreference = 'SilentlyContinue'\n\
                 $root = {}\n\
                 if (-not (Test-Path -LiteralPath $root)) {{ Write-Output '[]'; exit 0 }}\n\
                 $rootFull = (Get-Item -LiteralPath $root).FullName.TrimEnd('\\') + '\\'\n\
                 $items = @()\n\
                 Get-ChildItem -LiteralPath $root -Recurse -File | ForEach-Object {{\n\
                   if ($_.Attributes -band [IO.FileAttributes]::ReparsePoint) {{ return }}\n\
                   $full = $_.FullName\n\
                   if (-not $full.StartsWith($rootFull, [StringComparison]::OrdinalIgnoreCase)) {{ return }}\n\
                   $rel = $full.Substring($rootFull.Length).Replace('\\','/')\n\
                   $items += [PSCustomObject]@{{ staged = $full; source = $rel; size = [int64]$_.Length; copied = [int64]$_.Length; truncated = $false }}\n\
                 }}\n\
                 if ($items.Count -eq 0) {{ Write-Output '[]' }} else {{ ConvertTo-Json -InputObject @($items) -Depth 4 -Compress }}",
                ps_quote(bundle_dir)
            );
            exec_ps(provider, backend_ref, &script, Duration::from_secs(60)).await
        }
        OsFamily::Linux | OsFamily::MacOs => {
            let script = format!(
                "ROOT={}\n\
                 [ -d \"$ROOT\" ] || {{ printf '[]\\n'; exit 0; }}\n\
                 if command -v python3 >/dev/null 2>&1; then\n\
                   python3 - \"$ROOT\" <<'PY'\n\
import json, os, sys\n\
root = os.path.realpath(sys.argv[1])\n\
out = []\n\
for dirpath, dirnames, filenames in os.walk(root, followlinks=False):\n\
    dirnames[:] = [d for d in dirnames if not os.path.islink(os.path.join(dirpath, d))]\n\
    for fn in filenames:\n\
        full = os.path.join(dirpath, fn)\n\
        if os.path.islink(full):\n\
            continue\n\
        real = os.path.realpath(full)\n\
        if not (real == root or real.startswith(root + os.sep)):\n\
            continue\n\
        st = os.stat(real)\n\
        rel = os.path.relpath(real, root).replace('\\\\', '/')\n\
        out.append({{'staged': real, 'source': rel, 'size': st.st_size, 'copied': st.st_size, 'truncated': False}})\n\
print(json.dumps(out))\n\
PY\n\
                 else\n\
                   printf '[]\\n'\n\
                 fi",
                sh_quote(bundle_dir)
            );
            match provider.require_guest() {
                Ok(guest) => {
                    guest
                        .exec(
                            backend_ref,
                            "/bin/sh",
                            &["-c".to_owned(), script],
                            Some(Duration::from_secs(60)),
                        )
                        .await
                }
                Err(e) => Err(e),
            }
        }
    };
    out.ok()
        .and_then(|o| parse_staged_files(&o.stdout))
        .unwrap_or_default()
}

// ===========================================================================
// Guest staging script generators (Windows, Linux, macOS)
// ===========================================================================

fn build_windows_stage_script(
    rules: &[LogPathRule],
    spec: &LogCollectorSpec,
    stage_dir: &str,
) -> String {
    let rules_json = serde_json::to_string(rules).unwrap_or_else(|_| "[]".to_owned());
    let win_evt = spec
        .native
        .as_ref()
        .and_then(|n| n.windows_event_log.as_ref());
    let evt_json = serde_json::to_string(&win_evt).unwrap_or_else(|_| "null".to_owned());

    format!(
        r#"$ErrorActionPreference = 'SilentlyContinue'
$ProgressPreference = 'SilentlyContinue'
$stageDir = {stage}
$tailBytes = [int64]{tail}
$maxTotal = [int64]{max_total}
$maxFiles = [int]{max_files}
New-Item -ItemType Directory -Force -Path $stageDir | Out-Null
& icacls.exe $stageDir /inheritance:r /grant:r 'SYSTEM:(OI)(CI)F' 'Administrators:(OI)(CI)F' | Out-Null

$rules = ConvertFrom-Json -InputObject {rules_q}
$candidates = [System.Collections.Generic.List[object]]::new()
$seen = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)

foreach ($rule in @($rules)) {{
    $root = [string]$rule.root
    if (-not $root -or -not (Test-Path -LiteralPath $root)) {{ continue }}
    $rootItem = Get-Item -LiteralPath $root
    if ($rootItem.Attributes -band [IO.FileAttributes]::ReparsePoint) {{ continue }}
    $rootFull = $rootItem.FullName.TrimEnd('\') + '\'
    $exts = @($rule.extensions | ForEach-Object {{ ([string]$_).ToLowerInvariant() }})
    $includeRot = [bool]$rule.include_rotated
    $pat = if ($rule.path_regex) {{ [string]$rule.path_regex }} else {{ $null }}
    $maxDepth = if ($null -ne $rule.max_depth) {{ [int]$rule.max_depth }} else {{ 32 }}

    $queue = [System.Collections.Generic.Queue[object]]::new()
    $queue.Enqueue(@{{ path = $rootItem.FullName; depth = 0 }})
    while ($queue.Count -gt 0) {{
        $cur = $queue.Dequeue()
        foreach ($entry in @(Get-ChildItem -LiteralPath $cur.path -Force)) {{
            if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) {{ continue }}
            if (-not $entry.FullName.StartsWith($rootFull, [StringComparison]::OrdinalIgnoreCase)) {{ continue }}
            if ($entry.PSIsContainer) {{
                if ($cur.depth -lt $maxDepth) {{ $queue.Enqueue(@{{ path = $entry.FullName; depth = $cur.depth + 1 }}) }}
                continue
            }}
            $full = $entry.FullName
            if ($pat -and ($full -notmatch $pat)) {{ continue }}
            if ($exts.Count -gt 0) {{
                $nameLow = $entry.Name.ToLowerInvariant()
                $matched = $false
                foreach ($ext in $exts) {{
                    if ($nameLow.EndsWith($ext)) {{ $matched = $true; break }}
                    if ($includeRot -and $nameLow.Contains("$ext.")) {{ $matched = $true; break }}
                }}
                if (-not $matched) {{ continue }}
            }}
            if ($seen.Add($full)) {{
                $candidates.Add($entry)
            }}
        }}
    }}
}}

$ordered = @($candidates | Sort-Object LastWriteTimeUtc -Descending | Select-Object -First $maxFiles)
$staged = [System.Collections.Generic.List[object]]::new()
$total = [int64]0
$idx = 0

foreach ($f in $ordered) {{
    $idx++
    if ($total -ge $maxTotal) {{
        $staged.Add([PSCustomObject]@{{ staged = ''; source = $f.FullName; size = [int64]$f.Length; copied = [int64]0; truncated = $false; error = 'total cap reached' }})
        continue
    }}
    $dst = Join-Path $stageDir ("f-{{0:D4}}.bin" -f $idx)
    try {{
        $fs = [System.IO.File]::Open($f.FullName, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, ([System.IO.FileShare]::ReadWrite -bor [System.IO.FileShare]::Delete))
        try {{
            $len = [int64]$fs.Length
            $take = [Math]::Min($len, [Math]::Min($tailBytes, $maxTotal - $total))
            $trunc = $take -lt $len
            if ($trunc) {{ $null = $fs.Seek($len - $take, [System.IO.SeekOrigin]::Begin) }}
            $out = [System.IO.File]::Create($dst)
            try {{
                $buf = New-Object byte[] 65536
                $rem = $take
                while ($rem -gt 0) {{
                    $n = $fs.Read($buf, 0, [int][Math]::Min($buf.Length, $rem))
                    if ($n -le 0) {{ break }}
                    $out.Write($buf, 0, $n)
                    $rem -= $n
                }}
            }} finally {{ $out.Dispose() }}
            $copied = $take - $rem
            $total += $copied
            $staged.Add([PSCustomObject]@{{ staged = $dst; source = $f.FullName; size = $len; copied = $copied; truncated = $trunc; error = $null }})
        }} finally {{ $fs.Dispose() }}
    }} catch {{
        $staged.Add([PSCustomObject]@{{ staged = ''; source = $f.FullName; size = [int64]$f.Length; copied = [int64]0; truncated = $false; error = $_.Exception.Message }})
    }}
}}

$evtCfg = ConvertFrom-Json -InputObject {evt_q}
if ($null -ne $evtCfg) {{
    $evtDst = Join-Path $stageDir 'event-log.txt'
    $evtOutName = if ($evtCfg.output_file) {{ [string]$evtCfg.output_file }} else {{ 'Event Log/events.txt' }}
    $maxEv = if ($evtCfg.max_events_per_source) {{ [int]$evtCfg.max_events_per_source }} else {{ 2500 }}
    $lines = [System.Collections.Generic.List[string]]::new()
    foreach ($prov in @($evtCfg.providers)) {{
        Get-WinEvent -FilterHashtable @{{ ProviderName = [string]$prov }} -MaxEvents $maxEv | ForEach-Object {{
            $lines.Add("$($_.TimeCreated.ToString('o')) [$($_.LevelDisplayName)] $($_.ProviderName) ($($_.Id)): $($_.Message)")
        }}
    }}
    foreach ($glob in @($evtCfg.log_name_globs)) {{
        Get-WinEvent -ListLog ([string]$glob) | ForEach-Object {{
            Get-WinEvent -LogName $_.LogName -MaxEvents $maxEv | ForEach-Object {{
                $lines.Add("$($_.TimeCreated.ToString('o')) [$($_.LevelDisplayName)] $($_.LogName)/$($_.ProviderName) ($($_.Id)): $($_.Message)")
            }}
        }}
    }}
    if ($evtCfg.msi_match_regex) {{
        $rx = [string]$evtCfg.msi_match_regex
        Get-WinEvent -FilterHashtable @{{ LogName = 'Application'; ProviderName = 'MsiInstaller' }} -MaxEvents $maxEv | Where-Object {{ $_.Message -match $rx }} | ForEach-Object {{
            $lines.Add("$($_.TimeCreated.ToString('o')) [$($_.LevelDisplayName)] MsiInstaller ($($_.Id)): $($_.Message)")
        }}
    }}
    if ($lines.Count -gt 0) {{
        [System.IO.File]::WriteAllLines($evtDst, $lines, [System.Text.Encoding]::UTF8)
        $item = Get-Item -LiteralPath $evtDst
        $staged.Add([PSCustomObject]@{{ staged = $evtDst; source = $evtOutName; size = [int64]$item.Length; copied = [int64]$item.Length; truncated = $false; error = $null }})
    }}
}}

if ($staged.Count -eq 0) {{ Write-Output '[]' }} else {{ ConvertTo-Json -InputObject @($staged) -Depth 4 -Compress }}
"#,
        stage = ps_quote(stage_dir),
        tail = TAIL_BYTES,
        max_total = MAX_TOTAL,
        max_files = MAX_FILES,
        rules_q = ps_quote(&rules_json),
        evt_q = ps_quote(&evt_json),
    )
}

fn build_linux_stage_script(
    rules: &[LogPathRule],
    spec: &LogCollectorSpec,
    stage_dir: &str,
) -> String {
    let rules_json = serde_json::to_string(rules).unwrap_or_else(|_| "[]".to_owned());
    let jd = spec.native.as_ref().and_then(|n| n.journald.as_ref());
    let jd_json = serde_json::to_string(&jd).unwrap_or_else(|_| "null".to_owned());

    let header = format!(
        r#"set -u
STAGE={stage}
umask 077
mkdir -p "$STAGE"
chmod 0700 "$STAGE"
RULES_JSON={rules_q}
JD_JSON={jd_q}
TAIL_BYTES={tail}
MAX_TOTAL={max_total}
MAX_FILES={max_files}

# Linux Layer 1 uses `find -xdev` (never crosses filesystems) + symlink-escape checks.
export STAGE RULES_JSON JD_JSON TAIL_BYTES MAX_TOTAL MAX_FILES
"#,
        stage = sh_quote(stage_dir),
        rules_q = sh_quote(&rules_json),
        jd_q = sh_quote(&jd_json),
        tail = TAIL_BYTES,
        max_total = MAX_TOTAL,
        max_files = MAX_FILES,
    );
    let body = r#"if command -v python3 >/dev/null 2>&1; then
python3 - <<'PY'
import fnmatch, json, os, re, subprocess

stage = os.environ["STAGE"]
rules = json.loads(os.environ["RULES_JSON"])
jd = json.loads(os.environ["JD_JSON"])
tail_bytes = int(os.environ["TAIL_BYTES"])
max_total = int(os.environ["MAX_TOTAL"])
max_files = int(os.environ["MAX_FILES"])

candidates = []
seen = set()

for rule in rules:
    root = rule.get("root") or ""
    if not root or not os.path.isdir(root) or os.path.islink(root):
        continue
    root_real = os.path.realpath(root)
    exts = [e.lower() for e in (rule.get("extensions") or [])]
    include_rot = bool(rule.get("include_rotated", False))
    max_depth = rule.get("max_depth")
    pat = re.compile(rule["path_regex"]) if rule.get("path_regex") else None

    cmd = ["find", root_real, "-xdev"]
    if max_depth is not None:
        cmd += ["-maxdepth", str(max_depth)]
    cmd += ["-type", "f", "-print0"]
    proc = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, check=False)
    for raw in proc.stdout.split(b"\0"):
        if not raw:
            continue
        p = raw.decode("utf-8", errors="surrogateescape")
        if os.path.islink(p):
            continue
        real = os.path.realpath(p)
        if not (real == root_real or real.startswith(root_real + os.sep)):
            continue
        if pat and not pat.search(real):
            continue
        if exts:
            base = os.path.basename(real).lower()
            ok = any(base.endswith(e) or (include_rot and (e + ".") in base) for e in exts)
            if not ok:
                continue
        if real in seen:
            continue
        try:
            st = os.stat(real)
        except OSError:
            continue
        seen.add(real)
        candidates.append((st.st_mtime, st.st_size, real))

candidates.sort(key=lambda x: x[0], reverse=True)
candidates = candidates[:max_files]

staged = []
total = 0
for idx, (_, size, path) in enumerate(candidates, 1):
    if total >= max_total:
        staged.append({"staged": "", "source": path, "size": size, "copied": 0, "truncated": False, "error": "total cap reached"})
        continue
    dst = os.path.join(stage, f"f-{idx:04d}.bin")
    try:
        take = min(size, tail_bytes, max_total - total)
        trunc = take < size
        with open(path, "rb") as src, open(dst, "wb") as out:
            if trunc:
                src.seek(size - take)
            rem = take
            while rem > 0:
                chunk = src.read(min(65536, rem))
                if not chunk:
                    break
                out.write(chunk)
                rem -= len(chunk)
        copied = take - rem
        total += copied
        staged.append({"staged": dst, "source": path, "size": size, "copied": copied, "truncated": trunc, "error": None})
    except OSError as exc:
        staged.append({"staged": "", "source": path, "size": size, "copied": 0, "truncated": False, "error": str(exc)})

if jd and jd.get("unit_patterns"):
    patterns = [p.lower() for p in jd["unit_patterns"]]
    max_lines = int(jd.get("max_lines_per_unit") or 50000)
    units = set()
    for subcmd in (
        ["systemctl", "list-units", "--type=service", "--all", "--no-legend", "--plain"],
        ["systemctl", "list-unit-files", "--type=service", "--no-legend"],
    ):
        r = subprocess.run(subcmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, check=False)
        for line in r.stdout.splitlines():
            parts = line.split()
            if not parts:
                continue
            u = parts[0]
            if any(fnmatch.fnmatch(u.lower(), pat) for pat in patterns):
                units.add(u)
    for u in sorted(units):
        if total >= max_total:
            break
        dst = os.path.join(stage, f"journal-{u}.txt")
        r = subprocess.run(
            ["journalctl", "-u", u, "--no-pager", "-o", "short-iso", "-n", str(max_lines)],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            check=False,
        )
        data = r.stdout
        if len(data) > tail_bytes:
            data = data[-tail_bytes:]
        if data:
            with open(dst, "wb") as fh:
                fh.write(data)
            total += len(data)
            staged.append({"staged": dst, "source": f"journal/{u}.txt", "size": len(data), "copied": len(data), "truncated": False, "error": None})

print(json.dumps(staged))
PY
else
    printf '[]\n'
fi
"#;
    format!("{header}{body}")
}

fn build_macos_stage_script(
    rules: &[LogPathRule],
    spec: &LogCollectorSpec,
    stage_dir: &str,
) -> String {
    let rules_json = serde_json::to_string(rules).unwrap_or_else(|_| "[]".to_owned());
    let unified = spec
        .native
        .as_ref()
        .and_then(|n| n.macos_unified_log.as_ref());
    let unified_json = serde_json::to_string(&unified).unwrap_or_else(|_| "null".to_owned());

    // macOS Layer 1 uses BSD-safe `stat -f '%m\t%z\t%N'` (never GNU `find -printf`) and
    // `find -xdev`, plus Layer 2 `/usr/bin/log show --predicate ... --last ...`.
    format!(
        r#"set -u
STAGE={stage}
umask 077
mkdir -p "$STAGE"
chmod 0700 "$STAGE"
RULES_JSON={rules_q}
UNIFIED_JSON={unified_q}
TAIL_BYTES={tail}
MAX_TOTAL={max_total}
MAX_FILES={max_files}

# Verify BSD stat metadata format helper for macOS file enumeration.
bsd_stat_file() {{
    stat -f '%m	%z	%N' "$1" 2>/dev/null || true
}}

export STAGE RULES_JSON UNIFIED_JSON TAIL_BYTES MAX_TOTAL MAX_FILES
/usr/bin/osascript -l JavaScript <<'JXA'
ObjC.import('Foundation');
const app = Application.currentApplication();
app.includeStandardAdditions = true;
const env = $.NSProcessInfo.processInfo.environment;
const get = (k) => {{ const v = env.objectForKey(k); return v ? ObjC.unwrap(v) : ''; }};
const stage = get('STAGE');
const rules = JSON.parse(get('RULES_JSON'));
const unified = JSON.parse(get('UNIFIED_JSON'));
const tailBytes = parseInt(get('TAIL_BYTES'), 10);
const maxTotal = parseInt(get('MAX_TOTAL'), 10);
const maxFiles = parseInt(get('MAX_FILES'), 10);
const fm = $.NSFileManager.defaultManager;

const shQuote = (s) => "'" + String(s).replace(/'/g, "'\\''") + "'";
const candidates = [];
const seen = new Set();

for (const rule of rules) {{
    const root = rule.root || '';
    if (!root) continue;
    let isDir = Ref();
    if (!fm.fileExistsAtPathIsDirectory(root, isDir) || !isDir[0]) continue;
    const rootReal = ObjC.unwrap($(root).stringByResolvingSymlinksInPath);
    const depthFlag = rule.max_depth ? ` -maxdepth ${{parseInt(rule.max_depth, 10)}}` : '';
    let listed = '';
    try {{
        listed = app.doShellScript(`find ${{shQuote(rootReal)}} -xdev${{depthFlag}} -type f -exec stat -f '%m\\t%z\\t%N' {{}} + 2>/dev/null || true`);
    }} catch (e) {{ continue; }}
    const exts = (rule.extensions || []).map(x => x.toLowerCase());
    const incRot = !!rule.include_rotated;
    const rx = rule.path_regex ? new RegExp(rule.path_regex.replace(/^\(\?i\)/, ''), rule.path_regex.startsWith('(?i)') ? 'i' : '') : null;

    for (const line of listed.split('\r').join('\n').split('\n')) {{
        if (!line) continue;
        const t1 = line.indexOf('\t');
        const t2 = line.indexOf('\t', t1 + 1);
        if (t1 < 0 || t2 < 0) continue;
        const mtime = parseInt(line.slice(0, t1), 10) || 0;
        const size = parseInt(line.slice(t1 + 1, t2), 10) || 0;
        const p = line.slice(t2 + 1);
        const real = ObjC.unwrap($(p).stringByResolvingSymlinksInPath);
        if (!(real === rootReal || real.startsWith(rootReal + '/'))) continue;
        if (rx && !rx.test(real)) continue;
        if (exts.length > 0) {{
            const base = real.split('/').pop().toLowerCase();
            if (!exts.some(e => base.endsWith(e) || (incRot && base.includes(e + '.')))) continue;
        }}
        if (seen.has(real)) continue;
        seen.add(real);
        candidates.push({{ mtime, size, path: real }});
    }}
}}

candidates.sort((a, b) => b.mtime - a.mtime);
const picked = candidates.slice(0, maxFiles);
const staged = [];
let total = 0;

for (let i = 0; i < picked.length; i++) {{
    const c = picked[i];
    if (total >= maxTotal) {{
        staged.push({{ staged: '', source: c.path, size: c.size, copied: 0, truncated: false, error: 'total cap reached' }});
        continue;
    }}
    const take = Math.min(c.size, tailBytes, maxTotal - total);
    const trunc = take < c.size;
    const dst = `${{stage}}/f-${{String(i + 1).padStart(4, '0')}}.bin`;
    try {{
        if (trunc) {{
            app.doShellScript(`tail -c ${{take}} ${{shQuote(c.path)}} > ${{shQuote(dst)}}`);
        }} else {{
            app.doShellScript(`cp ${{shQuote(c.path)}} ${{shQuote(dst)}}`);
        }}
        total += take;
        staged.push({{ staged: dst, source: c.path, size: c.size, copied: take, truncated: trunc, error: null }});
    }} catch (e) {{
        staged.push({{ staged: '', source: c.path, size: c.size, copied: 0, truncated: false, error: String(e) }});
    }}
}}

if (unified && unified.predicate) {{
    const outFile = unified.output_file || 'Unified Log/unified.log';
    const lastWin = unified.last || '24h';
    const cap = Math.min(parseInt(unified.max_bytes || tailBytes, 10), maxTotal - total);
    const dst = `${{stage}}/unified.log`;
    if (cap > 0) {{
        try {{
            app.doShellScript(`/usr/bin/log show --predicate ${{shQuote(unified.predicate)}} --last ${{shQuote(lastWin)}} 2>/dev/null | head -c ${{cap}} > ${{shQuote(dst)}} || true`);
            const attrs = fm.attributesOfItemAtPathError(dst, null);
            const sz = attrs ? Number(ObjC.unwrap(attrs.objectForKey('NSFileSize'))) : 0;
            if (sz > 0) {{
                total += sz;
                staged.push({{ staged: dst, source: outFile, size: sz, copied: sz, truncated: sz >= cap, error: null }});
            }}
        }} catch (e) {{}}
    }}
}}

JSON.stringify(staged);
JXA
"#,
        stage = sh_quote(stage_dir),
        rules_q = sh_quote(&rules_json),
        unified_q = sh_quote(&unified_json),
        tail = TAIL_BYTES,
        max_total = MAX_TOTAL,
        max_files = MAX_FILES,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_zip_name_blocks_traversal_and_strips_roots() {
        assert_eq!(
            normalize_zip_name(r"C:\ProgramData\MyApp\agent.log").as_deref(),
            Some("ProgramData/MyApp/agent.log")
        );
        assert_eq!(
            normalize_zip_name("/var/log/app/main.log").as_deref(),
            Some("var/log/app/main.log")
        );
        assert!(normalize_zip_name("../etc/passwd").is_none());
        assert!(normalize_zip_name("a/../../etc/passwd").is_none());
        assert!(normalize_zip_name("a/./b").is_none());
        assert!(normalize_zip_name("bad\0name.log").is_none());
        assert!(normalize_zip_name("/").is_none());
    }

    #[test]
    fn write_scrubbed_zip_redacts_utf8_and_utf16le_and_deduplicates_entries() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = dir.path().join("a.log");
        let f2 = dir.path().join("b.log");
        std::fs::write(&f1, b"utf8 SECRET-1234 line").unwrap();
        let utf16: Vec<u8> = "utf16 SECRET-1234 line"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        std::fs::write(&f2, &utf16).unwrap();

        let zip_path = dir.path().join("out.zip");
        let (size, redactions) = write_scrubbed_zip(
            &zip_path,
            "Manifest with SECRET-1234\n",
            &[
                ("logs/a.log".into(), f1),
                ("logs/a.log".into(), f2),
                ("../escape.txt".into(), dir.path().join("nonexistent")),
            ],
            &["SECRET-1234".into()],
        )
        .unwrap();
        assert!(size > 0);
        assert_eq!(redactions, 3);

        let f = std::fs::File::open(&zip_path).unwrap();
        let mut archive = zip::ZipArchive::new(f).unwrap();
        let names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().unwrap().into_owned())
            .collect();
        assert_eq!(names, vec!["MANIFEST.txt", "logs/a.log", "logs/a.log.2"]);
        let mut m = String::new();
        std::io::Read::read_to_string(&mut archive.by_name("MANIFEST.txt").unwrap(), &mut m)
            .unwrap();
        assert!(!m.contains("SECRET-1234"));
        assert!(m.contains("<redacted>"));
    }
}
