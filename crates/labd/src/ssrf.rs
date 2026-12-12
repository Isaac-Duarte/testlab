//! Outbound download URL validation and SSRF defense.
//!
//! Re-exports the shared [`SafeDnsResolver`] and URL/IP validators from [`lab_ssrf`] so
//! both `labd` user downloads and `lab-node` object transfers enforce identical SSRF protection
//! with zero duplication.

use std::time::Duration;

use lab_core::LabResult;
pub use lab_ssrf::{
    SafeDnsResolver, is_forbidden_hostname, is_forbidden_ip, validate_storage_origin,
    validate_url_syntax,
};

/// Build an outbound `reqwest::Client` hardened with HTTPS-only redirect validation and
/// SSRF-blocking DNS resolution (unless `allow_private` is set in tests).
pub fn build_download_client(
    allow_private: bool,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> LabResult<reqwest::Client> {
    #[cfg(feature = "test-support")]
    if !allow_private && std::env::var_os("TESTLAB_E2E_BLOCK_OUTBOUND").is_some() {
        return build_offline_download_client(connect_timeout, read_timeout);
    }
    lab_ssrf::build_download_client_with_user_agent(
        concat!("testlab-labd/", env!("CARGO_PKG_VERSION")),
        allow_private,
        connect_timeout,
        read_timeout,
    )
}

/// Fail-closed DNS resolver used by `labd-e2e` when `TESTLAB_E2E_BLOCK_OUTBOUND` is set so
/// outbound downloads fail immediately even though production download clients call `.no_proxy()`.
#[cfg(feature = "test-support")]
struct OfflineResolver;

#[cfg(feature = "test-support")]
impl reqwest::dns::Resolve for OfflineResolver {
    fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async {
            Err(Box::new(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                "outbound network disabled in E2E fake mode",
            )) as Box<dyn std::error::Error + Send + Sync>)
        })
    }
}

#[cfg(feature = "test-support")]
fn build_offline_download_client(
    connect_timeout: Duration,
    read_timeout: Duration,
) -> LabResult<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("testlab-labd/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(connect_timeout)
        .read_timeout(read_timeout)
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(std::sync::Arc::new(OfflineResolver))
        .no_proxy()
        .build()
        .map_err(|e| lab_core::LabError::backend(format!("can't set up downloads: {e}"), None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::dns::{Name, Resolve as _};
    use std::net::IpAddr;

    #[test]
    fn reexported_validators_enforce_ssrf_rules() {
        assert!(is_forbidden_ip(
            "169.254.169.254".parse::<IpAddr>().unwrap()
        ));
        assert!(!is_forbidden_ip("1.1.1.1".parse::<IpAddr>().unwrap()));
        assert!(validate_url_syntax("https://127.0.0.1/a.msi", false).is_err());
        assert!(validate_url_syntax("https://downloads.example.com/a.msi", false).is_ok());
        assert!(
            build_download_client(false, Duration::from_secs(5), Duration::from_secs(10)).is_ok()
        );
    }

    #[tokio::test]
    async fn reexported_safe_dns_resolver_blocks_internal_targets() {
        let resolver = SafeDnsResolver;
        for host in ["localhost", "127.0.0.1", "169.254.169.254", "::1"] {
            let name = host.parse::<Name>().unwrap();
            assert!(resolver.resolve(name).await.is_err(), "{host} must fail");
        }
    }

    #[cfg(feature = "test-support")]
    #[tokio::test]
    async fn e2e_offline_download_client_fails_closed_without_network() {
        let client = build_offline_download_client(Duration::from_secs(2), Duration::from_secs(2))
            .expect("offline client builds");
        let err = client
            .get("https://downloads.example.com/test.iso")
            .send()
            .await
            .expect_err("offline client must fail closed");
        assert!(err.is_connect(), "expected connect error, got: {err}");
    }
}
