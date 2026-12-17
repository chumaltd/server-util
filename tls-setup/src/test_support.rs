//! Three-tier PKI fixtures (Root CA -> Intermediate CA -> Leaf) for mTLS tests.

use std::{fs, path::Path, sync::Arc};

use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
pub use rustls::pki_types::CertificateDer;
use rustls::{
    RootCertStore, ServerConfig, crypto::aws_lc_rs, pki_types::PrivatePkcs8KeyDer,
    server::WebPkiClientVerifier,
};
pub use tokio_rustls::TlsAcceptor;

/// Self-contained Root -> Intermediate -> Server/Client PKI for mTLS testing.
pub struct TestPki {
    pub root_pem: String,
    pub root_der: CertificateDer<'static>,
    pub intermediate_pem: String,
    pub intermediate_der: CertificateDer<'static>,
    pub server_cert_der: CertificateDer<'static>,
    pub server_key_der: PrivatePkcs8KeyDer<'static>,
    pub client_leaf_pem: String,
    pub client_leaf_der: CertificateDer<'static>,
    pub client_key_pem: String,
}

impl TestPki {
    /// Generate a fresh Root CA, Intermediate CA, server certificate for `server_san`,
    /// and client certificate signed by the intermediate CA.
    pub fn generate(server_san: &str) -> Self {
        let mut root_params = CertificateParams::default();
        root_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let root = CertifiedIssuer::self_signed(root_params, KeyPair::generate().unwrap()).unwrap();

        let mut inter_params = CertificateParams::default();
        inter_params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        let inter =
            CertifiedIssuer::signed_by(inter_params, KeyPair::generate().unwrap(), &root).unwrap();

        let server_key = KeyPair::generate().unwrap();
        let server_cert = CertificateParams::new(vec![server_san.into()])
            .unwrap()
            .signed_by(&server_key, &inter)
            .unwrap();

        let client_key = KeyPair::generate().unwrap();
        let client_cert = CertificateParams::new(vec!["client.internal".into()])
            .unwrap()
            .signed_by(&client_key, &inter)
            .unwrap();

        Self {
            root_pem: root.pem(),
            root_der: root.der().clone(),
            intermediate_pem: inter.pem(),
            intermediate_der: inter.der().clone(),
            server_cert_der: server_cert.der().clone(),
            server_key_der: PrivatePkcs8KeyDer::from(server_key.serialize_der()),
            client_leaf_pem: client_cert.pem(),
            client_leaf_der: client_cert.der().clone(),
            client_key_pem: client_key.serialize_pem(),
        }
    }

    /// Client PEM bundle containing the leaf certificate followed by the intermediate CA.
    pub fn client_chain_pem(&self) -> String {
        format!("{}{}", self.client_leaf_pem, self.intermediate_pem)
    }

    /// Write `ca`, full client certificate chain, and client private key PEM files.
    pub fn write_client_files(&self, ca_path: &Path, cert_path: &Path, key_path: &Path) {
        fs::write(ca_path, &self.root_pem).unwrap();
        fs::write(cert_path, self.client_chain_pem()).unwrap();
        fs::write(key_path, &self.client_key_pem).unwrap();
    }

    /// Build a mTLS [`TlsAcceptor`] that trusts only the Root CA (requiring clients to
    /// present the intermediate certificate) and serves the server leaf + intermediate chain.
    pub fn server_acceptor(&self) -> TlsAcceptor {
        let mut roots = RootCertStore::empty();
        roots.add(self.root_der.clone()).unwrap();
        let provider = Arc::new(aws_lc_rs::default_provider());
        let verifier =
            WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                .build()
                .unwrap();
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_client_cert_verifier(verifier)
            .with_single_cert(
                vec![self.server_cert_der.clone(), self.intermediate_der.clone()],
                self.server_key_der.clone_key().into(),
            )
            .unwrap();
        TlsAcceptor::from(Arc::new(config))
    }
}
