//! `lab-node status`: display local node configuration, OS service state, and live controller
//! connectivity status.

use std::io::Write;
use std::path::Path;

use crate::config::WorkerConfig;
use crate::http::build_control_client;
use crate::service;

/// Render local configuration, OS service status, and live controller connectivity probe.
pub async fn run_status(config_path: &Path, out: &mut dyn Write) -> anyhow::Result<i32> {
    writeln!(out, "lab-node v{}", env!("CARGO_PKG_VERSION"))?;
    writeln!(
        out,
        "  platform:  {}/{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    )?;
    let svc_state = service::query_service_state().await;
    writeln!(out, "  service:   {svc_state}")?;

    if !config_path.exists() {
        writeln!(
            out,
            "  config:    not found ({}) — run `lab-node join <server_url>`",
            config_path.display()
        )?;
        return Ok(1);
    }

    let cfg = WorkerConfig::load(config_path)?;
    writeln!(out, "  config:    {}", config_path.display())?;
    writeln!(out, "  node_id:   {} ({})", cfg.node_id, cfg.node_name)?;
    writeln!(out, "  server:    {}", cfg.server_url)?;
    writeln!(out, "  data_dir:  {}", cfg.data_dir.display())?;
    if let Some(local) = &cfg.local_artifact_dir {
        writeln!(out, "  local_art: {}", local.display())?;
    }
    match cfg.load_token() {
        Ok(_) => writeln!(out, "  token:     present ({})", cfg.token_file.display())?,
        Err(e) => writeln!(out, "  token:     MISSING ({e})")?,
    }

    let http_base = cfg.http_base_url()?;
    let client = build_control_client(cfg.ca_cert.as_deref())?;
    let health_url = format!("{http_base}/api/health");
    match client.get(&health_url).send().await {
        Ok(resp) if resp.status().is_success() => {
            writeln!(out, "  controller: reachable (HTTP {})", resp.status())?;
            Ok(0)
        }
        Ok(resp) => {
            writeln!(
                out,
                "  controller: unexpected response (HTTP {}) from {health_url}",
                resp.status()
            )?;
            Ok(1)
        }
        Err(e) => {
            writeln!(out, "  controller: unreachable ({e})")?;
            Ok(1)
        }
    }
}
