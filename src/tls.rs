//! Which certificate authorities the gateway trusts for a chat server.
//!
//! A server inside an organization often has a certificate from the
//! organization's own authority, installed on its machines. So the trust
//! here is the system's (the macOS keychains, or the Linux certificate
//! bundle), plus an optional PEM file, rather than a fixed public list.

use anyhow::{Context, Result, bail};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use std::path::Path;
use std::sync::Arc;

/// A TLS client configuration trusting the system's authorities and those
/// in `extra`, a PEM file.
pub fn client_config(extra: Option<&Path>) -> Result<Arc<rustls::ClientConfig>> {
    let mut roots = rustls::RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for error in &native.errors {
        eprintln!("gateway: skipped some of the system's certificates: {error}");
    }
    roots.add_parsable_certificates(native.certs);
    if let Some(path) = extra {
        let mut added = 0;
        for certificate in CertificateDer::pem_file_iter(path)
            .with_context(|| format!("cannot read ca_file {}", path.display()))?
        {
            let certificate = certificate
                .with_context(|| format!("ca_file {} is not valid PEM", path.display()))?;
            roots
                .add(certificate)
                .with_context(|| format!("ca_file {} holds a bad certificate", path.display()))?;
            added += 1;
        }
        if added == 0 {
            bail!("ca_file {} holds no certificates", path.display());
        }
    }
    if roots.is_empty() {
        bail!(
            "there are no certificate authorities to trust: the system has none, and no ca_file is set"
        );
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .context("cannot set up TLS")?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(Arc::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ca_file_must_hold_certificates() {
        let temporary = tempfile::TempDir::new().unwrap();
        let empty = temporary.path().join("empty.pem");
        std::fs::write(&empty, "").unwrap();
        let error = client_config(Some(&empty)).unwrap_err();
        assert!(error.to_string().contains("no certificates"), "{error:#}");
        let missing = temporary.path().join("missing.pem");
        let error = client_config(Some(&missing)).unwrap_err();
        assert!(error.to_string().contains("cannot read"), "{error:#}");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tls/ca.pem");
        client_config(Some(&fixture)).unwrap();
    }
}
