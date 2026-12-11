//! Custom TLS root CA loading (`--ca-cert`) via `rustls-pki-types` (`CertificateDer::pem_file_iter`).

use std::path::Path;
use std::sync::Arc;

use lab_core::{LabError, LabResult};
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject as _;

/// Load one or more PEM-encoded X.509 CA certificates from `path` into a [`rustls::RootCertStore`].
pub fn load_root_certs_from_pem(path: &Path) -> LabResult<rustls::RootCertStore> {
    let iter = CertificateDer::pem_file_iter(path).map_err(|e| {
        LabError::invalid(
            format!("Couldn't read CA certificate file {}: {e}", path.display()),
            Some("Check that --ca-cert points to a readable PEM-encoded X.509 certificate file."),
        )
    })?;

    let mut roots = rustls::RootCertStore::empty();
    let mut loaded = 0usize;
    for entry in iter {
        let cert = entry.map_err(|e| {
            LabError::invalid(
                format!("Invalid PEM certificate in {}: {e}", path.display()),
                Some("Ensure the --ca-cert file contains valid PEM CERTIFICATE blocks."),
            )
        })?;
        roots.add(cert).map_err(|e| {
            LabError::invalid(
                format!("Invalid X.509 certificate in {}: {e}", path.display()),
                Some("Verify that the CA certificate is a valid X.509 DER/PEM certificate."),
            )
        })?;
        loaded += 1;
    }

    if loaded == 0 {
        return Err(LabError::invalid(
            format!("No PEM certificates found in {}", path.display()),
            Some("Provide a PEM file with at least one -----BEGIN CERTIFICATE----- block."),
        ));
    }

    Ok(roots)
}

/// Build a [`rustls::ClientConfig`] trusting the PEM root CAs loaded from `ca_cert`.
pub fn build_ws_tls_config(ca_cert: &Path) -> LabResult<Arc<rustls::ClientConfig>> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let roots = load_root_certs_from_pem(ca_cert)?;
    let cfg = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_missing_and_empty_ca_cert_files() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist.pem");
        assert!(load_root_certs_from_pem(&missing).is_err());

        let empty = dir.path().join("empty.pem");
        std::fs::write(&empty, "").unwrap();
        let err = load_root_certs_from_pem(&empty).unwrap_err();
        assert_eq!(err.code(), "invalid");
        assert!(err.to_string().contains("No PEM certificates"));

        let garbage = dir.path().join("garbage.pem");
        std::fs::write(
            &garbage,
            "-----BEGIN CERTIFICATE-----\nnot-valid-base64!!!\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        assert!(load_root_certs_from_pem(&garbage).is_err());
    }
}
