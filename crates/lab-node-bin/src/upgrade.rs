//! Cryptographically verified self-upgrade for `lab-node` (§7.4 & §8.2).
//!
//! Security invariants:
//! - Downloads strictly from the **pinned official release origin** over HTTPS (no arbitrary
//!   controller-supplied download URLs and no redirects off the pinned origin).
//! - Verifies `.minisig` cryptographic signatures using [`minisign_verify`] (`allow_legacy = false`)
//!   against the embedded release signing public key constant.
//! - Verifies signed **trusted comment** metadata binding `version`, target `triple`, and asset
//!   `file` name to defeat replay/substitution attacks.
//! - Enforces [`semver::Version`] anti-downgrade monotonicity (`target >= current` unless
//!   `--allow-downgrade`).
//! - Performs atomic same-directory temp-file write + `chmod 0755` + `fsync` + `rename` swap so
//!   running binaries are never overwritten in place (`ETXTBSY`-safe).

use std::collections::HashMap;
use std::io::Write;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use futures_util::StreamExt as _;
use lab_node::ssrf::{SafeDnsResolver, is_forbidden_hostname, is_forbidden_ip};
use minisign_verify::{PublicKey, Signature};
use semver::Version;

use crate::config::write_atomic_file;

/// Pinned official HTTPS release download origin for `lab-node upgrade`.
pub const OFFICIAL_RELEASE_ORIGIN: &str =
    "https://github.com/Isaac-Duarte/testlab/releases/download";

/// Allowlisted HTTPS hosts that `lab-node upgrade` may follow via `302` redirects when fetching
/// release binaries and `.minisig` files from GitHub Releases.
pub const RELEASE_ALLOWED_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

const RELEASE_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const RELEASE_READ_TIMEOUT: Duration = Duration::from_secs(60);
const RELEASE_TOTAL_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_RELEASE_REDIRECTS: usize = 3;
const MAX_RELEASE_SIG_BYTES: usize = 64 * 1024;
const MAX_RELEASE_BINARY_BYTES: usize = 256 * 1024 * 1024;
const RELEASE_USER_AGENT: &str = concat!("lab-node/", env!("CARGO_PKG_VERSION"));

/// Embedded Minisign Ed25519 release signing public key (`minisign.pub` base64 line).
pub const EMBEDDED_RELEASE_PUBLIC_KEY: &str =
    "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";

/// Current compiled `lab-node` semver string.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Return the canonical release target triple for the running binary.
pub const fn host_target_triple() -> &'static str {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "x86_64-unknown-linux-gnu"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "aarch64-unknown-linux-gnu"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "aarch64-apple-darwin"
    }
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "aarch64"),
    )))]
    {
        "unknown-target"
    }
}

/// Canonical release asset filename for `(version, target_triple)`.
pub fn release_asset_filename(version: &Version, target_triple: &str) -> String {
    format!("lab-node-v{version}-{target_triple}")
}

/// Construct pinned release binary and `.minisig` URLs for `(origin, version, target_triple)`.
pub fn release_asset_urls(
    origin: &str,
    version: &Version,
    target_triple: &str,
) -> anyhow::Result<(String, String, String)> {
    validate_release_origin(origin)?;
    let base = origin.trim_end_matches('/');
    let filename = release_asset_filename(version, target_triple);
    let bin_url = format!("{base}/v{version}/{filename}");
    let sig_url = format!("{bin_url}.minisig");
    Ok((filename, bin_url, sig_url))
}

/// Verify that `origin` is a valid HTTPS release origin (no credentials, query, or fragment).
pub fn validate_release_origin(origin: &str) -> anyhow::Result<()> {
    let parsed = reqwest::Url::parse(origin.trim())
        .with_context(|| format!("invalid release origin {origin:?}"))?;
    if parsed.scheme() != "https" {
        bail!(
            "release origin must use https://, got {:?}",
            parsed.scheme()
        );
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        bail!("release origin must not contain credentials, query parameters, or fragments");
    }
    if parsed.host_str().is_none() {
        bail!("release origin is missing a host");
    }
    Ok(())
}

/// Check semver anti-downgrade monotonicity (`target >= current` unless `allow_downgrade`).
pub fn check_version_monotonicity(
    current: &Version,
    target: &Version,
    allow_downgrade: bool,
) -> anyhow::Result<()> {
    if target < current && !allow_downgrade {
        bail!(
            "refusing downgrade from v{current} to v{target} (pass --allow-downgrade to override)"
        );
    }
    Ok(())
}

