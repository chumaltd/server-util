use std::{fmt, sync::Arc};

pub use rustls::pki_types::ServerName;
use rustls::{
    ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme,
    client::{
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        verify_server_cert_signed_by_trust_anchor,
    },
    crypto::{
        WebPkiSupportedAlgorithms, aws_lc_rs, verify_tls12_signature, verify_tls13_signature,
    },
    pki_types::{CertificateDer, PrivateKeyDer, UnixTime, pem::PemObject},
    server::ParsedCertificate,
};
use server_conf::TlsConf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsError(String);

impl TlsError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TlsError {}

/// Ensure client certificate and private key paths are either both present or both absent.
pub fn validate_client_identity(tls: &TlsConf) -> Result<(), TlsError> {
    if tls.cert.is_some() != tls.key.is_some() {
        return Err(TlsError::new(
            "TLS client authentication requires both cert and key",
        ));
    }
    Ok(())
}

/// Read all PEM certificates from `path` in order (e.g. leaf followed by intermediates, or a CA bundle).
pub fn read_certificates(path: &str) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    let certificates = CertificateDer::pem_file_iter(path)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .map_err(|error| {
            TlsError::new(format!("Cannot load TLS certificates ({path}): {error}"))
        })?;
    if certificates.is_empty() {
        return Err(TlsError::new(format!(
            "No PEM certificates in TLS file ({path})"
        )));
    }
    Ok(certificates)
}

/// Read a PEM private key from `path`.
pub fn read_private_key(path: &str) -> Result<PrivateKeyDer<'static>, TlsError> {
    PrivateKeyDer::from_pem_file(path)
        .map_err(|error| TlsError::new(format!("Cannot load TLS private key ({path}): {error}")))
}

/// Build a [`RootCertStore`] from `ca_path` when configured, or from the system
/// native root store when `ca_path` is `None`.
///
/// When `ca_path` is `Some`, system roots are intentionally excluded so that
/// private CA / mTLS trust boundaries are not widened to public CAs.
pub fn root_cert_store(ca_path: Option<&str>) -> Result<RootCertStore, TlsError> {
    let mut roots = RootCertStore::empty();
    if let Some(ca) = ca_path {
        for cert in read_certificates(ca)? {
            roots
                .add(cert)
                .map_err(|error| TlsError::new(format!("Cannot use TLS CA ({ca}): {error}")))?;
        }
    } else {
        let native_certs = rustls_native_certs::load_native_certs();
        roots.add_parsable_certificates(native_certs.certs);
    }
    Ok(roots)
}

/// Build a fresh [`rustls::ClientConfig`] by reading the configured PEM files from disk.
///
/// Calling this on each new connection picks up rotated certificate files automatically
/// and preserves the full client certificate chain (leaf + intermediates).
pub fn client_config(tls: &TlsConf, verify_host: bool) -> Result<ClientConfig, TlsError> {
    validate_client_identity(tls)?;
    let roots = root_cert_store(tls.ca.as_deref())?;

    let provider = Arc::new(aws_lc_rs::default_provider());
    let algorithms = provider.signature_verification_algorithms;
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| TlsError::new(format!("Cannot initialize TLS: {error}")))?;
    let builder = if verify_host {
        builder.with_root_certificates(roots)
    } else {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(VerifyCertificateChain::new(
                roots, algorithms,
            )))
    };

    if let Some((cert, key)) = tls.cert.as_deref().zip(tls.key.as_deref()) {
        let chain = read_certificates(cert)?;
        let private_key = read_private_key(key)?;
        builder
            .with_client_auth_cert(chain, private_key)
            .map_err(|error| TlsError::new(format!("Cannot use TLS client identity: {error}")))
    } else {
        Ok(builder.with_no_client_auth())
    }
}

/// Build a fresh [`tokio_rustls::TlsConnector`] from [`client_config`].
#[cfg(feature = "tokio")]
pub fn client_connector(
    tls: &TlsConf,
    verify_host: bool,
) -> Result<tokio_rustls::TlsConnector, TlsError> {
    Ok(tokio_rustls::TlsConnector::from(Arc::new(client_config(
        tls,
        verify_host,
    )?)))
}

/// [`ServerCertVerifier`] that verifies the certificate chain against `roots`
/// while skipping server hostname verification (for `tls_verify_host = false`).
#[derive(Debug)]
pub struct VerifyCertificateChain {
    roots: RootCertStore,
    algorithms: WebPkiSupportedAlgorithms,
}

impl VerifyCertificateChain {
    pub fn new(roots: RootCertStore, algorithms: WebPkiSupportedAlgorithms) -> Self {
        Self { roots, algorithms }
    }
}

