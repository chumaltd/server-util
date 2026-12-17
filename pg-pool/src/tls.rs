use deadpool_postgres::tokio_postgres::{Socket, tls::MakeTlsConnect};
use server_conf::TlsConf;
use tokio_postgres_rustls::MakeRustlsConnect;

#[derive(Clone)]
pub(super) struct ReloadingConnector {
    tls: TlsConf,
    verify_host: bool,
}

pub(super) fn connector(tls: &TlsConf, verify_host: bool) -> Result<ReloadingConnector, String> {
    tls_setup::validate_client_identity(tls).map_err(|error| error.to_string())?;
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
        // Reload PEM files from disk for every new physical connection.
        let config = tls_setup::client_config(&self.tls, self.verify_host)?;
        let mut connector = MakeRustlsConnect::new(config);
        Ok(MakeTlsConnect::<Socket>::make_tls_connect(
            &mut connector,
            domain,
        )?)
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