/// Parse key-value metadata fields (`key:value` separated by tabs or whitespace) from a Minisign
/// trusted comment.
pub fn parse_trusted_comment(trusted_comment: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for token in trusted_comment.split(['\t', ' ']) {
        let token = token.trim();
        if let Some((k, v)) = token.split_once(':')
            && !k.is_empty()
            && !v.is_empty()
        {
            map.insert(k.to_owned(), v.to_owned());
        }
    }
    map
}

/// Verify a downloaded `lab-node` binary against its `.minisig` signature, embedded public key,
/// signed trusted comment bindings (`version`, `target`, `file`), and `semver` anti-downgrade rule.
#[expect(
    clippy::too_many_arguments,
    reason = "signature verification keeps key, signature bytes, payload, expected metadata bindings, and current version explicit"
)]
pub fn verify_signed_release(
    public_key_b64: &str,
    current_version: &Version,
    target_version: &Version,
    expected_triple: &str,
    expected_filename: &str,
    allow_downgrade: bool,
    binary_bytes: &[u8],
    minisig_text: &str,
) -> anyhow::Result<()> {
    check_version_monotonicity(current_version, target_version, allow_downgrade)?;

    let public_key = PublicKey::from_base64(public_key_b64)
        .map_err(|e| anyhow::anyhow!("invalid embedded minisign public key: {e}"))?;
    let signature = Signature::decode(minisig_text)
        .map_err(|e| anyhow::anyhow!("invalid .minisig signature encoding: {e}"))?;

    // Strict verification: allow_legacy = false requires modern pre-hashed Ed25519 or SLH-DSA
    // and cryptographically covers both `binary_bytes` and `signature.trusted_comment()`.
    public_key
        .verify(binary_bytes, &signature, false)
        .map_err(|e| anyhow::anyhow!("minisign signature verification failed: {e}"))?;

    // Validate signed trusted comment bindings so an attacker cannot replay another version,
    // architecture, or binary signed by the same key.
    let meta = parse_trusted_comment(signature.trusted_comment());
    let expected_ver = target_version.to_string();
    match meta.get("version").map(String::as_str) {
        Some(v) if v.trim_start_matches('v') == expected_ver => {}
        other => bail!(
            "signed trusted comment version mismatch: expected {expected_ver:?}, got {other:?}"
        ),
    }
    match meta.get("target").map(String::as_str) {
        Some(t) if t == expected_triple => {}
        other => bail!(
            "signed trusted comment target mismatch: expected {expected_triple:?}, got {other:?}"
        ),
    }
    match meta.get("file").map(String::as_str) {
        Some(f) if f == expected_filename => {}
        other => bail!(
            "signed trusted comment filename mismatch: expected {expected_filename:?}, got {other:?}"
        ),
    }

    Ok(())
}

/// Atomically replace `dest_binary` with `new_binary` via same-directory temp file + `chmod 0755`
/// + `fsync` + `rename`.
pub fn atomic_replace_binary(dest_binary: &Path, new_binary: &[u8]) -> anyhow::Result<()> {
    if new_binary.is_empty() {
        bail!("refusing to install empty binary");
    }
    write_atomic_file(dest_binary, new_binary, 0o755)
}

/// Validate a release download / redirect target URL against `allowed_hosts`, HTTPS-only scheme
/// (unless `allow_private` is enabled in unit tests), absence of embedded credentials, and SSRF
/// host/IP guards.
pub fn validate_release_redirect_url(
    url: &reqwest::Url,
    allowed_hosts: &[String],
    allow_private: bool,
) -> anyhow::Result<()> {
    let scheme_ok = if allow_private {
        matches!(url.scheme(), "https" | "http")
    } else {
        url.scheme() == "https"
    };
    if !scheme_ok {
        bail!("release redirect must use https://, got {:?}", url.scheme());
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("release redirect URL must not contain embedded credentials");
    }
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| anyhow::anyhow!("release redirect URL is missing a host"))?;
    let norm_host = host.trim_end_matches('.');
    if !allowed_hosts
        .iter()
        .any(|allowed| norm_host.eq_ignore_ascii_case(allowed.trim_end_matches('.')))
    {
        bail!("release redirect target host {host:?} is not in allowlist");
    }
    if !allow_private {
        if is_forbidden_hostname(norm_host) {
            bail!("release redirect target host {host:?} is forbidden");
        }
        let bare = norm_host.trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = bare.parse::<IpAddr>()
            && is_forbidden_ip(ip)
        {
            bail!("release redirect target IP {ip} is not allowed");
        }
    }
    Ok(())
}

