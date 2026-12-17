mod message;

use std::{
    fmt,
    net::Ipv6Addr,
    sync::LazyLock,
    time::{Duration, Instant},
};

use deadpool::managed::{self, Metrics, RecycleError, RecycleResult};
use log::error;
use mail_send::{SmtpClient, SmtpClientBuilder};
use server_conf::{MailConf, SV_CONF, TlsConf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

pub use message::Mail;

const SUBMISSIONS_PORT: u16 = 465;
const DEFAULT_POOL_MAX: usize = 10;
const DEFAULT_POOL_IDLE_SECS: u64 = 60;
const DEFAULT_IO_TIMEOUT_SECS: u64 = 30;
const STARTUP_CHECK_TIMEOUT_SECS: u64 = 5;

/// Global SMTP connection pool initialized from `SV_CONF.mail`.
pub static SMTP_POOL: LazyLock<SmtpPool> = LazyLock::new(|| {
    let mail_conf = SV_CONF.mail.as_ref().expect("mail config is required");
    SmtpPool::from_conf(mail_conf).unwrap()
});

/// Verify connectivity to the configured SMTP server at startup without panicking on bad config.
pub async fn init() -> Result<(), SmtpError> {
    let mail_conf = SV_CONF
        .mail
        .as_ref()
        .ok_or_else(|| SmtpError::Config("mail config is not set".into()))?;
    SmtpPool::validate_conf(mail_conf)?;
    SMTP_POOL.check().await
}

/// Send an email through the global [`SMTP_POOL`].
pub async fn send(mail: Mail) -> Result<(), SmtpError> {
    SMTP_POOL.send(mail).await
}

#[derive(Debug)]
pub enum SmtpError {
    Config(String),
    Tls(tls_setup::TlsError),
    InvalidMessage(String),
    Pool(String),
    Transport(mail_send::Error),
}

impl fmt::Display for SmtpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(msg) => write!(f, "SMTP configuration error: {msg}"),
            Self::Tls(err) => write!(f, "SMTP TLS error: {err}"),
            Self::InvalidMessage(msg) => write!(f, "invalid email message: {msg}"),
            Self::Pool(msg) => write!(f, "SMTP pool error: {msg}"),
            Self::Transport(err) => write!(f, "SMTP transport error: {err}"),
        }
    }
}

impl std::error::Error for SmtpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Tls(err) => Some(err),
            Self::Transport(err) => Some(err),
            _ => None,
        }
    }
}

impl From<tls_setup::TlsError> for SmtpError {
    fn from(err: tls_setup::TlsError) -> Self {
        Self::Tls(err)
    }
}

impl From<mail_send::Error> for SmtpError {
    fn from(err: mail_send::Error) -> Self {
        Self::Transport(err)
    }
}

/// Pooled SMTPS client backed by `deadpool`, `mail-send`, and `tls-setup`.
///
/// Each new physical connection reloads the configured PEM files via `tls-setup`
/// so rotated certificates on disk are picked up without restarts.
pub struct SmtpPool {
    pool: managed::Pool<Manager>,
    default_from: String,
}

impl SmtpPool {
    fn validate_conf(
        mail_conf: &MailConf,
    ) -> Result<(TlsConf, Option<(String, String)>), SmtpError> {
        let tls = mail_conf.tls.clone().unwrap_or_default();
        tls_setup::validate_client_identity(&tls)?;

        let credentials = match (&mail_conf.api_user, &mail_conf.api_key) {
            (Some(user), Some(key)) => Some((user.clone(), key.clone())),
            (None, None) => None,
            _ => {
                return Err(SmtpError::Config(
                    "SMTP authentication requires both api_user and api_key".into(),
                ));
            }
        };

        Ok((tls, credentials))
    }

    pub fn from_conf(mail_conf: &MailConf) -> Result<Self, SmtpError> {
        let (tls, credentials) = Self::validate_conf(mail_conf)?;

        let max_size = mail_conf
            .pool_max
            .map(|n| n as usize)
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_POOL_MAX);
        let idle_timeout = Duration::from_secs(
            mail_conf
                .pool_idle
                .map_or(DEFAULT_POOL_IDLE_SECS, u64::from),
        );

        let manager = Manager {
            host: mail_conf.api_host.clone(),
            port: mail_conf.api_port.unwrap_or(SUBMISSIONS_PORT),
            tls,
            verify_host: mail_conf.tls_verify_host.unwrap_or(true),
            credentials,
            helo_host: mail_conf.sender_host.clone(),
            idle_timeout,
            io_timeout: Duration::from_secs(DEFAULT_IO_TIMEOUT_SECS),
        };

