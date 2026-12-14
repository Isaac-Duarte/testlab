//! Pure standard-library IP/hostname SSRF predicates and SHA-256 hex digest normalization.
//!
//! Kept free of HTTP/TLS dependencies so hypervisor providers (`lab-libvirt`, `lab-tart`) and
//! `lab-ssrf` share a single authoritative set of IP and digest rules.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use lab_core::{LabError, LabResult};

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

/// Returns `true` when `host` is a loopback address (`127.0.0.1`, `::1`, `[::1]`, or `localhost`).
pub fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if bare.eq_ignore_ascii_case("localhost") {
        return true;
    }
    bare.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Validate and normalize a 64-character lowercase hex SHA-256 digest.
pub fn normalize_sha256(raw: &str) -> LabResult<String> {
    let trimmed = raw.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(LabError::invalid(
            format!("Invalid SHA-256 digest {raw:?}"),
            Some("Expected a 64-character hexadecimal SHA-256 digest."),
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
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
    fn normalize_sha256_validates_length_and_hex() {
        let upper = "ABCDEF0123456789".repeat(4);
        assert_eq!(
            normalize_sha256(&format!("  {upper}\n")).unwrap(),
            upper.to_ascii_lowercase()
        );
        assert!(normalize_sha256("abc").is_err());
        assert!(normalize_sha256(&"g".repeat(64)).is_err());
    }
}
