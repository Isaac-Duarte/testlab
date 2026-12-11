//! Dual-client SSRF boundary for `lab-node` (§8.2):
//!
//! 1. [`build_control_client`]: talks exclusively to `server_url` with `redirect::Policy::none()`
//!    so `Authorization: Bearer labnode_...` and Cloudflare Service Token headers never leak on
//!    `302` redirects. Supports custom `--ca-cert` roots.
//! 2. [`build_object_client`]: sends zero auth headers, uses `redirect::Policy::none()`, enforces
//!    [`lab_node::ssrf::SafeDnsResolver`], and validates every presigned URL against
//!    `Welcome.artifact_storage_origin` (with optional local `--allow-storage-origin` opt-in).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use lab_node::ssrf::{SafeDnsResolver, validate_storage_origin};

const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_USER_AGENT: &str = concat!("lab-node/", env!("CARGO_PKG_VERSION"));

/// Build the controller HTTP client (`redirect::Policy::none()`, optional `--ca-cert`).
pub fn build_control_client(ca_cert: Option<&Path>) -> anyhow::Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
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

/// Build the direct object-storage HTTP client (zero auth headers, `redirect::Policy::none()`,
/// [`SafeDnsResolver`] enabled unless `allow_private_storage_origin` is explicitly set).
pub fn build_object_client(
    ca_cert: Option<&Path>,
    allow_private_storage_origin: bool,
) -> anyhow::Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .user_agent(HTTP_USER_AGENT);

    if !allow_private_storage_origin {
        builder = builder.dns_resolver(Arc::new(SafeDnsResolver));
    }

    if let Some(path) = ca_cert {
        let pem = std::fs::read(path)
            .with_context(|| format!("failed to read CA certificate {}", path.display()))?;
        for cert in reqwest::Certificate::from_pem_bundle(&pem)
            .with_context(|| format!("failed to parse PEM certificates in {}", path.display()))?
        {
            builder = builder.add_root_certificate(cert);
        }
    }

    builder
        .build()
        .context("failed to build object-storage HTTP client")
}

/// Validate that a presigned object URL matches the pinned `Welcome.artifact_storage_origin`
/// (HTTPS-only by default, or matching explicit `--allow-storage-origin` for LAN MinIO/Garage).
pub fn validate_object_url(
    url: &str,
    welcome_origin: Option<&str>,
    allow_storage_origin: Option<&str>,
) -> anyhow::Result<()> {
    let pinned = welcome_origin.ok_or_else(|| {
        anyhow::anyhow!("refusing object-storage redirect: controller did not advertise Welcome.artifact_storage_origin")
    })?;
    let target_parsed = reqwest::Url::parse(url).context("invalid presigned URL")?;
    if let Some(allowed) = allow_storage_origin {
        let allowed_parsed =
            reqwest::Url::parse(allowed).context("invalid allow_storage_origin")?;
        let pinned_parsed =
            reqwest::Url::parse(pinned).context("invalid Welcome.artifact_storage_origin")?;
        let same_origin = |a: &reqwest::Url, b: &reqwest::Url| {
            a.scheme() == b.scheme()
                && a.host_str() == b.host_str()
                && a.port_or_known_default() == b.port_or_known_default()
        };
        if same_origin(&target_parsed, &allowed_parsed)
            && same_origin(&pinned_parsed, &allowed_parsed)
        {
            return Ok(());
        }
    }
    if target_parsed.scheme() != "https" {
        bail!(
            "refusing non-HTTPS object-storage URL scheme {:?} without explicit --allow-storage-origin",
            target_parsed.scheme()
        );
    }
    validate_storage_origin(&target_parsed, pinned)
        .map_err(|e| anyhow::anyhow!("presigned storage URL rejected: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_object_urls_against_pinned_origin() {
        validate_object_url(
            "https://acct.r2.cloudflarestorage.com/bucket/key?X-Amz-Signature=abc",
            Some("https://acct.r2.cloudflarestorage.com"),
            None,
        )
        .unwrap();

        // Wrong host is rejected.
        assert!(
            validate_object_url(
                "https://evil.example.com/bucket/key",
                Some("https://acct.r2.cloudflarestorage.com"),
                None,
            )
            .is_err()
        );

        // Plaintext HTTP rejected without allow_storage_origin opt-in.
        assert!(
            validate_object_url(
                "http://10.0.0.5:9000/bucket/key",
                Some("http://10.0.0.5:9000"),
                None,
            )
            .is_err()
        );

        // Allowed when both Welcome and local --allow-storage-origin explicitly match.
        validate_object_url(
            "http://10.0.0.5:9000/bucket/key",
            Some("http://10.0.0.5:9000"),
            Some("http://10.0.0.5:9000"),
        )
        .unwrap();
    }
}
