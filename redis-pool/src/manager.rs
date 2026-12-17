use std::{
    io,
    ops::{Deref, DerefMut},
    time::Duration,
};

use deadpool::managed::{self, Metrics, RecycleResult};
use redis::{
    AsyncConnectionConfig, Cmd, ConnectionAddr, ConnectionInfo, ErrorKind, IntoConnectionInfo,
    Pipeline, RedisError, RedisFuture, RedisResult, Value,
    aio::{ConnectionLike, MultiplexedConnection},
};
use server_conf::TlsConf;
use tls_setup::ServerName;
use tokio::net::TcpStream;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Connection(managed::Object<Manager>);

impl Connection {
    pub fn take(connection: Self) -> MultiplexedConnection {
        managed::Object::take(connection.0)
    }
}

impl From<managed::Object<Manager>> for Connection {
    fn from(object: managed::Object<Manager>) -> Self {
        Self(object)
    }
}

impl Deref for Connection {
    type Target = MultiplexedConnection;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Connection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl AsRef<MultiplexedConnection> for Connection {
    fn as_ref(&self) -> &MultiplexedConnection {
        self
    }
}

impl AsMut<MultiplexedConnection> for Connection {
    fn as_mut(&mut self) -> &mut MultiplexedConnection {
        self
    }
}

impl ConnectionLike for Connection {
    fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
        self.0.req_packed_command(cmd)
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        pipeline: &'a Pipeline,
        offset: usize,
        count: usize,
    ) -> RedisFuture<'a, Vec<Value>> {
        self.0.req_packed_commands(pipeline, offset, count)
    }

    fn get_db(&self) -> i64 {
        self.0.get_db()
    }
}

pub struct Manager {
    inner: deadpool_redis::Manager,
    tls: Option<TlsConnection>,
}

impl Manager {
    pub(crate) fn new(url: &str, tls: Option<&TlsConf>, verify_host: bool) -> RedisResult<Self> {
        let info = url.into_connection_info()?;
        let tls = match tls {
            Some(paths) => Some(TlsConnection::new(info.clone(), paths, verify_host)?),
            None if matches!(info.addr(), ConnectionAddr::TcpTls { .. }) => {
                return Err((ErrorKind::InvalidClientConfig, "rediss requires redis.tls").into());
            }
            None => None,
        };
        Ok(Self {
            inner: deadpool_redis::Manager::new(info)?,
            tls,
        })
    }
}

impl managed::Manager for Manager {
    type Type = MultiplexedConnection;
    type Error = RedisError;

    async fn create(&self) -> RedisResult<Self::Type> {
        match &self.tls {
            Some(tls) => tls.connect().await,
            None => self.inner.create().await,
        }
    }

    async fn recycle(
        &self,
        conn: &mut Self::Type,
        metrics: &Metrics,
    ) -> RecycleResult<Self::Error> {
        self.inner.recycle(conn, metrics).await
    }
}

struct TlsConnection {
    host: String,
    port: u16,
    info: ConnectionInfo,
    paths: TlsConf,
    verify_host: bool,
    connect_timeout: Duration,
}

impl TlsConnection {
    fn new(info: ConnectionInfo, paths: &TlsConf, verify_host: bool) -> RedisResult<Self> {
        tls_setup::validate_client_identity(paths).map_err(|error| {
            RedisError::from((
                ErrorKind::InvalidClientConfig,
                "invalid redis.tls",
                error.to_string(),
            ))
        })?;
        let (host, port) = match info.addr() {
            ConnectionAddr::Tcp(host, port) | ConnectionAddr::TcpTls { host, port, .. } => {
                (host.clone(), *port)
            }
            _ => {
                return Err((
                    ErrorKind::InvalidClientConfig,
                    "redis.tls requires a TCP URL",
                )
                    .into());
            }
        };
        Ok(Self {
            host,
            port,
            info,
            paths: paths.clone(),
            verify_host,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
        })
    }