impl ServerCertVerifier for VerifyCertificateChain {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        verify_server_cert_signed_by_trust_anchor(
            &ParsedCertificate::try_from(end_entity)?,
            &self.roots,
            intermediates,
            now,
            self.algorithms.all,
        )?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, signature, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, signature, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestPki;
    use std::{fs, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    #[test]
    fn rejects_partial_client_identity() {
        let cert_only = TlsConf {
            cert: Some("tls.crt".into()),
            key: None,
            ca: None,
        };
        let key_only = TlsConf {
            cert: None,
            key: Some("tls.key".into()),
            ca: None,
        };
        assert!(client_config(&cert_only, true).is_err());
        assert!(client_config(&key_only, true).is_err());
    }

    #[test]
    fn custom_ca_replaces_system_roots_instead_of_appending() {
        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("ca.crt");
        let pki = TestPki::generate("localhost");
        fs::write(&ca_path, &pki.root_pem).unwrap();

        let custom_roots = root_cert_store(Some(ca_path.to_str().unwrap())).unwrap();
        assert_eq!(custom_roots.len(), 1);
    }

    #[tokio::test]
    async fn client_sends_full_certificate_chain_and_reloads_on_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("ca.crt");
        let cert_path = dir.path().join("tls.crt");
        let key_path = dir.path().join("tls.key");
        let tls = TlsConf {
            ca: Some(ca_path.to_str().unwrap().into()),
            cert: Some(cert_path.to_str().unwrap().into()),
            key: Some(key_path.to_str().unwrap().into()),
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        for _ in 0..2 {
            let pki = TestPki::generate("localhost");
            pki.write_client_files(&ca_path, &cert_path, &key_path);

            let acceptor = pki.server_acceptor();
            let connector = client_connector(&tls, true).unwrap();

            let serve = async {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut stream = acceptor.accept(tcp).await.unwrap();
                let peer = stream.get_ref().1.peer_certificates().unwrap();
                assert_eq!(peer.len(), 2);
                assert_eq!(peer[0], pki.client_leaf_der);
                assert_eq!(peer[1], pki.intermediate_der);
                let mut buf = [0u8; 4];
                stream.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"ping");
                stream.write_all(b"pong").await.unwrap();
            };

            let connect = async {
                let tcp = TcpStream::connect(addr).await.unwrap();
                let server_name = ServerName::try_from("localhost").unwrap().to_owned();
                let mut stream = connector.connect(server_name, tcp).await.unwrap();
                stream.write_all(b"ping").await.unwrap();
                let mut buf = [0u8; 4];
                stream.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"pong");
            };

            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(serve, connect);
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn server_rejects_leaf_only_client_cert_when_intermediate_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("ca.crt");
        let cert_path = dir.path().join("tls.crt");
        let key_path = dir.path().join("tls.key");
        let pki = TestPki::generate("localhost");

        fs::write(&ca_path, &pki.root_pem).unwrap();
        fs::write(&cert_path, &pki.client_leaf_pem).unwrap();
        fs::write(&key_path, &pki.client_key_pem).unwrap();

        let tls = TlsConf {
            ca: Some(ca_path.to_str().unwrap().into()),
            cert: Some(cert_path.to_str().unwrap().into()),
            key: Some(key_path.to_str().unwrap().into()),
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = pki.server_acceptor();
        let connector = client_connector(&tls, true).unwrap();

        let serve = async {
            let (tcp, _) = listener.accept().await.unwrap();
            acceptor.accept(tcp).await
        };
        let connect = async {
            let tcp = TcpStream::connect(addr).await.unwrap();
            let server_name = ServerName::try_from("localhost").unwrap().to_owned();
            connector.connect(server_name, tcp).await
        };

        let (server_res, _client_res) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(serve, connect)
        })
        .await
        .unwrap();
        assert!(server_res.is_err());
    }

    #[tokio::test]
    async fn verify_host_false_skips_hostname_but_still_verifies_ca_chain() {
        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("ca.crt");
        let cert_path = dir.path().join("tls.crt");
        let key_path = dir.path().join("tls.key");

        let pki = TestPki::generate("other-host.internal");
        let untrusted = TestPki::generate("localhost");
        pki.write_client_files(&ca_path, &cert_path, &key_path);

        let tls = TlsConf {
            ca: Some(ca_path.to_str().unwrap().into()),
            cert: Some(cert_path.to_str().unwrap().into()),
            key: Some(key_path.to_str().unwrap().into()),
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // 1. Trusted CA + mismatched hostname: fails when verify_host = true
        let acceptor = pki.server_acceptor();
        let connector_strict = client_connector(&tls, true).unwrap();
        let (server_res, client_res) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                async {
                    let (tcp, _) = listener.accept().await.unwrap();
                    acceptor.accept(tcp).await
                },
                async {
                    let tcp = TcpStream::connect(addr).await.unwrap();
                    let name = ServerName::try_from("localhost").unwrap().to_owned();
                    connector_strict.connect(name, tcp).await
                }
            )
        })
        .await
        .unwrap();
        assert!(client_res.is_err());
        let _ = server_res;

        // 2. Trusted CA + mismatched hostname: succeeds when verify_host = false
        let acceptor = pki.server_acceptor();
        let connector_relaxed = client_connector(&tls, false).unwrap();
        let (server_res, client_res) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                async {
                    let (tcp, _) = listener.accept().await.unwrap();
                    acceptor.accept(tcp).await
                },
                async {
                    let tcp = TcpStream::connect(addr).await.unwrap();
                    let name = ServerName::try_from("localhost").unwrap().to_owned();
                    connector_relaxed.connect(name, tcp).await
                }
            )
        })
        .await
        .unwrap();
        assert!(server_res.is_ok());
        assert!(client_res.is_ok());

        // 3. Untrusted CA: STILL fails even when verify_host = false
        let untrusted_acceptor = untrusted.server_acceptor();
        let connector_relaxed = client_connector(&tls, false).unwrap();
        let (_server_res, client_res) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                async {
                    let (tcp, _) = listener.accept().await.unwrap();
                    untrusted_acceptor.accept(tcp).await
                },
                async {
                    let tcp = TcpStream::connect(addr).await.unwrap();
                    let name = ServerName::try_from("localhost").unwrap().to_owned();
                    connector_relaxed.connect(name, tcp).await
                }
            )
        })
        .await
        .unwrap();
        assert!(client_res.is_err());
    }
}
