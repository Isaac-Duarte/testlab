//! "Collect logs": the installer's and the agent's logs from a Windows, Linux or macOS
//! machine, as one zip the user downloads (`<data_dir>/agent/logs/<machine>/<job>.zip`,
//! newest only). Linux stages files and `journalctl -u` via [`linux::stage_logs_script`];
//! macOS stages files with BSD `stat` via [`macos::stage_logs_script`].
//!
//! Like `/srv/controlup/scripts/vm-copy.py`, files move through the guest agent in chunks
//! (`Provider::pull_file`: 1 MiB reads). To stay safe with big or busy files, a PowerShell
//! step first copies each one into a staging folder in the guest, opened shared (so files
//! the agent is writing can be read) and only its last [`TAIL_BYTES`] if bigger; the whole
//! collection stops at [`MAX_TOTAL`]. Every file is scrubbed of known secrets (UTF-8 and
//! UTF-16, since MSI logs are UTF-16) before it goes into the zip.

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use lab_core::{LabError, LabResult, Machine, OsFamily, Provider};
use zip::CompressionMethod;
use zip::write::SimpleFileOptions;

use super::jobs::{Scrub, all_secrets, query_status, sh};
use super::linux;
use super::macos;
use super::windows;
use super::{logs_dir, logs_zip, set_logs};
use crate::error::internal;
use crate::images::golden::ps;
use crate::jobs::JobCtx;
use crate::secrets::redact_bytes;
use crate::state::AppState;

/// Per file: keep the last 20 MiB.
pub const TAIL_BYTES: u64 = 20 << 20;
/// Whole collection.
pub const MAX_TOTAL: u64 = 300 << 20;
pub const MAX_FILES: usize = 200;
const STAGE_TIMEOUT: Duration = Duration::from_mins(10);

pub fn steps() -> Vec<String> {
    vec![
        "Finding log files".to_owned(),
        "Copying logs from the machine".to_owned(),
        "Packing the zip".to_owned(),
    ]
}

pub async fn collect(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    m: &Machine,
) -> LabResult<String> {
    let scrub = all_secrets(st, Some(m.id)).await;
    let job = ctx.id();
    let tmp = logs_dir(&st.config.data_dir, m.id).join(format!("{job}.tmp"));
    let r = collect_inner(st, ctx, provider, m, &scrub, &tmp).await;
    let _ = tokio::fs::remove_dir_all(&tmp).await;
    // Best effort: don't leave copies of the logs in the guest.
    let _ = match m.os {
        OsFamily::Linux => {
            sh(
                provider,
                &m.backend_ref,
                &linux::cleanup_stage_script(),
                &[],
                Duration::from_secs(60),
            )
            .await
        }
        OsFamily::MacOs => {
            sh(
                provider,
                &m.backend_ref,
                &macos::cleanup_stage_script(),
                &[],
                Duration::from_secs(60),
            )
            .await
        }
        OsFamily::Windows => {
            ps(
                provider,
                &m.backend_ref,
                &windows::cleanup_stage_script(),
                Duration::from_secs(60),
            )
            .await
        }
    };
    r.map_err(|e| scrub.err(e))
}