    async fn connect(&self) -> RedisResult<MultiplexedConnection> {
        let connector =
            tls_setup::client_connector(&self.paths, self.verify_host).map_err(|error| {
                RedisError::from((
                    ErrorKind::InvalidClientConfig,
                    "cannot configure Redis TLS",
                    error.to_string(),
                ))
            })?;
        let server_name = ServerName::try_from(self.host.clone()).map_err(|error| {
            RedisError::from((
                ErrorKind::InvalidClientConfig,
                "invalid Redis TLS server name",
                error.to_string(),
            ))
        })?;
        let (conn, driver) = tokio::time::timeout(self.connect_timeout, async {
            let tcp = TcpStream::connect((self.host.as_str(), self.port)).await?;
            let tls = connector.connect(server_name, tcp).await?;
            MultiplexedConnection::new_with_config(
                self.info.redis_settings(),
                tls,
                AsyncConnectionConfig::default(),
            )
            .await
        })
        .await
        .map_err(|_| {
            RedisError::from(io::Error::new(
                io::ErrorKind::TimedOut,
                "Redis TLS connection timed out",
            ))
        })??;
        tokio::spawn(driver);
        Ok(conn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tls_setup::test_support::TestPki;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[tokio::test]
    async fn pool_reloads_mutual_tls_full_chain_on_new_connections() {
        let listener = TcpListener::bind("[::1]:0").await.unwrap();
        let url = format!("redis://{}", listener.local_addr().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let ca_file = dir.path().join("ca.crt");
        let cert_file = dir.path().join("tls.crt");
        let key_file = dir.path().join("tls.key");
        let mut manager = Manager::new(
            &url,
            Some(&TlsConf {
                ca: Some(ca_file.to_str().unwrap().into()),
                cert: Some(cert_file.to_str().unwrap().into()),
                key: Some(key_file.to_str().unwrap().into()),
            }),
            true,
        )
        .unwrap();
        let tls = manager.tls.as_mut().unwrap();
        let settings = tls.info.redis_settings().clone().set_skip_set_lib_name();
        tls.info = tls.info.clone().set_redis_settings(settings);
        let pool = crate::Pool::builder(manager)
            .runtime(deadpool_redis::Runtime::Tokio1)
            .max_size(1)
            .build()
            .unwrap();

        for _ in 0..2 {
            let pki = TestPki::generate("::1");
            pki.write_client_files(&ca_file, &cert_file, &key_file);

            let acceptor = pki.server_acceptor();
            let serve = async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = acceptor.accept(stream).await.unwrap();
                let peer = stream.get_ref().1.peer_certificates().unwrap();
                assert_eq!(peer, &[pki.client_leaf_der, pki.intermediate_der]);
                let mut request = [0; 14];
                stream.read_exact(&mut request).await.unwrap();
                assert_eq!(&request, b"*1\r\n$4\r\nPING\r\n");
                stream.write_all(b"+PONG\r\n").await.unwrap();
            };
            let ping = async {
                let mut conn = pool.get().await.unwrap();
                let pong: String = redis::cmd("PING").query_async(&mut conn).await.unwrap();
                assert_eq!(pong, "PONG");
                drop(Connection::take(conn));
            };
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(serve, ping);
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn verify_host_false_allows_mismatched_hostname_with_trusted_ca() {
        let listener = TcpListener::bind("[::1]:0").await.unwrap();
        let url = format!("redis://{}", listener.local_addr().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let ca_file = dir.path().join("ca.crt");
        let cert_file = dir.path().join("tls.crt");
        let key_file = dir.path().join("tls.key");

        let pki = TestPki::generate("redis.internal");
        pki.write_client_files(&ca_file, &cert_file, &key_file);

        let mut manager = Manager::new(
            &url,
            Some(&TlsConf {
                ca: Some(ca_file.to_str().unwrap().into()),
                cert: Some(cert_file.to_str().unwrap().into()),
                key: Some(key_file.to_str().unwrap().into()),
            }),
            false,
        )
        .unwrap();
        let tls = manager.tls.as_mut().unwrap();
        let settings = tls.info.redis_settings().clone().set_skip_set_lib_name();
        tls.info = tls.info.clone().set_redis_settings(settings);
        let pool = crate::Pool::builder(manager)
            .runtime(deadpool_redis::Runtime::Tokio1)
            .max_size(1)
            .build()
            .unwrap();

        let acceptor = pki.server_acceptor();
        let serve = async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = acceptor.accept(stream).await.unwrap();
            let mut request = [0; 14];
            stream.read_exact(&mut request).await.unwrap();
            assert_eq!(&request, b"*1\r\n$4\r\nPING\r\n");
            stream.write_all(b"+PONG\r\n").await.unwrap();
        };
        let ping = async {
            let mut conn = pool.get().await.unwrap();
            let pong: String = redis::cmd("PING").query_async(&mut conn).await.unwrap();
            assert_eq!(pong, "PONG");
            drop(Connection::take(conn));
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(serve, ping);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn tls_connect_times_out_when_server_stalls() {
        let listener = TcpListener::bind("[::1]:0").await.unwrap();
        let url = format!("redis://{}", listener.local_addr().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let ca_file = dir.path().join("ca.crt");
        let cert_file = dir.path().join("tls.crt");
        let key_file = dir.path().join("tls.key");

        let pki = TestPki::generate("::1");
        pki.write_client_files(&ca_file, &cert_file, &key_file);

        let mut manager = Manager::new(
            &url,
            Some(&TlsConf {
                ca: Some(ca_file.to_str().unwrap().into()),
                cert: Some(cert_file.to_str().unwrap().into()),
                key: Some(key_file.to_str().unwrap().into()),
            }),
            true,
        )
        .unwrap();
        manager.tls.as_mut().unwrap().connect_timeout = Duration::from_millis(100);
        let pool = crate::Pool::builder(manager)
            .runtime(deadpool_redis::Runtime::Tokio1)
            .max_size(1)
            .build()
            .unwrap();

        let stall_server = async {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
        };

        let result = tokio::select! {
            res = pool.get() => res,
            () = stall_server => panic!("server stall elapsed before connect timeout"),
        };
        assert!(result.is_err());
    }
}
