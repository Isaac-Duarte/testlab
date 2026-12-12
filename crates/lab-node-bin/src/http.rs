//! Controller HTTP client helper for `lab-node` CLI management commands (`join`, `status`,
//! `leave`).
//!
//! Direct object-storage HTTP client construction and origin-pinned presigned URL validation live
//! exclusively in [`lab_node_worker::cache::ArtifactHttpClients`] to keep a single canonical
//! dual-client SSRF boundary across the workspace.

use std::path::Path;
use std::time::Duration;

const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Build the controller HTTP client (`redirect::Policy::none()`, explicit connect/request
/// timeouts, optional `--ca-cert`) so `Authorization: Bearer labnode_...` and Cloudflare Access
/// Service Token headers never leak on `302` redirects.
pub fn build_control_client(ca_cert: Option<&Path>) -> anyhow::Result<reqwest::Client> {
    lab_node_worker::build_control_client(ca_cert, Some(HTTP_REQUEST_TIMEOUT))
        .map_err(|e| anyhow::anyhow!("{e}"))
}
