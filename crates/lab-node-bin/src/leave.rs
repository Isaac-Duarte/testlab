//! `lab-node leave`: deregister best-effort, uninstall OS service, and remove node config and
//! token files WITHOUT touching any VMs or `data_dir`.

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use anyhow::Context;

use crate::config::WorkerConfig;
use crate::http::build_control_client;
use crate::service;

const LEAVE_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Remove service registration and local worker config/token files while leaving VMs untouched.
pub async fn run_leave(
    config_path: &Path,
    no_service: bool,
    dry_run: bool,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    run_leave_with_overrides(config_path, None, false, no_service, dry_run, out).await
}

/// Remove service registration and local worker config/token files with optional CLI `--ca-cert`
/// / `--insecure-http` overrides.
pub async fn run_leave_with_overrides(
    config_path: &Path,
    ca_cert_override: Option<&Path>,
    insecure_http_override: bool,
    no_service: bool,
    dry_run: bool,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let mut loaded = WorkerConfig::load_optional_unvalidated(config_path)?.map(|mut cfg| {
        if let Some(ca) = ca_cert_override {
            cfg.ca_cert = Some(ca.to_path_buf());
        }
        if insecure_http_override {
            cfg.insecure_http = true;
        }
        cfg
    });

    if let Some(cfg) = &mut loaded
        && !dry_run
        && cfg.validate().is_ok()
        && let (Ok(base), Ok(token), Ok(client)) = (
            cfg.http_base_url(),
            cfg.load_token(),
            build_control_client(cfg.ca_cert.as_deref()),
        )
    {
        let leave_url = format!("{base}/api/node/leave");
        let mut req = client
            .post(&leave_url)
            .timeout(LEAVE_REQUEST_TIMEOUT)
            .bearer_auth(token.as_str());
        if let Ok(Some((cid, csec))) = cfg.load_cf_service_token() {
            req = req
                .header("CF-Access-Client-Id", cid)
                .header("CF-Access-Client-Secret", csec.as_str());
        }
        match req.send().await {
            Ok(resp) if resp.status().is_success() => {
                writeln!(
                    out,
                    "Notified controller of node departure ({})",
                    cfg.node_id
                )?;
            }
            Ok(resp) => {
                tracing::debug!(status = %resp.status(), "best-effort controller deregister returned non-2xx");
            }
            Err(e) => {
                tracing::debug!(error = %e, "best-effort controller deregister skipped (offline)");
            }
        }
    }

    if !no_service {
        service::uninstall_service(dry_run, out).await?;
    }

    if let Some(cfg) = &loaded {
        if dry_run {
            writeln!(
                out,
                "# Would remove token file {}",
                cfg.token_file.display()
            )?;
        } else if std::fs::symlink_metadata(&cfg.token_file).is_ok() {
            std::fs::remove_file(&cfg.token_file)
                .with_context(|| format!("failed to remove {}", cfg.token_file.display()))?;
            writeln!(out, "Removed token file {}", cfg.token_file.display())?;
        }
    }

    if dry_run {
        writeln!(out, "# Would remove config file {}", config_path.display())?;
    } else if std::fs::symlink_metadata(config_path).is_ok() {
        std::fs::remove_file(config_path)
            .with_context(|| format!("failed to remove {}", config_path.display()))?;
        writeln!(out, "Removed config file {}", config_path.display())?;
    }

    writeln!(
        out,
        "Left Testlab controller. Existing VMs and data directory were not modified."
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::write_secret_file_0600;

    #[tokio::test]
    async fn leave_removes_config_and_token_but_preserves_vm_data_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let tok_path = tmp.path().join("node.token");
        let data_dir = tmp.path().join("data");
        let vm_disk = data_dir.join("machines/tl-vm1/disk0.qcow2");
        std::fs::create_dir_all(vm_disk.parent().unwrap()).unwrap();
        std::fs::write(&vm_disk, b"precious-vm-data").unwrap();

        write_secret_file_0600(&tok_path, "labnode_12345678_secret").unwrap();
        let cfg = WorkerConfig {
            server_url: "http://127.0.0.1:9".into(),
            node_id: "kvm-leave".into(),
            node_name: "KVM Leave".into(),
            token_file: tok_path.clone(),
            data_dir: data_dir.clone(),
            ..WorkerConfig::default()
        };
        cfg.save(&cfg_path).unwrap();

        let mut out = Vec::new();
        run_leave(&cfg_path, true, false, &mut out).await.unwrap();

        assert!(!cfg_path.exists(), "config must be removed");
        assert!(!tok_path.exists(), "token file must be removed");
        assert_eq!(
            std::fs::read(&vm_disk).unwrap(),
            b"precious-vm-data",
            "VM disk data must never be touched by leave"
        );
    }

    #[tokio::test]
    async fn leave_surfaces_malformed_config_instead_of_orphaning_token() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let tok_path = tmp.path().join("node.token");
        write_secret_file_0600(&tok_path, "labnode_12345678_secret").unwrap();
        std::fs::write(&cfg_path, "server_url = [broken toml").unwrap();

        let mut out = Vec::new();
        let err = run_leave(&cfg_path, true, false, &mut out)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("invalid TOML"),
            "expected TOML error, got: {err:#}"
        );
        // Neither file was deleted on parse failure.
        assert!(cfg_path.exists());
        assert!(tok_path.exists());
    }
}
