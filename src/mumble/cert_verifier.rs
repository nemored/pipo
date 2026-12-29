use tokio_rustls::rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{
        aws_lc_rs, verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms,
    },
    pki_types::{CertificateDer, ServerName, UnixTime},
    DigitallySignedStruct, Error, SignatureScheme,
};

#[derive(Debug)]
pub struct MumbleCertVerifier {
    /// The only certificate to accept, or `None` to accept any.
    pinned: Option<CertificateDer<'static>>,
    algorithms: WebPkiSupportedAlgorithms,
}

impl MumbleCertVerifier {
    pub fn new(cert: CertificateDer<'static>) -> Self {
        Self::with_pinned(Some(cert))
    }

    /// Accept whatever certificate the server shows. The connection is still
    /// encrypted, but nothing establishes who is at the other end.
    pub fn accept_any() -> Self {
        Self::with_pinned(None)
    }

    fn with_pinned(pinned: Option<CertificateDer<'static>>) -> Self {
        let algorithms = aws_lc_rs::default_provider().signature_verification_algorithms;

        Self { pinned, algorithms }
    }
}

impl ServerCertVerifier for MumbleCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        if self.pinned.as_ref().map_or(true, |cert| end_entity == cert) {
            Ok(ServerCertVerified::assertion())
        } else {
            let error = String::from(
                "invalid peer certificate: does not match certificate loaded from server_cert file",
            );

            Err(Error::General(error))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    //! The pinned certificate is public, so presenting it proves nothing: the
    //! server must also sign the handshake with the matching key. Murmur cannot
    //! be made to get that wrong, so these run a bare TLS handshake in memory.

    use std::sync::Arc;

    use rcgen::{generate_simple_self_signed, CertifiedKey as Generated, KeyPair};
    use tokio_rustls::{
        rustls::{
            self,
            pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer},
            server::{ClientHello, ResolvesServerCert},
            sign, ClientConfig, ServerConfig, SupportedProtocolVersion,
        },
        TlsAcceptor, TlsConnector,
    };

    use super::*;

    /// Serves its certificate without checking that the key fits it.
    #[derive(Debug)]
    struct Unchecked(Arc<sign::CertifiedKey>);

    impl ResolvesServerCert for Unchecked {
        fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<sign::CertifiedKey>> {
            Some(self.0.clone())
        }
    }

    /// The client's result for a server showing the pinned certificate and
    /// signing with its key, or with someone else's.
    async fn handshake(
        version: &'static SupportedProtocolVersion,
        pinned: bool,
        right_key: bool,
    ) -> Result<(), String> {
        let Generated { cert, signing_key } =
            generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let key = if right_key {
            signing_key.serialize_der()
        } else {
            KeyPair::generate().unwrap().serialize_der()
        };
        let builder = ServerConfig::builder_with_protocol_versions(&[version]);
        let key = builder
            .crypto_provider()
            .key_provider
            .load_private_key(PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key)))
            .unwrap();
        let certified = sign::CertifiedKey::new(vec![cert.der().clone()], key);
        let server = builder
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(Unchecked(Arc::new(certified))));
        let client = ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(if pinned {
                MumbleCertVerifier::new(cert.der().clone())
            } else {
                MumbleCertVerifier::accept_any()
            }))
            .with_no_client_auth();

        let (near, far) = tokio::io::duplex(16 * 1024);
        let (client, _server) = tokio::join!(
            TlsConnector::from(Arc::new(client))
                .connect(ServerName::try_from("localhost").unwrap(), near),
            TlsAcceptor::from(Arc::new(server)).accept(far),
        );

        client.map(|_| ()).map_err(|e| e.to_string())
    }

    #[tokio::test]
    async fn the_pinned_certificate_with_its_key_is_accepted() {
        for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
            handshake(version, true, true).await.unwrap();
        }
    }

    #[tokio::test]
    async fn the_pinned_certificate_without_its_key_is_refused() {
        for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
            let error = handshake(version, true, false).await.unwrap_err();
            assert!(error.contains("BadSignature"), "{}", error);
        }
    }

    #[tokio::test]
    async fn any_certificate_with_its_key_is_accepted_when_not_pinning() {
        for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
            handshake(version, false, true).await.unwrap();
        }
    }

    #[tokio::test]
    async fn any_certificate_without_its_key_is_refused_when_not_pinning() {
        for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
            let error = handshake(version, false, false).await.unwrap_err();
            assert!(error.contains("BadSignature"), "{}", error);
        }
    }
}
