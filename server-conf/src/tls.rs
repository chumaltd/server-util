use std::{fs, io};

use crate::ServerConf;

/// PEM material for an incoming TLS connection.
pub struct ListenTlsPem {
    pub cert: Vec<u8>,
    pub key: Vec<u8>,
    /// When present, clients must authenticate against this CA bundle.
    pub client_ca: Option<Vec<u8>>,
}

impl ServerConf {
    /// Load the listener's PEM files. Returns None for a plaintext listener.
    pub fn load_tls_pem(&self) -> io::Result<Option<ListenTlsPem>> {
        let require_client_cert = self.tls_verify_host == Some(true);
        let Some(tls) = &self.tls else {
            if require_client_cert {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "listen.tls is required when listen.tls_verify_host is true",
                ));
            }
            return Ok(None);
        };

        let cert = read_pem("listen.tls.cert", tls.cert.as_deref())?;
        let key = read_pem("listen.tls.key", tls.key.as_deref())?;
        let client_ca = if require_client_cert {
            Some(read_pem("listen.tls.ca", tls.ca.as_deref())?)
        } else {
            None
        };
        Ok(Some(ListenTlsPem { cert, key, client_ca }))
    }
}

fn read_pem(field: &str, path: Option<&str>) -> io::Result<Vec<u8>> {
    let path = path.filter(|path| !path.is_empty()).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, format!("{field} is required"))
    })?;
    fs::read(path).map_err(|error| {
        io::Error::new(error.kind(), format!("failed to read {field} ({path}): {error}"))
    })
}
