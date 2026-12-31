//! Encrypted connections, so that a server needs no proxy in front of it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::net::TcpStream;
use tokio_rustls::rustls::crypto::aws_lc_rs::default_provider;
use tokio_rustls::rustls::pki_types::pem::{Error as PemError, PemObject};
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::{Error as RustlsError, ServerConfig};
use tokio_rustls::{Accept, TlsAcceptor};

/// Why a server cannot use its certificate. It never has anything of the key.
#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("the file {0} cannot be read as PEM: {1}")]
    File(PathBuf, String),
    #[error("the file {0} has no certificate")]
    Empty(PathBuf),
    #[error("the certificate cannot be used with this key: {0}")]
    Pair(#[from] RustlsError),
}

/// A certificate and its key. They are read once, so a new certificate needs a restart.
#[derive(Clone)]
pub struct Tls(TlsAcceptor);

impl Tls {
    /// Reads a certificate, with those that it was signed with after it, and its key.
    ///
    /// # Errors
    /// Fails if a file cannot be read, or the two do not belong together.
    pub fn read(certificate: &Path, key: &Path) -> Result<Self, TlsError> {
        let failed = |path: &Path| {
            let path = path.to_owned();
            move |error: PemError| TlsError::File(path, error.to_string())
        };
        let chain = CertificateDer::pem_file_iter(certificate)
            .and_then(Iterator::collect::<Result<Vec<_>, _>>)
            .map_err(failed(certificate))?;
        if chain.is_empty() {
            return Err(TlsError::Empty(certificate.to_owned()));
        }
        let key = PrivateKeyDer::from_pem_file(key).map_err(failed(key))?;
        // Named, since a program with several providers has no default one.
        let mut config = ServerConfig::builder_with_provider(Arc::new(default_provider()))
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(chain, key)?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self(TlsAcceptor::from(Arc::new(config))))
    }

    pub(crate) fn accept(&self, stream: TcpStream) -> Accept<TcpStream> {
        self.0.accept(stream)
    }
}