/// Build the dedicated unauthenticated HTTP client for `lab-node upgrade`.
///
/// Enforces [`SafeDnsResolver`], explicit connect/read/total timeouts, zero controller auth
/// headers, and a strict HTTPS allowlisted-host redirect policy (`<= 3` hops across
/// [`RELEASE_ALLOWED_HOSTS`]).
pub fn build_release_client(ca_cert: Option<&Path>) -> anyhow::Result<reqwest::Client> {
    let allowed: Vec<String> = RELEASE_ALLOWED_HOSTS
        .iter()
        .map(|h| (*h).to_owned())
        .collect();
    build_release_client_with_policy(ca_cert, allowed, false)
}

fn build_release_client_with_policy(
    ca_cert: Option<&Path>,
    allowed_hosts: Vec<String>,
    allow_private: bool,
) -> anyhow::Result<reqwest::Client> {
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_RELEASE_REDIRECTS {
            return attempt.error("too many release redirects");
        }
        if let Err(err) =
            validate_release_redirect_url(attempt.url(), &allowed_hosts, allow_private)
        {
            return attempt.error(err.to_string());
        }
        attempt.follow()
    });

    let mut builder = reqwest::Client::builder()
        .redirect(policy)
        .connect_timeout(RELEASE_CONNECT_TIMEOUT)
        .read_timeout(RELEASE_READ_TIMEOUT)
        .timeout(RELEASE_TOTAL_TIMEOUT)
        .user_agent(RELEASE_USER_AGENT);

    if !allow_private {
        builder = builder.dns_resolver(Arc::new(SafeDnsResolver));
    }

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
        .context("failed to build release download HTTP client")
}

