//! Outbound download URL validation and SSRF defense.
//!
//! Re-exports the shared [`SafeDnsResolver`] and URL/IP validators from [`lab_node::ssrf`] so
//! both `labd` user downloads and `lab-node` object transfers enforce identical SSRF protection
//! with zero duplication.

use std::time::Duration;

use lab_core::LabResult;
pub use lab_node::ssrf::{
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
    lab_node::ssrf::build_download_client_with_user_agent(
        concat!("testlab-labd/", env!("CARGO_PKG_VERSION")),
        allow_private,
        connect_timeout,
        read_timeout,
    )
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
}