async fn collect_inner(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    m: &Machine,
    scrub: &Scrub,
    tmp: &std::path::Path,
) -> LabResult<String> {
    ctx.step(0, None).await?;
    let status = query_status(provider, m, scrub).await.ok();
    let files = match m.os {
        OsFamily::Linux => {
            let out = sh(
                provider,
                &m.backend_ref,
                &linux::stage_logs_script(TAIL_BYTES, MAX_FILES, MAX_TOTAL),
                &[],
                STAGE_TIMEOUT,
            )
            .await?;
            linux::parse_staged(&out.stdout)
        }
        OsFamily::MacOs => {
            let out = sh(
                provider,
                &m.backend_ref,
                &macos::stage_logs_script(TAIL_BYTES, MAX_FILES, MAX_TOTAL),
                &[],
                STAGE_TIMEOUT,
            )
            .await?;
            macos::parse_staged(&out.stdout)
        }
        OsFamily::Windows => {
            let out = ps(
                provider,
                &m.backend_ref,
                &windows::stage_logs_script(TAIL_BYTES, MAX_FILES, MAX_TOTAL),
                STAGE_TIMEOUT,
            )
            .await?;
            windows::parse_staged(&out.stdout)
        }
    };
    let files = files.ok_or_else(|| {
        LabError::backend(
            format!("Couldn't list the log files in {}", m.name),
            Some("Check the machine has finished starting, then try again."),
        )
    })?;
    let ok: Vec<_> = files.iter().filter(|f| f.error.is_none()).collect();
    ctx.log(format!(
        "Found {} log file(s), {:.1} MB to copy",
        ok.len(),
        ok.iter().map(|f| f.copied).sum::<u64>() as f64 / 1e6
    ))
    .await?;

    ctx.step(1, None).await?;
    tokio::fs::create_dir_all(tmp).await.map_err(internal)?;
    let mut pulled = Vec::new();
    let mut manifest = String::from(
        "Testlab agent log collection\n\
         Known secrets (tenant, registration code, guest password) are replaced by <redacted>.\n\
         Big files hold only their last 20 MiB.\n\n",
    );
    let _ = std::fmt::Write::write_fmt(
        &mut manifest,
        format_args!("Machine: {} ({})\n", m.name, m.backend_ref),
    );
    let _ = std::fmt::Write::write_fmt(
        &mut manifest,
        format_args!("Collected: {}\n\n", crate::db::fmt_ts(crate::db::now())),
    );
    for (n, f) in files.iter().enumerate() {
        let source = scrub.text(&f.source);
        if let Some(e) = &f.error {
            let _ = std::fmt::Write::write_fmt(
                &mut manifest,
                format_args!("SKIPPED {source}: {}\n", scrub.text(e)),
            );
            continue;
        }
        if ctx.cancellation().is_cancelled() {
            break;
        }
        let local = tmp.join(format!("{n:04}.bin"));
        match provider.pull_file(&m.backend_ref, &f.staged, &local).await {
            Ok(bytes) => {
                let _ = std::fmt::Write::write_fmt(
                    &mut manifest,
                    format_args!(
                        "{source}  ({} bytes{})\n",
                        f.size,
                        if f.truncated {
                            format!(", last {bytes} kept")
                        } else {
                            String::new()
                        }
                    ),
                );
                pulled.push((windows::zip_name(&source), local));
            }
            Err(e) => {
                let e = scrub.text(&e.to_string());
                ctx.log(format!("Couldn't copy {source}: {e}")).await?;
                let _ = std::fmt::Write::write_fmt(
                    &mut manifest,
                    format_args!("FAILED {source}: {e}\n"),
                );
            }
        }
    }
    if let Some(s) = &status {
        let _ = std::fmt::Write::write_fmt(
            &mut manifest,
            format_args!(
                "\nAgent: {} {}\n{}: {}\nServices: {}\n",
                s.product.as_deref().unwrap_or("not installed"),
                s.version.as_deref().unwrap_or(""),
                if matches!(m.os, OsFamily::Linux | OsFamily::MacOs) {
                    "Package"
                } else {
                    "Product code"
                },
                s.product_code.as_deref().unwrap_or("-"),
                s.service_line().unwrap_or_else(|| "none".into()),
            ),
        );
    }

    ctx.step(2, None).await?;
    let zip_path = logs_zip(&st.config.data_dir, m.id, ctx.id());
    let secrets: Vec<String> = scrub.values().into_iter().map(str::to_owned).collect();
    let part = zip_path.with_extension("zip.part");
    let part2 = part.clone();
    let (size, redactions) =
        tokio::task::spawn_blocking(move || write_zip(&part2, &manifest, &pulled, &secrets))
            .await
            .map_err(internal)??;
    tokio::fs::rename(&part, &zip_path)
        .await
        .map_err(internal)?;
    if redactions > 0 {
        ctx.log(format!(
            "Replaced {redactions} secret value(s) in the logs with <redacted>"
        ))
        .await?;
    }
    if let Some(old) = set_logs(&st.db, m.id, ctx.id(), size).await?
        && old != ctx.id()
    {
        let _ = tokio::fs::remove_file(logs_zip(&st.config.data_dir, m.id, old)).await;
    }
    crate::services::machines::emit_machine(st, m.id).await?;
    Ok(format!(
        "Collected {} file(s) into a {:.1} MB zip",
        files.iter().filter(|f| f.error.is_none()).count(),
        size as f64 / 1e6
    ))
}

/// Write the zip (MANIFEST.txt first); returns (zip size, secrets replaced).
fn write_zip(
    path: &std::path::Path,
    manifest: &str,
    files: &[(String, std::path::PathBuf)],
    secrets: &[String],
) -> LabResult<(u64, usize)> {
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let f = std::fs::File::create(path).map_err(internal)?;
    let mut z = zip::ZipWriter::new(f);
    let opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .large_file(true);
    let mut redactions = 0;
    let mut names = std::collections::HashSet::new();
    let mut manifest = manifest.as_bytes().to_vec();
    redactions += redact_bytes(&mut manifest, &refs);
    z.start_file("MANIFEST.txt", opts).map_err(internal)?;
    z.write_all(&manifest).map_err(internal)?;
    for (name, local) in files {
        let mut data = std::fs::read(local).map_err(internal)?;
        redactions += redact_bytes(&mut data, &refs);
        let mut entry = name.clone();
        let mut k = 1;
        while !names.insert(entry.clone()) {
            k += 1;
            entry = format!("{name}.{k}");
        }
        z.start_file(entry, opts).map_err(internal)?;
        z.write_all(&data).map_err(internal)?;
    }
    let f = z.finish().map_err(internal)?;
    let size = f.metadata().map_err(internal)?.len();
    Ok((size, redactions))
}
