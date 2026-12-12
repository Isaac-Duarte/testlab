//! Controller HTTP client helper for `lab-node` CLI management commands (`join`, `status`,
//! `leave`).
//!
//! Direct object-storage HTTP client construction and origin-pinned presigned URL validation live
//! exclusively in [`lab_node::cache::ArtifactHttpClients`] to keep a single canonical
//! dual-client SSRF boundary across the workspace.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, bail};

const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const HTTP_USER_AGENT: &str = concat!("lab-node/", env!("CARGO_PKG_VERSION"));

/// Build the controller HTTP client (`redirect::Policy::none()`, explicit connect/request
/// timeouts, optional `--ca-cert`) so `Authorization: Bearer labnode_...` and Cloudflare Access
/// Service Token headers never leak on `302` redirects.
pub fn build_control_client(ca_cert: Option<&Path>) -> anyhow::Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .timeout(HTTP_REQUEST_TIMEOUT)
        .user_agent(HTTP_USER_AGENT);

    if let Some(path) = ca_cert {
        let pem = std::fs::read(path)
            .with_context(|| format!("failed to read CA certificate {}", path.display()))?;
        let certs = reqwest::Certificate::from_pem_bundle(&pem)
            .with_context(|| format!("failed to parse PEM certificates in {}", path.display()))?;
        if certs.is_empty() {
            bail!("no certificates found in {}", path.display());
        }
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }

    builder
        .build()
        .context("failed to build controller HTTP client")
}
