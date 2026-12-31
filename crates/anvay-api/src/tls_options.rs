//! The settings for encrypted connections, of the server and of the check whether it is ready.

use std::error::Error;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anvay_api::{Tls, TlsError};
use clap::Args;
use tokio_rustls::rustls::crypto::aws_lc_rs::default_provider;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

const HEALTH_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Args)]
pub struct TlsOptions {
    /// Encrypts all requests with this certificate, a PEM file that also has those that it was
    /// signed with. Requests that are not encrypted are refused then. A new one needs a restart.
    #[arg(long, env = "ANVAY_TLS_CERT", requires = "tls_key")]
    tls_cert: Option<PathBuf>,
    /// The key of the certificate, a PEM file that only the server can read.
    #[arg(long, env = "ANVAY_TLS_KEY", requires = "tls_cert")]
    tls_key: Option<PathBuf>,
}

impl TlsOptions {
    pub fn read(&self) -> Result<Option<Tls>, TlsError> {
        let both = self.tls_cert.as_ref().zip(self.tls_key.as_ref());
        both.map(|(certificate, key)| Tls::read(certificate, key)).transpose()
    }
}

#[derive(Args)]
pub struct HealthOptions {
    /// The address given to `--listen`.
    #[arg(long, env = "ANVAY_LISTEN", default_value = "127.0.0.1:3141")]
    address: SocketAddr,
    /// For a server with `--tls-cert`: a PEM file with the certificates to trust. One that signed
    /// itself is trusted with its own file.
    #[arg(long, env = "ANVAY_HEALTH_CA_FILE")]
    ca_file: Option<PathBuf>,
    /// The name in the certificate, if it is not for the address.
    #[arg(long, env = "ANVAY_HEALTH_SERVER_NAME", requires = "ca_file")]
    server_name: Option<String>,
}

impl HealthOptions {
    pub fn check(self) -> Result<(), Box<dyn Error>> {
        let Self { mut address, ca_file, server_name } = self;
        // A server that listens on every address also listens on this machine's own.
        match address.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => address.set_ip(Ipv4Addr::LOCALHOST.into()),
            IpAddr::V6(ip) if ip.is_unspecified() => address.set_ip(Ipv6Addr::LOCALHOST.into()),
            _ => {}
        }
        let stream = TcpStream::connect_timeout(&address, HEALTH_TIMEOUT)?;
        stream.set_read_timeout(Some(HEALTH_TIMEOUT))?;
        stream.set_write_timeout(Some(HEALTH_TIMEOUT))?;
        let Some(ca_file) = ca_file else { return ask(stream, address) };
        let mut roots = RootCertStore::empty();
        for certificate in CertificateDer::pem_file_iter(ca_file)? {
            roots.add(certificate?)?;
        }
        let name = match server_name {
            Some(name) => ServerName::try_from(name)?,
            None => ServerName::from(address.ip()),
        };
        let config = ClientConfig::builder_with_provider(Arc::new(default_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        ask(StreamOwned::new(ClientConnection::new(Arc::new(config), name)?, stream), address)
    }
}

fn ask(mut stream: impl Read + Write, address: SocketAddr) -> Result<(), Box<dyn Error>> {
    write!(stream, "GET /v1/admin/ready HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n")?;
    stream.flush()?;
    let mut status = [0; 12];
    stream.read_exact(&mut status)?;
    if status == *b"HTTP/1.1 200" { Ok(()) } else { Err("the server is not ready".into()) }
}