        let pool = managed::Pool::builder(manager)
            .max_size(max_size)
            .runtime(deadpool::Runtime::Tokio1)
            .build()
            .map_err(|err| SmtpError::Config(err.to_string()))?;

        Ok(Self {
            pool,
            default_from: mail_conf.from.clone(),
        })
    }

    /// Establish a pooled connection (TCP, TLS/mTLS, EHLO, AUTH) and verify it with `NOOP`.
    pub async fn check(&self) -> Result<(), SmtpError> {
        tokio::time::timeout(Duration::from_secs(STARTUP_CHECK_TIMEOUT_SECS), async {
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|err| SmtpError::Pool(err.to_string()))?;
            conn.in_flight = true;
            match conn.client.noop().await {
                Ok(()) => {
                    conn.in_flight = false;
                    conn.last_used = Instant::now();
                    Ok(())
                }
                Err(err) => {
                    let _ = managed::Object::take(conn);
                    Err(SmtpError::Transport(err))
                }
            }
        })
        .await
        .map_err(|_| SmtpError::Transport(mail_send::Error::Timeout))?
    }

    pub async fn send(&self, mail: Mail) -> Result<(), SmtpError> {
        let message = mail.into_smtp_message(&self.default_from)?;
        let mut conn = self.pool.get().await.map_err(|err| {
            error!("smtp_pool get: {err}");
            SmtpError::Pool(err.to_string())
        })?;

        conn.in_flight = true;
        let result = conn.client.send(message).await;
        match result {
            Ok(_) => {
                conn.in_flight = false;
                conn.last_used = Instant::now();
                Ok(())
            }
            Err(err) => {
                let _ = managed::Object::take(conn);
                error!("smtp_pool send: {err}");
                Err(SmtpError::Transport(err))
            }
        }
    }
}

struct PooledClient {
    client: SmtpClient<TlsStream<TcpStream>>,
    last_used: Instant,
    in_flight: bool,
}

struct Manager {
    host: String,
    port: u16,
    tls: TlsConf,
    verify_host: bool,
    credentials: Option<(String, String)>,
    helo_host: Option<String>,
    idle_timeout: Duration,
    io_timeout: Duration,
}

impl managed::Manager for Manager {
    type Type = PooledClient;
    type Error = SmtpError;

    async fn create(&self) -> Result<Self::Type, Self::Error> {
        let connector = tls_setup::client_connector(&self.tls, self.verify_host)?;
        let mut builder =
            SmtpClientBuilder::new_with_tls_connector(self.host.clone(), self.port, connector)
                .implicit_tls(true)
                .timeout(self.io_timeout);
        if self.host.parse::<Ipv6Addr>().is_ok() {
            builder.addr = format!("[{}]:{}", self.host, self.port);
        }
        if let Some((user, pass)) = &self.credentials {
            builder = builder.credentials((user.clone(), pass.clone()));
        }
        if let Some(helo_host) = &self.helo_host {
            builder = builder.helo_host(helo_host.clone());
        }
        let client = builder.connect().await?;
        Ok(PooledClient {
            client,
            last_used: Instant::now(),
            in_flight: false,
        })
    }

