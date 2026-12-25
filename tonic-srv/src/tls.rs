use std::{
    error::Error,
    future::Future,
    io,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use server_conf::ServerConf;
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinSet,
};
use tokio_rustls::{TlsAcceptor, server::TlsStream};
use tokio_stream::{Stream, wrappers::TcpListenerStream};
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig, server::Router};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Build a tonic server from the `[listen]` configuration.
///
/// With no TLS settings the server uses plaintext. TLS requires a PEM server
/// certificate and private key. Setting `tls_verify_host = true` also requires
/// a PEM client CA bundle and makes client certificates mandatory.
///
/// Prefer `Server::builder()` paired with [`serve_tls`] when you want TLS
/// handshake rejections logged at `warn` level with the peer address.
pub fn server_builder(config: &ServerConf) -> Result<Server, Box<dyn Error + Send + Sync>> {
    let Some(pem) = config.load_tls_pem()? else {
        return Ok(Server::builder());
    };
    let mut tls_config = ServerTlsConfig::new().identity(Identity::from_pem(pem.cert, pem.key));
    if let Some(ca) = pem.client_ca {
        tls_config = tls_config.client_ca_root(Certificate::from_pem(ca));
    }

    Ok(Server::builder().tls_config(tls_config)?)
}

/// Serve a configured gRPC router on an already bound listener using the
/// `[listen]` TLS policy.
///
/// With no TLS settings the server uses plaintext (equivalent to
/// [`crate::serve`]). When TLS is configured, handshakes run concurrently with
/// a timeout and failures are logged at `warn` level with the peer address.
///
/// The supplied `router` must be built from a plaintext [`Server::builder()`]
/// (do not combine with [`server_builder`]).
pub async fn serve_tls(
    router: Router,
    listener: TcpListener,
    config: &ServerConf,
    shutdown: impl Future<Output = ()>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let Some(pem) = config.load_tls_pem()? else {
        crate::serve(router, listener, shutdown).await?;
        return Ok(());
    };
    let acceptor = tls_setup::server_acceptor(pem, vec![b"h2".to_vec()])?;
    let incoming = TlsIncoming::new(TcpListenerStream::new(listener), acceptor);
    crate::serve_incoming(router, incoming, shutdown).await?;
    Ok(())
}

struct TlsIncoming {
    incoming: TcpListenerStream,
    acceptor: TlsAcceptor,
    handshakes: JoinSet<Option<TlsStream<TcpStream>>>,
    listener_closed: bool,
}

impl TlsIncoming {
    fn new(incoming: TcpListenerStream, acceptor: TlsAcceptor) -> Self {
        Self {
            incoming,
            acceptor,
            handshakes: JoinSet::new(),
            listener_closed: false,
        }
    }
}

impl Stream for TlsIncoming {
    type Item = io::Result<TlsStream<TcpStream>>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        loop {
            while let Poll::Ready(Some(joined)) = this.handshakes.poll_join_next(cx) {
                match joined {
                    Ok(Some(stream)) => return Poll::Ready(Some(Ok(stream))),
                    Ok(None) => continue,
                    Err(error) => {
                        log::warn!("TLS handshake task failed: {error}");
                        continue;
                    }
                }
            }

            if !this.listener_closed {
                match Pin::new(&mut this.incoming).poll_next(cx) {
                    Poll::Ready(Some(Ok(tcp))) => {
                        let acceptor = this.acceptor.clone();
                        let peer = tcp.peer_addr().ok();
                        this.handshakes
                            .spawn(async move { handshake(acceptor, tcp, peer).await });
                        continue;
                    }
                    Poll::Ready(Some(Err(error))) => return Poll::Ready(Some(Err(error))),
                    Poll::Ready(None) => {
                        this.listener_closed = true;
                        if this.handshakes.is_empty() {
                            return Poll::Ready(None);
                        }
                        continue;
                    }
                    Poll::Pending => {}
                }
            } else if this.handshakes.is_empty() {
                return Poll::Ready(None);
            }

            return Poll::Pending;
        }
    }
}

