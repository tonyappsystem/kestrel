//! TLS support for the MQTT provider.
//!
//! Anvil always uses `rustls` with the *ring* crypto provider so Windows builds never need
//! OpenSSL or `aws-lc`. The certificate policy follows the profile's [`TlsMode`]:
//!
//! - [`TlsMode::Disable`] builds no TLS configuration; the provider uses a plain TCP stream.
//! - [`TlsMode::Prefer`] and [`TlsMode::VerifyFull`] validate the certificate chain against the
//!   platform root store and check the host name through rustls' default verifier.
//! - [`TlsMode::Require`] encrypts the connection but accepts any server certificate:
//!   MQTT 3.1.1 has no STARTTLS-style negotiation, so when a profile is not set to `Disable`
//!   the connection starts with TLS and `Require` mirrors the certificate-agnostic behaviour of
//!   PostgreSQL's `sslmode=require`.

use std::sync::Arc;

use anvil_core::{CoreError, CoreResult, TlsMode};
use rustls::RootCertStore;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};

/// Builds the rustls client configuration for `mode`, or `None` when TLS is disabled.
pub fn client_config(mode: TlsMode) -> CoreResult<Option<ClientConfig>> {
    match mode {
        TlsMode::Disable => Ok(None),
        TlsMode::Require => Ok(Some(unverified_config()?)),
        TlsMode::Prefer | TlsMode::VerifyFull => Ok(Some(verified_config()?)),
    }
}

fn unverified_config() -> CoreResult<ClientConfig> {
    let config = client_builder()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoCertVerification))
        .with_no_client_auth();

    tracing::debug!(
        "TLS enabled for MQTT (rustls/ring, certificate verification disabled to match \
         TlsMode::Require)"
    );
    Ok(config)
}

fn verified_config() -> CoreResult<ClientConfig> {
    let native = rustls_native_certs::load_native_certs();
    for error in &native.errors {
        tracing::warn!("failed to load a platform root certificate: {error}");
    }

    let mut roots = RootCertStore::empty();
    let (added, ignored) = roots.add_parsable_certificates(native.certs);
    if added == 0 {
        return Err(CoreError::Internal(
            "no trusted root certificates were loaded from the platform certificate store"
                .to_string(),
        ));
    }
    if ignored > 0 {
        tracing::warn!("ignored {ignored} unparsable platform root certificate(s)");
    }

    let config = client_builder()?
        .with_root_certificates(roots)
        .with_no_client_auth();

    tracing::debug!(
        "TLS enabled for MQTT (rustls/ring, {added} platform root certificate(s), host name \
         verification on)"
    );
    Ok(config)
}

/// Starts a rustls client configuration with the ring provider.
fn client_builder() -> CoreResult<rustls::ConfigBuilder<ClientConfig, rustls::WantsVerifier>> {
    // Anvil intentionally pins ring: it keeps Windows builds free of OpenSSL and aws-lc.
    // The provider is chosen explicitly instead of relying on feature unification.
    #[allow(deprecated)]
    let provider: Arc<CryptoProvider> = Arc::new(rustls::crypto::ring::default_provider());

    ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| CoreError::Internal(format!("TLS setup failed: {err}")))
}

/// Certificate verifier that accepts every certificate, used only for [`TlsMode::Require`].
#[derive(Debug)]
struct NoCertVerification;

impl ServerCertVerifier for NoCertVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::ECDSA_NISTP521_SHA512,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::ED25519,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disable_builds_no_tls_config() {
        assert!(client_config(TlsMode::Disable).unwrap().is_none());
    }

    #[test]
    fn require_builds_ring_config_without_verification() {
        assert!(client_config(TlsMode::Require).unwrap().is_some());
    }

    #[test]
    fn verified_modes_never_fall_back_to_plaintext() {
        for mode in [TlsMode::Prefer, TlsMode::VerifyFull] {
            match client_config(mode) {
                Ok(Some(_)) => {}
                Ok(None) => panic!("{mode:?} must never disable TLS"),
                Err(err) => assert!(matches!(err, CoreError::Internal(_)), "{err:?}"),
            }
        }
    }
}