    async fn recycle(
        &self,
        conn: &mut Self::Type,
        _metrics: &Metrics,
    ) -> RecycleResult<Self::Error> {
        if conn.in_flight {
            return Err(RecycleError::message(
                "previous SMTP operation did not complete",
            ));
        }
        if conn.last_used.elapsed() > self.idle_timeout {
            return Err(RecycleError::message("SMTP idle timeout exceeded"));
        }
        conn.client
            .noop()
            .await
            .map_err(|err| RecycleError::Backend(SmtpError::Transport(err)))?;
        conn.last_used = Instant::now();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tls_setup::test_support::{CertificateDer, TestPki, TlsAcceptor};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    struct CapturedMail {
        peer_certs: Vec<CertificateDer<'static>>,
        mail_from: String,
        rcpt_to: Vec<String>,
    }

    async fn serve_one_smtps_message(
        listener: &TcpListener,
        acceptor: TlsAcceptor,
    ) -> CapturedMail {
        let (tcp, _) = listener.accept().await.unwrap();
        let tls = acceptor.accept(tcp).await.unwrap();
        let peer_certs = tls
            .get_ref()
            .1
            .peer_certificates()
            .unwrap()
            .iter()
            .cloned()
            .collect();

        let (reader, mut writer) = tokio::io::split(tls);
        let mut reader = BufReader::new(reader);
        writer
            .write_all(b"220 postfix.test ESMTP\r\n")
            .await
            .unwrap();

        let mut mail_from = String::new();
        let mut rcpt_to = Vec::new();
        let mut in_data = false;
        let mut line = String::new();

        while reader.read_line(&mut line).await.unwrap() > 0 {
            if in_data {
                if line == ".\r\n" {
                    writer
                        .write_all(b"250 2.0.0 Ok: queued as TEST123\r\n")
                        .await
                        .unwrap();
                    break;
                }
            } else if line.starts_with("EHLO ") {
                writer
                    .write_all(b"250-postfix.test\r\n250 SIZE 10240000\r\n")
                    .await
                    .unwrap();
            } else if let Some(rest) = line.strip_prefix("MAIL FROM:") {
                mail_from = rest.trim().to_owned();
                writer.write_all(b"250 2.1.0 Ok\r\n").await.unwrap();
            } else if let Some(rest) = line.strip_prefix("RCPT TO:") {
                rcpt_to.push(rest.trim().to_owned());
                writer.write_all(b"250 2.1.5 Ok\r\n").await.unwrap();
            } else if line == "DATA\r\n" {
                in_data = true;
                writer
                    .write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                    .await
                    .unwrap();
            } else if line == "NOOP\r\n" {
                writer.write_all(b"250 2.0.0 Ok\r\n").await.unwrap();
            } else if line == "QUIT\r\n" {
                writer.write_all(b"221 2.0.0 Bye\r\n").await.unwrap();
                break;
            } else {
                writer.write_all(b"250 Ok\r\n").await.unwrap();
            }
            line.clear();
        }

        CapturedMail {
            peer_certs,
            mail_from,
            rcpt_to,
        }
    }

    #[tokio::test]
    async fn sends_full_client_cert_chain_and_reloads_after_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("ca.crt");
        let cert_path = dir.path().join("tls.crt");
        let key_path = dir.path().join("tls.key");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let conf = MailConf {
            from: "App <noreply@example.com>".into(),
            admin_addr: "admin@example.com".into(),
            api_host: "localhost".into(),
            api_port: Some(port),
            api_user: None,
            api_key: None,
            pool_max: Some(1),
            // 0s idle timeout forces a fresh TLS handshake on the second send (testing rotation).
            pool_idle: Some(0),
            sender_host: Some("mailer.internal".into()),
            tls_verify_host: Some(true),
            tls: Some(TlsConf {
                ca: Some(ca_path.to_str().unwrap().into()),
                cert: Some(cert_path.to_str().unwrap().into()),
                key: Some(key_path.to_str().unwrap().into()),
            }),
        };

        let pool = SmtpPool::from_conf(&conf).unwrap();

        for round in 0..2 {
            let pki = TestPki::generate("localhost");
            pki.write_client_files(&ca_path, &cert_path, &key_path);

            let acceptor = pki.server_acceptor();
            let mail = Mail::new(format!("Round {round}"))
                .to("recipient@example.com")
                .text("hello");

            let (captured, send_res) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    serve_one_smtps_message(&listener, acceptor),
                    pool.send(mail)
                )
            })
            .await
            .unwrap();

            send_res.unwrap();
            assert_eq!(captured.peer_certs.len(), 2);
            assert_eq!(captured.peer_certs[0], pki.client_leaf_der);
            assert_eq!(captured.peer_certs[1], pki.intermediate_der);
            assert_eq!(captured.mail_from, "<noreply@example.com>");
            assert_eq!(captured.rcpt_to, vec!["<recipient@example.com>"]);

            // Sleep 1ms so `elapsed() > Duration::ZERO` triggers idle expiry for round 2.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn tls_verify_host_false_works_even_when_ca_is_configured() {
        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("ca.crt");
        let cert_path = dir.path().join("tls.crt");
        let key_path = dir.path().join("tls.key");

        let pki = TestPki::generate("postfix.internal");
        pki.write_client_files(&ca_path, &cert_path, &key_path);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let conf = MailConf {
            from: "noreply@example.com".into(),
            admin_addr: "admin@example.com".into(),
            api_host: "127.0.0.1".into(),
            api_port: Some(port),
            api_user: None,
            api_key: None,
            pool_max: Some(1),
            pool_idle: Some(60),
            sender_host: None,
            tls_verify_host: Some(false),
            tls: Some(TlsConf {
                ca: Some(ca_path.to_str().unwrap().into()),
                cert: Some(cert_path.to_str().unwrap().into()),
                key: Some(key_path.to_str().unwrap().into()),
            }),
        };

        let pool = SmtpPool::from_conf(&conf).unwrap();
        let acceptor = pki.server_acceptor();
        let mail = Mail::new("Host verify relaxed")
            .to("recipient@example.com")
            .html("<p>ok</p>");

        let (captured, send_res) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                serve_one_smtps_message(&listener, acceptor),
                pool.send(mail)
            )
        })
        .await
        .unwrap();

        send_res.unwrap();
        assert_eq!(captured.peer_certs.len(), 2);
    }

    #[tokio::test]
    async fn reuses_pooled_connection_with_noop_recycle() {
        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("ca.crt");
        let cert_path = dir.path().join("tls.crt");
        let key_path = dir.path().join("tls.key");

        let pki = TestPki::generate("localhost");
        pki.write_client_files(&ca_path, &cert_path, &key_path);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let conf = MailConf {
            from: "noreply@example.com".into(),
            admin_addr: "admin@example.com".into(),
            api_host: "localhost".into(),
            api_port: Some(port),
            api_user: None,
            api_key: None,
            pool_max: Some(1),
            pool_idle: Some(60),
            sender_host: None,
            tls_verify_host: Some(true),
            tls: Some(TlsConf {
                ca: Some(ca_path.to_str().unwrap().into()),
                cert: Some(cert_path.to_str().unwrap().into()),
                key: Some(key_path.to_str().unwrap().into()),
            }),
        };

        let pool = SmtpPool::from_conf(&conf).unwrap();
        let acceptor = pki.server_acceptor();

        let serve = async {
            let (tcp, _) = listener.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            let (reader, mut writer) = tokio::io::split(tls);
            let mut reader = BufReader::new(reader);
            writer
                .write_all(b"220 postfix.test ESMTP\r\n")
                .await
                .unwrap();

            let mut noop_count = 0usize;
            let mut message_count = 0usize;
            let mut in_data = false;
            let mut line = String::new();

            while reader.read_line(&mut line).await.unwrap() > 0 {
                if in_data {
                    if line == ".\r\n" {
                        in_data = false;
                        message_count += 1;
                        writer.write_all(b"250 2.0.0 Ok: queued\r\n").await.unwrap();
                        if message_count == 2 {
                            break;
                        }
                    }
                } else if line.starts_with("EHLO ") {
                    writer
                        .write_all(b"250-postfix.test\r\n250 SIZE 10240000\r\n")
                        .await
                        .unwrap();
                } else if line == "DATA\r\n" {
                    in_data = true;
                    writer.write_all(b"354 End data\r\n").await.unwrap();
                } else if line == "NOOP\r\n" {
                    noop_count += 1;
                    writer.write_all(b"250 2.0.0 Ok\r\n").await.unwrap();
                } else {
                    writer.write_all(b"250 Ok\r\n").await.unwrap();
                }
                line.clear();
            }

            (message_count, noop_count)
        };

        let send_two = async {
            pool.send(Mail::new("First").to("a@example.com").text("one"))
                .await
                .unwrap();
            pool.send(Mail::new("Second").to("b@example.com").text("two"))
                .await
                .unwrap();
        };

        let ((messages, noops), ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(serve, send_two)
        })
        .await
        .unwrap();

        assert_eq!(messages, 2);
        assert_eq!(noops, 1);
    }

    #[tokio::test]
    async fn evicts_broken_connection_immediately_on_send_error() {
        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("ca.crt");
        let cert_path = dir.path().join("tls.crt");
        let key_path = dir.path().join("tls.key");

        let pki = TestPki::generate("localhost");
        pki.write_client_files(&ca_path, &cert_path, &key_path);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let conf = MailConf {
            from: "noreply@example.com".into(),
            admin_addr: "admin@example.com".into(),
            api_host: "localhost".into(),
            api_port: Some(port),
            api_user: None,
            api_key: None,
            pool_max: Some(1),
            pool_idle: Some(60),
            sender_host: None,
            tls_verify_host: Some(true),
            tls: Some(TlsConf {
                ca: Some(ca_path.to_str().unwrap().into()),
                cert: Some(cert_path.to_str().unwrap().into()),
                key: Some(key_path.to_str().unwrap().into()),
            }),
        };

        let pool = SmtpPool::from_conf(&conf).unwrap();
        let acceptor = pki.server_acceptor();

        // First connection rejects MAIL FROM with 554; pool must evict it immediately.
        let reject_first = async {
            let (tcp, _) = listener.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            let (reader, mut writer) = tokio::io::split(tls);
            let mut reader = BufReader::new(reader);
            writer
                .write_all(b"220 postfix.test ESMTP\r\n")
                .await
                .unwrap();
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap() > 0 {
                if line.starts_with("EHLO ") {
                    writer
                        .write_all(b"250-postfix.test\r\n250 SIZE 10240000\r\n")
                        .await
                        .unwrap();
                } else if line.starts_with("MAIL FROM:") {
                    writer.write_all(b"554 5.7.1 Rejected\r\n").await.unwrap();
                    break;
                }
                line.clear();
            }
        };

        let ((), first_res) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                reject_first,
                pool.send(Mail::new("First").to("a@example.com").text("one"))
            )
        })
        .await
        .unwrap();
        assert!(matches!(first_res, Err(SmtpError::Transport(_))));
        assert_eq!(pool.pool.status().size, 0);

        // Next send opens a fresh connection and succeeds.
        let (captured, second_res) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                serve_one_smtps_message(&listener, acceptor),
                pool.send(Mail::new("Second").to("b@example.com").text("two"))
            )
        })
        .await
        .unwrap();
        second_res.unwrap();
        assert_eq!(captured.rcpt_to, vec!["<b@example.com>"]);
    }

    #[test]
    fn rejects_partial_smtp_credentials() {
        let base = MailConf {
            from: "noreply@example.com".into(),
            admin_addr: "admin@example.com".into(),
            api_host: "localhost".into(),
            api_port: None,
            api_user: None,
            api_key: None,
            pool_max: None,
            pool_idle: None,
            sender_host: None,
            tls_verify_host: None,
            tls: None,
        };

        assert!(SmtpPool::from_conf(&base).is_ok());
        assert!(
            SmtpPool::from_conf(&MailConf {
                api_user: Some("user".into()),
                api_key: Some("secret".into()),
                ..base.clone()
            })
            .is_ok()
        );
        assert!(matches!(
            SmtpPool::from_conf(&MailConf {
                api_user: Some("user".into()),
                ..base.clone()
            }),
            Err(SmtpError::Config(_))
        ));
        assert!(matches!(
            SmtpPool::from_conf(&MailConf {
                api_key: Some("secret".into()),
                ..base
            }),
            Err(SmtpError::Config(_))
        ));
    }

    #[tokio::test]
    async fn check_verifies_mtls_and_warms_pool_connection() {
        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("ca.crt");
        let cert_path = dir.path().join("tls.crt");
        let key_path = dir.path().join("tls.key");

        let pki = TestPki::generate("localhost");
        pki.write_client_files(&ca_path, &cert_path, &key_path);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let conf = MailConf {
            from: "noreply@example.com".into(),
            admin_addr: "admin@example.com".into(),
            api_host: "localhost".into(),
            api_port: Some(port),
            api_user: None,
            api_key: None,
            pool_max: Some(1),
            pool_idle: Some(60),
            sender_host: None,
            tls_verify_host: Some(true),
            tls: Some(TlsConf {
                ca: Some(ca_path.to_str().unwrap().into()),
                cert: Some(cert_path.to_str().unwrap().into()),
                key: Some(key_path.to_str().unwrap().into()),
            }),
        };

        let pool = SmtpPool::from_conf(&conf).unwrap();
        let acceptor = pki.server_acceptor();

        let serve = async {
            let (tcp, _) = listener.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            let peer = tls.get_ref().1.peer_certificates().unwrap();
            assert_eq!(peer.len(), 2);

            let (reader, mut writer) = tokio::io::split(tls);
            let mut reader = BufReader::new(reader);
            writer
                .write_all(b"220 postfix.test ESMTP\r\n")
                .await
                .unwrap();

            let mut noop_count = 0usize;
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap() > 0 {
                if line.starts_with("EHLO ") {
                    writer
                        .write_all(b"250-postfix.test\r\n250 SIZE 10240000\r\n")
                        .await
                        .unwrap();
                } else if line == "NOOP\r\n" {
                    noop_count += 1;
                    writer.write_all(b"250 2.0.0 Ok\r\n").await.unwrap();
                    break;
                }
                line.clear();
            }
            noop_count
        };

        let (noops, check_res) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(serve, pool.check())
        })
        .await
        .unwrap();

        check_res.unwrap();
        assert_eq!(noops, 1);
        assert_eq!(pool.pool.status().size, 1);
    }
}
