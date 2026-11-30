use std::sync::Arc;

use rustls::{
    ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme,
    client::{
        verify_server_cert_signed_by_trust_anchor,
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    },
    crypto::{WebPkiSupportedAlgorithms, aws_lc_rs, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject},
    server::ParsedCertificate,
};
use server_conf::TlsConf;
use deadpool_postgres::tokio_postgres::{Socket, tls::MakeTlsConnect};
use tokio_postgres_rustls::MakeRustlsConnect;

#[derive(Clone)]
pub(super) struct ReloadingConnector {
    tls: TlsConf,
    verify_host: bool,
}

pub(super) fn connector(tls: &TlsConf, verify_host: bool) -> Result<ReloadingConnector, String> {
    if tls.cert.is_some() != tls.key.is_some() {
        return Err("pg TLS client authentication requires both cert and key".into());
    }
    Ok(ReloadingConnector {
        tls: tls.clone(),
        verify_host,
    })
}

impl MakeTlsConnect<Socket> for ReloadingConnector {
    type Stream = <MakeRustlsConnect as MakeTlsConnect<Socket>>::Stream;
    type TlsConnect = <MakeRustlsConnect as MakeTlsConnect<Socket>>::TlsConnect;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn make_tls_connect(&mut self, domain: &str) -> Result<Self::TlsConnect, Self::Error> {
        // Follow the current Secret volume paths for every new physical connection.
        let mut connector = MakeRustlsConnect::new(self.client_config()?);
        Ok(MakeTlsConnect::<Socket>::make_tls_connect(&mut connector, domain)?)
    }
}

impl ReloadingConnector {
    fn client_config(&self) -> Result<ClientConfig, String> {
        let native_certs = rustls_native_certs::load_native_certs();
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(native_certs.certs);
        if let Some(ca) = &self.tls.ca {
            for cert in read_certificates(ca)? {
                roots.add(cert)
                    .map_err(|error| format!("Cannot use pg TLS CA ({ca}): {error}"))?;
            }
        }

        let provider = Arc::new(aws_lc_rs::default_provider());
        let algorithms = provider.signature_verification_algorithms;
        let builder = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| format!("Cannot initialize pg TLS: {error}"))?;
        let builder = if self.verify_host {
            builder.with_root_certificates(roots)
        } else {
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(VerifyCertificateChain {
                    roots,
                    algorithms,
                }))
        };
        if let Some((cert, key)) = self.tls.cert.as_ref().zip(self.tls.key.as_ref()) {
            let chain = read_certificates(cert)?;
            let private_key = PrivateKeyDer::from_pem_file(key)
                .map_err(|error| format!("Cannot load pg TLS client key ({key}): {error}"))?;
            builder
                .with_client_auth_cert(chain, private_key)
                .map_err(|error| format!("Cannot use pg TLS client identity: {error}"))
        } else {
            Ok(builder.with_no_client_auth())
        }
    }
}

fn read_certificates(path: &str) -> Result<Vec<CertificateDer<'static>>, String> {
    let certificates = CertificateDer::pem_file_iter(path)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .map_err(|error| format!("Cannot load pg TLS certificates ({path}): {error}"))?;
    if certificates.is_empty() {
        return Err(format!("No PEM certificates in pg TLS file ({path})"));
    }
    Ok(certificates)
}

#[derive(Debug)]
struct VerifyCertificateChain {
    roots: RootCertStore,
    algorithms: WebPkiSupportedAlgorithms,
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

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{CertifiedKey, generate_simple_self_signed};
    use server_conf::DbConf;
    use std::fs;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[test]
    fn connector_reloads_client_identity_and_ca() {
        let dir = tempfile::tempdir().unwrap();
        let cert = dir.path().join("tls.crt");
        let key = dir.path().join("tls.key");
        let ca = dir.path().join("ca.crt");
        let mut connector = connector(
            &TlsConf {
                cert: Some(cert.to_str().unwrap().into()),
                key: Some(key.to_str().unwrap().into()),
                ca: Some(ca.to_str().unwrap().into()),
            },
            true,
        )
        .unwrap();
        let first = generate_simple_self_signed(vec!["first.example".into()]).unwrap();
        fs::write(&cert, first.cert.pem()).unwrap();
        fs::write(&key, first.signing_key.serialize_pem()).unwrap();
        fs::write(&ca, first.cert.pem()).unwrap();
        assert!(connector.make_tls_connect("localhost").is_ok());

        let CertifiedKey {
            cert: second_cert,
            signing_key: second_key,
        } = generate_simple_self_signed(vec!["second.example".into()]).unwrap();
        fs::write(&cert, second_cert.pem()).unwrap();
        assert!(connector.make_tls_connect("localhost").is_err());

        fs::write(&key, second_key.serialize_pem()).unwrap();
        fs::write(&ca, "invalid PEM").unwrap();
        assert!(connector.make_tls_connect("localhost").is_err());

        fs::write(&ca, second_cert.pem()).unwrap();
        assert!(connector.make_tls_connect("localhost").is_ok());
    }

    #[tokio::test]
    async fn pool_rejects_a_server_that_refuses_tls() {
        let listener = TcpListener::bind("[::1]:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let db = DbConf {
            name: "test".into(),
            host: addr.ip().to_string(),
            port: addr.port(),
            user: "test".into(),
            tls: Some(TlsConf::default()),
            ..DbConf::default()
        };
        let pool = crate::create_pool(&db, "w").unwrap();

        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 8];
            stream.read_exact(&mut request).await.unwrap();
            assert_eq!(request, [0, 0, 0, 8, 4, 210, 22, 47]);
            stream.write_all(b"N").await.unwrap();
            assert_eq!(stream.read(&mut request).await.unwrap(), 0);
        };

        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(pool.get(), server)
        })
        .await
        .unwrap();
        assert!(matches!(result, Err(crate::PoolError::Backend(_))));
    }
}
