//! TLS for plugins' own connections (FTPS, WebDAV over HTTPS): the
//! Mozilla roots and the system's, and certificates the user chose to
//! trust, pinned by their SHA-256 fingerprint.
//!
//! A certificate neither verifies nor is pinned fails the handshake; the
//! [`Verifier`] keeps what it saw ([`Verifier::refused`]), so the plugin can
//! show its fingerprint and ask whether to trust it.

use std::sync::{Arc, Mutex, OnceLock};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, RootCertStore, SignatureScheme};
use sha2::{Digest, Sha256};

pub use rustls;

pub use crate::Refused;

/// The cryptography TLS uses: ring, which builds everywhere without more
/// tools. (rustls deprecates it for having no post-quantum key exchange.)
#[allow(deprecated)]
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// The trusted roots: Mozilla's, and the system's (an organization's own
/// CA), read once.
fn roots() -> Arc<RootCertStore> {
    static ROOTS: OnceLock<Arc<RootCertStore>> = OnceLock::new();
    ROOTS
        .get_or_init(|| {
            let mut roots = RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            for cert in rustls_native_certs::load_native_certs().certs {
                let _ = roots.add(cert);
            }
            Arc::new(roots)
        })
        .clone()
}

/// `AB:CD:…` of a certificate.
pub fn fingerprint(cert: &[u8]) -> String {
    Sha256::digest(cert).iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

#[derive(Debug)]
pub struct Verifier {
    inner: Arc<WebPkiServerVerifier>,
    provider: Arc<CryptoProvider>,
    pinned: Option<String>,
    refused: Mutex<Option<Refused>>,
}

impl Verifier {
    /// What the last handshake refused, if it refused a certificate.
    pub fn refused(&self) -> Option<Refused> {
        self.refused.lock().unwrap().clone()
    }
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let print = fingerprint(end_entity);
        if self.pinned.as_deref().is_some_and(|pinned| pinned.eq_ignore_ascii_case(&print)) {
            return Ok(ServerCertVerified::assertion());
        }
        self.inner.verify_server_cert(end_entity, intermediates, server_name, ocsp, now).inspect_err(|error| {
            *self.refused.lock().unwrap() = Some(Refused { fingerprint: print, reason: describe(error) });
        })
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// Why a certificate was refused, in words.
fn describe(error: &rustls::Error) -> String {
    use rustls::CertificateError as C;
    match error {
        rustls::Error::InvalidCertificate(C::UnknownIssuer) => "it isn't signed by an authority this computer trusts (perhaps self-signed)".into(),
        // A self-signed certificate made as a CA (as `openssl req -x509` does).
        rustls::Error::InvalidCertificate(C::Other(other)) if format!("{other:?}").contains("CaUsedAsEndEntity") => "it is self-signed".into(),
        rustls::Error::InvalidCertificate(C::Expired | C::ExpiredContext { .. }) => "it has expired".into(),
        rustls::Error::InvalidCertificate(C::NotValidYet | C::NotValidYetContext { .. }) => "it isn't valid yet".into(),
        rustls::Error::InvalidCertificate(C::NotValidForName | C::NotValidForNameContext { .. }) => "it is for another server name".into(),
        rustls::Error::InvalidCertificate(C::Revoked) => "it was revoked".into(),
        other => other.to_string(),
    }
}

/// A client configuration that trusts the usual roots and `pinned` (a
/// fingerprint the user accepted), and its verifier. Sessions resume with
/// it (FTPS data connections need that).
pub fn client(pinned: Option<&str>) -> Result<(Arc<rustls::ClientConfig>, Arc<Verifier>), rustls::Error> {
    let provider = provider();
    let inner = WebPkiServerVerifier::builder_with_provider(roots(), provider.clone())
        .build()
        .map_err(|e| rustls::Error::General(e.to_string()))?;
    let verifier = Arc::new(Verifier { inner, provider: provider.clone(), pinned: pinned.map(str::to_owned), refused: Mutex::new(None) });
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(verifier.clone())
        .with_no_client_auth();
    Ok((Arc::new(config), verifier))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints() {
        assert_eq!(&fingerprint(b"")[..8], "E3:B0:C4");
        assert_eq!(fingerprint(b"").len(), 32 * 3 - 1);
    }

    #[test]
    fn a_client_builds() {
        let (config, verifier) = client(Some("AA")).unwrap();
        assert!(!config.alpn_protocols.iter().any(|p| p.is_empty()));
        assert!(verifier.refused().is_none());
    }
}
