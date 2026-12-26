//! TLS client configuration and handshake inspection (rustls, `ring` provider).
//!
//! Certificates are verified against the platform trust store (`rustls-native-certs`) plus any extra roots the
//! caller supplies (used by tests and by users with a private CA). A verification failure is *data*, not an
//! exception: [`TlsInfo::verification_error`] carries it, and a second, clearly-labelled handshake with
//! verification disabled collects version/cipher so the report can still say what the server negotiated. No
//! application data is ever sent on an unverified connection.

use hypsicare_core::{Missing, Reading, Unavailable};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime, pem::PemObject};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore, SignatureScheme};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// The `ring` crypto provider, explicit so feature unification with other crates (aws-lc-rs) cannot make
/// the process-default ambiguous.
#[allow(deprecated)] // the only non-deprecated route needs a newer rustls feature set; PQ kx is irrelevant for probing
pub(crate) fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Where trust anchors come from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustConfig {
    /// Load the platform trust store.
    pub use_system_roots: bool,
    /// Additional trusted certificates, PEM text (one or more certificates per string).
    pub extra_roots_pem: Vec<String>,
}

impl Default for TrustConfig {
    fn default() -> Self {
        Self { use_system_roots: true, extra_roots_pem: Vec::new() }
    }
}

/// Builds a root store. The second value describes what was loaded or why not (for the report).
pub(crate) fn build_roots(trust: &TrustConfig) -> (RootCertStore, Vec<String>) {
    let mut store = RootCertStore::empty();
    let mut notes = Vec::new();
    if trust.use_system_roots {
        let res = rustls_native_certs::load_native_certs();
        let (ok, bad) = store.add_parsable_certificates(res.certs);
        notes.push(format!("platform trust store: {ok} roots loaded, {bad} unparsable"));
        for e in res.errors.iter().take(3) {
            notes.push(format!("platform trust store problem: {e}"));
        }
        if ok == 0 {
            notes.push("no platform roots available: public certificates cannot be verified".to_string());
        }
    }
    for pem in &trust.extra_roots_pem {
        let mut n = 0;
        for c in CertificateDer::pem_slice_iter(pem.as_bytes()).flatten() {
            if store.add(c).is_ok() {
                n += 1;
            }
        }
        let added = crate::util::counted(n, "extra root certificate", "extra root certificates");
        notes.push(format!("{added} from configuration"));
    }
    (store, notes)
}

/// Verification disabled: used only for the diagnostic second handshake, never to carry application data.
#[derive(Debug)]
struct RecordOnly(Arc<rustls::crypto::CryptoProvider>);

impl ServerCertVerifier for RecordOnly {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// A verifying client configuration for `roots`.
pub(crate) fn client_config(roots: RootCertStore) -> Result<Arc<ClientConfig>, Missing> {
    let cfg = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| Missing::error(format!("TLS protocol setup failed: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// A non-verifying configuration for the diagnostic handshake.
pub(crate) fn record_only_config() -> Result<Arc<ClientConfig>, Missing> {
    let p = provider();
    let cfg = ClientConfig::builder_with_provider(p.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| Missing::error(format!("TLS protocol setup failed: {e}")))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(RecordOnly(p)))
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// What the TLS stage learned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TlsInfo {
    /// Negotiated protocol version (`TLSv1_3`, `TLSv1_2`).
    pub version: Reading<String>,
    /// Negotiated cipher suite name.
    pub cipher: Reading<String>,
    /// Negotiated ALPN protocol, if any.
    pub alpn: Option<String>,
    /// `true` only if the certificate chain and host name were verified against the trust store.
    pub verified: bool,
    /// Why verification failed (rustls error text), when it did.
    pub verification_error: Option<String>,
}

impl TlsInfo {
    /// Reads version and cipher from a finished handshake.
    pub(crate) fn from_connection(c: &ClientConnection, verified: bool, err: Option<String>) -> Self {
        Self {
            version: c.protocol_version().map_or_else(
                || {
                    Reading::Unavailable(Missing::with_detail(
                        Unavailable::Error,
                        "no protocol version after handshake",
                    ))
                },
                |v| Reading::Value(format!("{v:?}")),
            ),
            cipher: c.negotiated_cipher_suite().map_or_else(
                || Reading::Unavailable(Missing::with_detail(Unavailable::Error, "no cipher after handshake")),
                |s| Reading::Value(format!("{:?}", s.suite())),
            ),
            alpn: c.alpn_protocol().map(|p| String::from_utf8_lossy(p).into_owned()),
            verified,
            verification_error: err,
        }
    }
}

/// `true` if `e` is a certificate verification problem (as opposed to I/O or protocol failure).
pub(crate) fn is_certificate_error(e: &rustls::Error) -> bool {
    matches!(e, rustls::Error::InvalidCertificate(_) | rustls::Error::InvalidCertRevocationList(_))
}
