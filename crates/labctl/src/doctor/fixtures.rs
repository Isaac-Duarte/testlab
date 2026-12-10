//! Fixture strings captured from real hosts, shared by the doctor unit tests.

/// Cloudflare Access `/cdn-cgi/access/certs` JWKS response (trimmed).
pub(super) const CF_JWKS_OK: &str = r#"{
  "keys": [
    {"kid": "k1", "kty": "RSA", "alg": "RS256", "use": "sig", "e": "AQAB", "n": "abcd"}
  ]
}"#;