async fn read_capped_body(
    resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> anyhow::Result<Vec<u8>> {
    if let Some(cl) = resp.content_length()
        && cl > max_bytes as u64
    {
        bail!("{label} exceeds maximum allowed size ({max_bytes} bytes)");
    }
    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("failed streaming {label} response body"))?;
        if out.len().saturating_add(chunk.len()) > max_bytes {
            bail!("{label} exceeds maximum allowed size ({max_bytes} bytes)");
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Execute `lab-node upgrade`: download binary + `.minisig` from the pinned official release
/// origin, verify signature + trusted comment + semver monotonicity, and atomically swap.
pub async fn run_upgrade(
    target_version_str: &str,
    allow_downgrade: bool,
    dry_run: bool,
    ca_cert: Option<&Path>,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let current = Version::parse(CURRENT_VERSION)
        .with_context(|| format!("invalid current semver {CURRENT_VERSION:?}"))?;
    let target = Version::parse(target_version_str.trim().trim_start_matches('v'))
        .with_context(|| format!("invalid target semver {target_version_str:?}"))?;
    check_version_monotonicity(&current, &target, allow_downgrade)?;

    let triple = host_target_triple();
    let (filename, bin_url, sig_url) =
        release_asset_urls(OFFICIAL_RELEASE_ORIGIN, &target, triple)?;

    if dry_run {
        writeln!(out, "Current version: v{current}")?;
        writeln!(out, "Target version:  v{target} ({triple})")?;
        writeln!(out, "Binary URL:      {bin_url}")?;
        writeln!(out, "Signature URL:   {sig_url}")?;
        return Ok(());
    }

    let client = build_release_client(ca_cert)?;
    let sig_resp = client
        .get(&sig_url)
        .send()
        .await
        .with_context(|| format!("failed fetching {sig_url}"))?;
    if !sig_resp.status().is_success() {
        bail!(
            "release signature download failed: HTTP {}",
            sig_resp.status()
        );
    }
    let sig_bytes = read_capped_body(sig_resp, MAX_RELEASE_SIG_BYTES, ".minisig").await?;
    let minisig_text =
        String::from_utf8(sig_bytes).context("release .minisig body is not valid UTF-8")?;

    let bin_resp = client
        .get(&bin_url)
        .send()
        .await
        .with_context(|| format!("failed fetching {bin_url}"))?;
    if !bin_resp.status().is_success() {
        bail!("release binary download failed: HTTP {}", bin_resp.status());
    }
    let binary_bytes =
        read_capped_body(bin_resp, MAX_RELEASE_BINARY_BYTES, "release binary").await?;

    verify_signed_release(
        EMBEDDED_RELEASE_PUBLIC_KEY,
        &current,
        &target,
        triple,
        &filename,
        allow_downgrade,
        &binary_bytes,
        &minisig_text,
    )?;

    let exe_path =
        std::env::current_exe().context("failed to determine current executable path")?;
    atomic_replace_binary(&exe_path, &binary_bytes)?;
    writeln!(
        out,
        "Verified minisign signature and upgraded {} to v{target}. Restart the lab-node service to activate.",
        exe_path.display()
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair as _};
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as B64;

    use super::*;

    // Minimal RFC 7693 BLAKE2b-512 (unkeyed) used exclusively by tests to generate real pre-hashed
    // Minisign ("ED") signatures verified by `minisign_verify` with `allow_legacy = false`.
    fn blake2b_512(input: &[u8]) -> [u8; 64] {
        const IV: [u64; 8] = [
            0x6a09_e667_f3bc_c908,
            0xbb67_ae85_84ca_a73b,
            0x3c6e_f372_fe94_f82b,
            0xa54f_f53a_5f1d_36f1,
            0x510e_527f_ade6_82d1,
            0x9b05_688c_2b3e_6c1f,
            0x1f83_d9ab_fb41_bd6b,
            0x5be0_cd19_137e_2179,
        ];
        const SIGMA: [[usize; 16]; 12] = [
            [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
            [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
            [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
            [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
            [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
            [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
            [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
            [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
            [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
            [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
            [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
            [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
        ];
        #[inline]
        fn g(v: &mut [u64; 16], a: usize, b: usize, c: usize, d: usize, x: u64, y: u64) {
            v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
            v[d] = (v[d] ^ v[a]).rotate_right(32);
            v[c] = v[c].wrapping_add(v[d]);
            v[b] = (v[b] ^ v[c]).rotate_right(24);
            v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
            v[d] = (v[d] ^ v[a]).rotate_right(16);
            v[c] = v[c].wrapping_add(v[d]);
            v[b] = (v[b] ^ v[c]).rotate_right(63);
        }

        let mut h = IV;
        h[0] ^= 0x0101_0040; // fanout=1, depth=1, outlen=64
        let mut t: u128 = 0;
        let blocks = if input.is_empty() {
            1
        } else {
            input.len().div_ceil(128)
        };
        for idx in 0..blocks {
            let start = idx * 128;
            let end = (start + 128).min(input.len());
            let mut block = [0u8; 128];
            if start < end {
                block[..end - start].copy_from_slice(&input[start..end]);
            }
            t += (end.saturating_sub(start)) as u128;
            let last = idx + 1 == blocks;

            let mut m = [0u64; 16];
            for (i, chunk) in block.as_chunks::<8>().0.iter().enumerate() {
                m[i] = u64::from_le_bytes(*chunk);
            }
            let mut v = [0u64; 16];
            v[..8].copy_from_slice(&h);
            v[8..16].copy_from_slice(&IV);
            v[12] ^= t as u64;
            v[13] ^= (t >> 64) as u64;
            if last {
                v[14] = !v[14];
            }
            for s in &SIGMA {
                g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
                g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
                g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
                g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
                g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
                g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
                g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
                g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
            }
            for i in 0..8 {
                h[i] ^= v[i] ^ v[i + 8];
            }
        }
        let mut out = [0u8; 64];
        for (i, word) in h.iter().enumerate() {
            out[i * 8..(i + 1) * 8].copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    fn make_test_keypair_and_sig(
        key_id: [u8; 8],
        payload: &[u8],
        trusted_comment: &str,
    ) -> (String, String) {
        let kp = Ed25519KeyPair::generate().unwrap();
        let pk_bytes = kp.public_key().as_ref();
        assert_eq!(pk_bytes.len(), 32);

        let mut pk_buf = Vec::with_capacity(42);
        pk_buf.extend_from_slice(b"Ed");
        pk_buf.extend_from_slice(&key_id);
        pk_buf.extend_from_slice(pk_bytes);
        let pubkey_b64 = B64.encode(&pk_buf);

        let digest = blake2b_512(payload);
        let sig = kp.sign(&digest);
        let sig_bytes = sig.as_ref();
        assert_eq!(sig_bytes.len(), 64);

        let mut global_msg = Vec::with_capacity(64 + trusted_comment.len());
        global_msg.extend_from_slice(sig_bytes);
        global_msg.extend_from_slice(trusted_comment.as_bytes());
        let global_sig = kp.sign(&global_msg);

        let mut line2 = Vec::with_capacity(74);
        line2.extend_from_slice(b"ED");
        line2.extend_from_slice(&key_id);
        line2.extend_from_slice(sig_bytes);

        let minisig = format!(
            "untrusted comment: test release signature\n{}\ntrusted comment: {trusted_comment}\n{}\n",
            B64.encode(&line2),
            B64.encode(global_sig.as_ref()),
        );
        (pubkey_b64, minisig)
    }

    #[test]
    fn verifies_valid_minisig_and_rejects_tampering_and_downgrades() {
        let payload = b"ELF-fake-lab-node-release-binary";
        let current = Version::parse("0.2.0").unwrap();
        let target = Version::parse("0.3.0").unwrap();
        let triple = "x86_64-unknown-linux-gnu";
        let filename = release_asset_filename(&target, triple);
        let trusted =
            format!("timestamp:1760000000\tversion:{target}\ttarget:{triple}\tfile:{filename}");

        let (pubkey_b64, minisig) =
            make_test_keypair_and_sig([1, 2, 3, 4, 5, 6, 7, 8], payload, &trusted);

        // Valid upgrade succeeds.
        verify_signed_release(
            &pubkey_b64,
            &current,
            &target,
            triple,
            &filename,
            false,
            payload,
            &minisig,
        )
        .unwrap();

        // Tampered binary fails.
        assert!(
            verify_signed_release(
                &pubkey_b64,
                &current,
                &target,
                triple,
                &filename,
                false,
                b"ELF-trojanized-binary",
                &minisig,
            )
            .is_err()
        );

        // Tampered trusted comment fails global signature verification.
        let tampered_sig = minisig.replace("version:0.3.0", "version:0.4.0");
        assert!(
            verify_signed_release(
                &pubkey_b64,
                &current,
                &Version::parse("0.4.0").unwrap(),
                triple,
                &filename,
                false,
                payload,
                &tampered_sig,
            )
            .is_err()
        );

        // Valid signature for a different architecture must be rejected by trusted-comment check.
        assert!(
            verify_signed_release(
                &pubkey_b64,
                &current,
                &target,
                "aarch64-unknown-linux-gnu",
                &filename,
                false,
                payload,
                &minisig,
            )
            .is_err()
        );

        // Wrong public key fails.
        let (other_pk, _) = make_test_keypair_and_sig([1, 2, 3, 4, 5, 6, 7, 8], payload, &trusted);
        assert!(
            verify_signed_release(
                &other_pk, &current, &target, triple, &filename, false, payload, &minisig,
            )
            .is_err()
        );

        // Downgrade fails by default, succeeds with --allow-downgrade.
        let newer_current = Version::parse("0.5.0").unwrap();
        let err = verify_signed_release(
            &pubkey_b64,
            &newer_current,
            &target,
            triple,
            &filename,
            false,
            payload,
            &minisig,
        )
        .unwrap_err();
        assert!(err.to_string().contains("downgrade"), "{err}");

        verify_signed_release(
            &pubkey_b64,
            &newer_current,
            &target,
            triple,
            &filename,
            true,
            payload,
            &minisig,
        )
        .unwrap();
    }

    #[test]
    fn validates_pinned_release_origin_and_atomic_binary_swap() {
        let target = Version::parse("1.2.3").unwrap();
        let (file, bin_url, sig_url) =
            release_asset_urls(OFFICIAL_RELEASE_ORIGIN, &target, "x86_64-unknown-linux-gnu")
                .unwrap();
        assert_eq!(file, "lab-node-v1.2.3-x86_64-unknown-linux-gnu");
        assert!(bin_url.starts_with("https://"));
        assert_eq!(sig_url, format!("{bin_url}.minisig"));

        assert!(validate_release_origin("http://evil.example.com/releases").is_err());
        assert!(validate_release_origin("https://example.com/releases?foo=bar").is_err());

        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("lab-node");
        std::fs::write(&dest, b"old-bin").unwrap();
        atomic_replace_binary(&dest, b"new-bin-bytes").unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"new-bin-bytes");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }
    }

    #[test]
    fn release_redirect_policy_allows_github_cdn_and_blocks_evil_or_private_targets() {
        let allowed: Vec<String> = RELEASE_ALLOWED_HOSTS
            .iter()
            .map(|h| (*h).to_owned())
            .collect();

        for ok in [
            "https://github.com/Isaac-Duarte/testlab/releases/download/v1.0.0/bin",
            "https://objects.githubusercontent.com/github-production-release-asset/123",
            "https://release-assets.githubusercontent.com/github-production-release-asset/456",
        ] {
            let url = reqwest::Url::parse(ok).unwrap();
            assert!(
                validate_release_redirect_url(&url, &allowed, false).is_ok(),
                "{ok} must be allowed"
            );
        }

        for bad in [
            "http://objects.githubusercontent.com/downgraded-to-http",
            "https://evil.example.com/trojan",
            "https://127.0.0.1/ssrf",
            "https://169.254.169.254/latest/meta-data/",
            "https://[::ffff:127.0.0.1]/ssrf",
            "https://user:pass@objects.githubusercontent.com/creds",
        ] {
            let url = reqwest::Url::parse(bad).unwrap();
            assert!(
                validate_release_redirect_url(&url, &allowed, false).is_err(),
                "{bad} must be rejected"
            );
        }

        // Even if a private IP were placed in an allowlist, non-test mode still rejects it.
        let bad_ip_url = reqwest::Url::parse("https://127.0.0.1/asset").unwrap();
        assert!(validate_release_redirect_url(&bad_ip_url, &["127.0.0.1".into()], false).is_err());
    }

    #[tokio::test]
    async fn release_client_follows_allowlisted_redirects_and_rejects_disallowed_or_oversized() {
        use axum::Router;
        use axum::http::{StatusCode, header::LOCATION};
        use axum::response::IntoResponse;
        use axum::routing::get;

        let cdn_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cdn_addr = cdn_listener.local_addr().unwrap();
        let cdn_app = Router::new()
            .route(
                "/asset",
                get(|| async { (StatusCode::OK, b"signed-bin".to_vec()) }),
            )
            .route(
                "/huge",
                get(|| async { (StatusCode::OK, vec![b'z'; 4096]) }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(cdn_listener, cdn_app).await;
        });

        let origin_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin_listener.local_addr().unwrap();
        let origin_app = Router::new()
            .route(
                "/ok-redirect",
                get(move || async move {
                    (
                        StatusCode::FOUND,
                        [(
                            LOCATION,
                            format!("http://127.0.0.1:{}/asset", cdn_addr.port()),
                        )],
                    )
                        .into_response()
                }),
            )
            .route(
                "/evil-redirect",
                get(|| async {
                    (
                        StatusCode::FOUND,
                        [(LOCATION, "https://evil.example.com/malware")],
                    )
                        .into_response()
                }),
            )
            .route(
                "/loop",
                get(move || async move {
                    (
                        StatusCode::FOUND,
                        [(
                            LOCATION,
                            format!("http://127.0.0.1:{}/loop", origin_addr.port()),
                        )],
                    )
                        .into_response()
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(origin_listener, origin_app).await;
        });

        // 1. Allowlisted host redirect succeeds.
        let test_client =
            build_release_client_with_policy(None, vec!["127.0.0.1".into()], true).unwrap();
        let resp = test_client
            .get(format!("http://{origin_addr}/ok-redirect"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_capped_body(resp, 1024, "test asset").await.unwrap();
        assert_eq!(body, b"signed-bin");

        // 2. Disallowed redirect host is rejected.
        let err = test_client
            .get(format!("http://{origin_addr}/evil-redirect"))
            .send()
            .await
            .unwrap_err();
        assert!(
            err.is_redirect() || err.to_string().contains("allowlist"),
            "{err}"
        );

        // 3. >3 redirect hops are rejected.
        let err = test_client
            .get(format!("http://{origin_addr}/loop"))
            .send()
            .await
            .unwrap_err();
        assert!(
            err.is_redirect() || err.to_string().contains("too many"),
            "{err}"
        );

        // 4. Streaming size cap rejects oversized responses.
        let huge_resp = test_client
            .get(format!("http://{cdn_addr}/huge"))
            .send()
            .await
            .unwrap();
        let cap_err = read_capped_body(huge_resp, 1024, "release binary")
            .await
            .unwrap_err();
        assert!(cap_err.to_string().contains("exceeds maximum"), "{cap_err}");

        // 5. Production release client (with SafeDnsResolver) blocks loopback/private IPs.
        let prod_client = build_release_client(None).unwrap();
        let ssrf_err = prod_client
            .get(format!("http://localhost:{}/asset", cdn_addr.port()))
            .send()
            .await
            .unwrap_err();
        assert!(
            ssrf_err.is_connect() || ssrf_err.to_string().contains("blocked"),
            "{ssrf_err}"
        );
    }
}
