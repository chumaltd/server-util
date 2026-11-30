use std::error::Error;

use server_conf::ServerConf;
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};

/// Build a tonic server from the `[listen]` configuration.
///
/// With no TLS settings the server uses plaintext. TLS requires a PEM server
/// certificate and private key. Setting `tls_verify_host = true` also requires
/// a PEM client CA bundle and makes client certificates mandatory.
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
