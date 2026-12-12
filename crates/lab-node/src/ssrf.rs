//! Outbound download URL validation and SSRF defense shared between `labd` and `lab-node`.
//!
//! Enforces HTTPS-only external downloads and blocks loopback, RFC1918 private, link-local
//! (cloud metadata), ULA, CGNAT, multicast, broadcast, unspecified, and IPv4-mapped IPv6 targets
//! on both initial URLs and redirect hops, using [`SafeDnsResolver`] so DNS lookups cannot rebind
//! to internal addresses.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use lab_core::{LabError, LabResult};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};

/// Maximum HTTP redirects followed for outbound downloads.
const MAX_REDIRECTS: usize = 10;

/// Returns `true` if `ip` must never be contacted by outbound download clients.
pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_ipv4(v4),
        IpAddr::V6(v6) => is_forbidden_ipv6(v6),
    }
}

/// Returns `true` if `ip` must never be dialed as a guest VM network console address.
///
/// Unlike [`is_forbidden_ip`], RFC1918 private addresses (e.g. `192.168.122.x`, `10.0.2.x`,
/// `172.16.x.x`) and normal ULA IPv6 guest addresses are permitted because VM guest NICs live on
/// private hypervisor networks. Loopback, unspecified, `0.0.0.0/8`, link-local / cloud metadata
/// (`169.254.0.0/16`, `fe80::/10`, `fd00:ec2::254`), multicast, broadcast, reserved (`240.0.0.0/4`),
/// and IPv4-mapped (`::ffff:a.b.c.d`) or legacy IPv4-compatible (`::a.b.c.d`) encodings of any
/// disallowed IPv4 address are all rejected.
pub fn is_disallowed_guest_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_disallowed_guest_ipv4(v4),
        IpAddr::V6(v6) => is_disallowed_guest_ipv6(v6),
    }
}

fn is_disallowed_guest_ipv4(ip: Ipv4Addr) -> bool {
    let [a, _, _, _] = ip.octets();
    ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        // 0.0.0.0/8 ("this host on this network")
        || a == 0
        // 240.0.0.0/4 (reserved / future use)
        || a >= 240
}

fn is_disallowed_guest_ipv6(ip: Ipv6Addr) -> bool {
    // AWS IPv6 EC2 instance metadata service (IMDS).
    const AWS_IMDS_V6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);
    // Unwrap IPv4-mapped (::ffff:a.b.c.d) and legacy IPv4-compatible (::a.b.c.d) addresses so a
    // compromised guest cannot bypass IPv4 loopback/metadata/unspecified checks.
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_disallowed_guest_ipv4(v4);
    }
    #[allow(deprecated)]
    if let Some(v4) = ip.to_ipv4() {
        return is_disallowed_guest_ipv4(v4);
    }
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_unicast_link_local()
        || ip.is_multicast()
        || ip == AWS_IMDS_V6
}

fn is_forbidden_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        // 0.0.0.0/8 ("this host on this network")
        || a == 0
        // 100.64.0.0/10 (Carrier-Grade NAT / Tailscale / shared address space)
        || (a == 100 && (b & 0b1100_0000) == 64)
        // 198.18.0.0/15 (network benchmark testing)
        || (a == 198 && (b & 0xfe) == 18)
        // 240.0.0.0/4 (reserved / future use)
        || a >= 240
}

fn is_forbidden_ipv6(ip: Ipv6Addr) -> bool {
    // Reject IPv4-mapped (::ffff:a.b.c.d) and legacy IPv4-compatible (::a.b.c.d) addresses
    // whenever the embedded IPv4 address is forbidden.
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_forbidden_ipv4(v4);
    }
    #[allow(deprecated)]
    if let Some(v4) = ip.to_ipv4() {
        return is_forbidden_ipv4(v4);
    }
    let segs = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_unique_local()
        || ip.is_unicast_link_local()
        // 2001:db8::/32 (documentation)
        || (segs[0] == 0x2001 && segs[1] == 0x0db8)
        // fec0::/10 (deprecated site-local)
        || (segs[0] & 0xffc0) == 0xfec0
}

/// Returns `true` if `host` refers to a reserved local/internal DNS name.
pub fn is_forbidden_hostname(host: &str) -> bool {
    let h = host.trim_end_matches('.');
    h.eq_ignore_ascii_case("localhost")
        || h.rsplit('.').next().is_some_and(|tld| {
            tld.eq_ignore_ascii_case("localhost")
                || tld.eq_ignore_ascii_case("local")
                || tld.eq_ignore_ascii_case("internal")
        })
}