async fn handshake(
    acceptor: TlsAcceptor,
    tcp: TcpStream,
    peer: Option<SocketAddr>,
) -> Option<TlsStream<TcpStream>> {
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await {
        Ok(Ok(stream)) => Some(stream),
        Ok(Err(error)) => {
            match peer {
                Some(peer) => log::warn!("TLS handshake from {peer} failed: {error}"),
                None => log::warn!("TLS handshake from <unknown> failed: {error}"),
            }
            None
        }
        Err(_) => {
            match peer {
                Some(peer) => log::warn!("TLS handshake from {peer} timed out"),
                None => log::warn!("TLS handshake from <unknown> timed out"),
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use server_conf::TlsConf;
    use std::{fs, net::Ipv4Addr, sync::Mutex};
    use tls_setup::{ServerName, client_connector, test_support::TestPki};
    use tokio::io::AsyncReadExt;
    use tonic::{
        service::Routes,
        transport::{ClientTlsConfig, Endpoint},
    };

    struct CaptureLogger {
        records: Mutex<Vec<(log::Level, String)>>,
    }

    impl log::Log for CaptureLogger {
        fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
            true
        }

        fn log(&self, record: &log::Record<'_>) {
            self.records
                .lock()
                .unwrap()
                .push((record.level(), record.args().to_string()));
        }

        fn flush(&self) {}
    }

    static CAPTURE_LOGGER: CaptureLogger = CaptureLogger {
        records: Mutex::new(Vec::new()),
    };

    fn install_capture_logger() {
        let _ = log::set_logger(&CAPTURE_LOGGER);
        log::set_max_level(log::LevelFilter::Warn);
        CAPTURE_LOGGER.records.lock().unwrap().clear();
    }

    #[tokio::test]
    async fn serve_tls_logs_mtls_rejection_with_peer_and_continues_serving() {
        install_capture_logger();

        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("ca.crt");
        let cert_path = dir.path().join("tls.crt");
        let key_path = dir.path().join("tls.key");

        let pki = TestPki::generate("localhost");
        fs::write(&ca_path, &pki.root_pem).unwrap();
        fs::write(&cert_path, pki.client_chain_pem()).unwrap();
        fs::write(&key_path, &pki.client_key_pem).unwrap();

        let config = ServerConf {
            tls: Some(TlsConf {
                ca: Some(ca_path.to_str().unwrap().to_owned()),
                cert: Some(cert_path.to_str().unwrap().to_owned()),
                key: Some(key_path.to_str().unwrap().to_owned()),
            }),
            tls_verify_host: Some(true),
            ..ServerConf::default()
        };

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (trigger, shutdown) = triggered::trigger();
        let router = Server::builder().add_routes(Routes::default());
        let server_task =
            tokio::spawn(async move { serve_tls(router, listener, &config, shutdown).await });

        // 1. Connect without a client certificate: handshake must be rejected and logged at warn with peer IP.
        let no_client_cert_tls = TlsConf {
            ca: Some(ca_path.to_str().unwrap().to_owned()),
            cert: None,
            key: None,
        };
        let connector = client_connector(&no_client_cert_tls, true).unwrap();
        let tcp = TcpStream::connect(addr).await.unwrap();
        let client_addr = tcp.local_addr().unwrap();
        let server_name = ServerName::try_from("client.internal").unwrap().to_owned();
        let rejected = tokio::time::timeout(Duration::from_secs(5), async {
            let mut stream = connector.connect(server_name, tcp).await?;
            let mut buf = [0u8; 1];
            stream.read(&mut buf).await.map(|_| ())
        })
        .await
        .unwrap();
        assert!(
            rejected.is_err(),
            "expected TLS 1.3 CertificateRequired rejection"
        );

        // Wait briefly for the server handshake task to record the warning.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let records = CAPTURE_LOGGER.records.lock().unwrap().clone();
        let expected_prefix = format!("TLS handshake from {client_addr} failed:");
        assert!(
            records
                .iter()
                .any(|(level, msg)| *level == log::Level::Warn && msg.starts_with(&expected_prefix)),
            "expected warn log starting with `{expected_prefix}`, got: {records:?}"
        );

        // 2. Subsequent valid mTLS connection must still succeed.
        let valid_mtls = Endpoint::from_shared(format!("https://{addr}"))
            .unwrap()
            .tls_config(
                ClientTlsConfig::new()
                    .domain_name("client.internal")
                    .ca_certificate(Certificate::from_pem(&pki.root_pem))
                    .identity(Identity::from_pem(
                        pki.client_chain_pem(),
                        &pki.client_key_pem,
                    )),
            )
            .unwrap();
        let connected = tokio::time::timeout(Duration::from_secs(5), valid_mtls.connect())
            .await
            .unwrap();
        assert!(
            connected.is_ok(),
            "valid mTLS connect failed: {connected:?}"
        );

        trigger.trigger();
        tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn serve_tls_falls_back_to_plaintext_without_tls_config() {
        let config = ServerConf::default();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (trigger, shutdown) = triggered::trigger();
        let router = Server::builder().add_routes(Routes::default());
        let server_task =
            tokio::spawn(async move { serve_tls(router, listener, &config, shutdown).await });

        let endpoint = Endpoint::from_shared(format!("http://{addr}")).unwrap();
        let connected = tokio::time::timeout(Duration::from_secs(5), endpoint.connect())
            .await
            .unwrap();
        assert!(connected.is_ok(), "plaintext connect failed: {connected:?}");

        trigger.trigger();
        tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