/// Validate a download URL's scheme, host, credentials, and literal IP address (if any).
///
/// In production (`allow_private == false`), only `https://` URLs targeting public hosts/IPs are
/// permitted. `allow_private == true` is only reachable in unit/integration tests for local mock
/// HTTP fixtures.
pub fn validate_url_syntax(raw: &str, allow_private: bool) -> LabResult<reqwest::Url> {
    let trimmed = raw.trim();
    let url = reqwest::Url::parse(trimmed).map_err(|_| {
        LabError::invalid(
            "Download address is not a valid URL",
            Some("Provide an https:// URL."),
        )
    })?;

    let scheme_ok = if allow_private {
        matches!(url.scheme(), "https" | "http")
    } else {
        url.scheme() == "https"
    };
    if !scheme_ok {
        return Err(LabError::invalid(
            format!("Download URL must use https:// (got {}://)", url.scheme()),
            Some("Use an https:// URL."),
        ));
    }

    if !url.username().is_empty() || url.password().is_some() {
        return Err(LabError::invalid(
            "Download URL must not contain embedded credentials",
            None,
        ));
    }

    let Some(host) = url.host_str().filter(|h| !h.is_empty()) else {
        return Err(LabError::invalid(
            "Download URL is missing a host",
            Some("Provide a full https:// URL."),
        ));
    };

    if !allow_private {
        if is_forbidden_hostname(host) {
            return Err(LabError::invalid(
                format!("Download host '{host}' is not allowed"),
                Some("Downloads may only target public HTTPS hosts."),
            ));
        }
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = bare.parse::<IpAddr>()
            && is_forbidden_ip(ip)
        {
            return Err(LabError::invalid(
                format!("Download target IP '{ip}' is not allowed"),
                Some("Downloads may not target loopback, private, or link-local addresses."),
            ));
        }
    }

    Ok(url)
}

/// Validate that a presigned object URL matches the exact `(scheme, host, port)` of an expected
/// `artifact_storage_origin` (enforcing §8.2 origin pinning on worker `object_client` transfers).
pub fn validate_storage_origin(url: &reqwest::Url, expected_origin: &str) -> LabResult<()> {
    let origin = reqwest::Url::parse(expected_origin.trim()).map_err(|_| {
        LabError::invalid(
            format!("Invalid artifact storage origin '{expected_origin}'"),
            None,
        )
    })?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(LabError::invalid(
            "Artifact URL must not contain embedded credentials",
            None,
        ));
    }
    let same_scheme = url.scheme().eq_ignore_ascii_case(origin.scheme());
    let same_host = match (url.host_str(), origin.host_str()) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    };
    let same_port = url.port_or_known_default() == origin.port_or_known_default();
    if !(same_scheme && same_host && same_port) {
        return Err(LabError::forbidden(
            "Artifact URL origin does not match pinned artifact_storage_origin",
            Some("Verify the controller's artifact storage origin configuration."),
        ));
    }
    Ok(())
}

/// Custom [`reqwest::dns::Resolve`] implementation that validates every resolved IP address
/// against [`is_forbidden_ip`] right before `hyper` opens the TCP socket, blocking DNS rebinding
/// and SSRF to private/loopback/metadata endpoints across both initial requests and redirects.
#[derive(Debug, Default, Clone, Copy)]
pub struct SafeDnsResolver;

impl Resolve for SafeDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            if is_forbidden_hostname(&host) {
                return Err(Box::new(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("blocked download to internal host '{host}'"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            let bare = host.trim_start_matches('[').trim_end_matches(']');
            if let Ok(ip) = bare.parse::<IpAddr>() {
                if is_forbidden_ip(ip) {
                    return Err(Box::new(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("blocked download to non-public IP '{ip}'"),
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
                let addrs: Addrs = Box::new(std::iter::once(SocketAddr::new(ip, 0)));
                return Ok(addrs);
            }

            let resolved: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                .collect();
            if resolved.is_empty() {
                return Err(Box::new(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("DNS returned no addresses for '{host}'"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            for addr in &resolved {
                if is_forbidden_ip(addr.ip()) {
                    return Err(Box::new(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "blocked download: '{host}' resolved to non-public IP '{}'",
                            addr.ip()
                        ),
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
            }
            let addrs: Addrs = Box::new(resolved.into_iter());
            Ok(addrs)
        })
    }
}

/// Build an outbound `reqwest::Client` hardened with HTTPS-only redirect validation and
/// SSRF-blocking DNS resolution (unless `allow_private` is set in tests), using an explicit
/// `User-Agent` header.
pub fn build_download_client_with_user_agent(
    user_agent: &str,
    allow_private: bool,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> LabResult<reqwest::Client> {
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        if let Err(e) = validate_url_syntax(attempt.url().as_str(), allow_private) {
            return attempt.error(e.to_string());
        }
        attempt.follow()
    });

    let mut builder = reqwest::Client::builder()
        .user_agent(user_agent)
        .connect_timeout(connect_timeout)
        .read_timeout(read_timeout)
        .redirect(policy);
    if !allow_private {
        builder = builder.dns_resolver(Arc::new(SafeDnsResolver));
    }
    builder
        .build()
        .map_err(|e| LabError::backend(format!("can't set up downloads: {e}"), None))
}

/// Build an outbound `reqwest::Client` hardened with HTTPS-only redirect validation and
/// SSRF-blocking DNS resolution (unless `allow_private` is set in tests).
pub fn build_download_client(
    allow_private: bool,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> LabResult<reqwest::Client> {
    build_download_client_with_user_agent(
        concat!("testlab-lab-node/", env!("CARGO_PKG_VERSION")),
        allow_private,
        connect_timeout,
        read_timeout,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forbidden_ips_cover_private_loopback_metadata_cgnat_and_v4_mapped() {
        for bad in [
            "127.0.0.1",
            "127.255.255.254",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.254",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "240.0.0.1",
            "198.18.0.1",
            "::1",
            "::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:10.0.0.5",
            "::ffff:192.168.0.1",
            "::ffff:100.64.1.2",
        ] {
            let ip: IpAddr = bad.parse().unwrap();
            assert!(is_forbidden_ip(ip), "{bad} must be forbidden");
        }

        for ok in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "172.32.0.1",
            "100.128.0.1",
            "2606:4700:4700::1111",
        ] {
            let ip: IpAddr = ok.parse().unwrap();
            assert!(!is_forbidden_ip(ip), "{ok} should be allowed");
        }
    }

    #[test]
    fn disallowed_guest_ips_block_v4_mapped_v6_loopback_metadata_and_link_local() {
        for bad in [
            "127.0.0.1",
            "169.254.169.254",
            "0.0.0.0",
            "0.1.2.3",
            "224.0.0.1",
            "255.255.255.255",
            "240.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "ff02::1",
            "fd00:ec2::254",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:0.0.0.0",
            "::ffff:224.0.0.1",
            "::127.0.0.1",
            "::169.254.169.254",
        ] {
            let ip: IpAddr = bad.parse().unwrap();
            assert!(
                is_disallowed_guest_ip(ip),
                "{bad} must be disallowed as a guest IP"
            );
        }

        for ok in [
            "192.168.122.10",
            "10.0.2.15",
            "172.16.5.20",
            "100.64.1.5",
            "203.0.113.10",
            "fd12:3456::10",
            "2606:4700:4700::1111",
            "::ffff:192.168.122.10",
        ] {
            let ip: IpAddr = ok.parse().unwrap();
            assert!(
                !is_disallowed_guest_ip(ip),
                "{ok} should be allowed as a guest IP"
            );
        }
    }

    #[test]
    fn validate_url_syntax_enforces_https_and_rejects_internal_targets() {
        assert!(validate_url_syntax("https://downloads.example.com/pkg.msi", false).is_ok());
        for bad in [
            "http://downloads.example.com/pkg.msi",
            "file:///etc/passwd",
            "ftp://downloads.example.com/pkg.msi",
            "https://localhost/a.msi",
            "https://foo.localhost/a.msi",
            "https://printer.local/a.msi",
            "https://metadata.google.internal/computeMetadata/v1/",
            "https://127.0.0.1/a.msi",
            "https://169.254.169.254/latest/meta-data/",
            "https://10.0.0.1/a.msi",
            "https://192.168.1.50/a.msi",
            "https://100.64.0.1/a.msi",
            "https://[::1]/a.msi",
            "https://[::ffff:127.0.0.1]/a.msi",
            "https://user:pass@downloads.example.com/pkg.msi",
        ] {
            assert!(validate_url_syntax(bad, false).is_err(), "{bad} must fail");
        }
    }

    #[test]
    fn validate_storage_origin_enforces_exact_scheme_host_port() {
        let origin = "https://acct.r2.cloudflarestorage.com";
        let ok = reqwest::Url::parse(
            "https://acct.r2.cloudflarestorage.com/bucket/goldens/sha256/abc.qcow2?X-Amz-Sig=1",
        )
        .unwrap();
        assert!(validate_storage_origin(&ok, origin).is_ok());

        let ok_default_port =
            reqwest::Url::parse("https://acct.r2.cloudflarestorage.com:443/obj").unwrap();
        assert!(validate_storage_origin(&ok_default_port, origin).is_ok());

        for bad in [
            "http://acct.r2.cloudflarestorage.com/obj",
            "https://evil.r2.cloudflarestorage.com/obj",
            "https://acct.r2.cloudflarestorage.com:8443/obj",
            "https://user:pass@acct.r2.cloudflarestorage.com/obj",
        ] {
            let url = reqwest::Url::parse(bad).unwrap();
            assert!(
                validate_storage_origin(&url, origin).is_err(),
                "{bad} must fail origin pin"
            );
        }
    }

    #[tokio::test]
    async fn safe_dns_resolver_blocks_localhost_and_private_literals() {
        let resolver = SafeDnsResolver;
        for host in ["localhost", "127.0.0.1", "169.254.169.254", "::1"] {
            let name = host.parse::<Name>().unwrap();
            assert!(
                resolver.resolve(name).await.is_err(),
                "{host} must be blocked by SafeDnsResolver"
            );
        }
    }
}
