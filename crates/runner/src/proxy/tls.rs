//! TLS for the proxy: it terminates mongot's TLS with the members' certificate and opens TLS to
//! the member itself. When mongot presents a client certificate, the proxy presents the same
//! one upstream, with the key from the fixtures, so x509 authentication reaches mongod.

use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::Arc;

use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio::net::TcpStream;
use tokio_rustls::{TlsAcceptor, TlsConnector};

/// The certificate mongod and the proxy serve.
const SERVER_PEM: &str = "mongod.pem";
const CA_PEM: &str = "ca.pem";
/// The first two bytes of a TLS handshake record: content type 22, major version 3.
const TLS_HANDSHAKE: [u8; 2] = [0x16, 0x03];

/// The proxy's TLS material, loaded from `fixtures/certs`.
pub struct ProxyTls {
    acceptor: TlsAcceptor,
    provider: Arc<CryptoProvider>,
    roots: Arc<RootCertStore>,
    /// Every unencrypted certificate and key of the fixtures, to present upstream the
    /// certificate mongot presented.
    identities: Vec<Identity>,
}

struct Identity {
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
}

/// The fixtures cannot serve as the proxy's TLS material.
#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("cannot read {path}: {source}")]
    Pem {
        path: String,
        source: rustls::pki_types::pem::Error,
    },
    #[error("cannot list {path}: {source}")]
    List {
        path: String,
        source: std::io::Error,
    },
    #[error(transparent)]
    Rustls(#[from] rustls::Error),
    #[error(transparent)]
    Verifier(#[from] rustls::server::VerifierBuilderError),
}

impl ProxyTls {
    pub fn load(certs: &Path) -> Result<Self, TlsError> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut roots = RootCertStore::empty();
        for cert in read_certs(&certs.join(CA_PEM))? {
            roots.add(cert)?;
        }
        let roots = Arc::new(roots);
        let server = read_identity(&certs.join(SERVER_PEM))?;
        let verifier =
            WebPkiClientVerifier::builder_with_provider(Arc::clone(&roots), Arc::clone(&provider))
                .allow_unauthenticated()
                .build()?;
        let config = ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()?
            .with_client_cert_verifier(verifier)
            .with_single_cert(server.chain, server.key)?;
        Ok(Self {
            acceptor: TlsAcceptor::from(Arc::new(config)),
            provider,
            roots,
            identities: read_identities(certs)?,
        })
    }

    pub fn acceptor(&self) -> &TlsAcceptor {
        &self.acceptor
    }

    /// Opens TLS to a member, presenting the fixture identity whose certificate is `peer`.
    pub async fn connect(
        &self,
        upstream: TcpStream,
        peer: Option<&CertificateDer<'_>>,
    ) -> std::io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
        let builder = ClientConfig::builder_with_provider(Arc::clone(&self.provider))
            .with_safe_default_protocol_versions()
            .map_err(std::io::Error::other)?
            .with_root_certificates(Arc::clone(&self.roots));
        let identity = peer.and_then(|peer| {
            self.identities
                .iter()
                .find(|i| i.chain.first() == Some(peer))
        });
        let config = match identity {
            Some(identity) => builder
                .with_client_auth_cert(identity.chain.clone(), identity.key.clone_key())
                .map_err(std::io::Error::other)?,
            None => builder.with_no_client_auth(),
        };
        // The members' certificate names 127.0.0.1, where their ports are published.
        let name = ServerName::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST).into());
        TlsConnector::from(Arc::new(config))
            .connect(name, upstream)
            .await
    }
}

/// Whether the client opened with a TLS handshake. mongod tells TLS from plain connections the
/// same way.
pub async fn starts_tls(client: &TcpStream) -> std::io::Result<bool> {
    let mut first = [0_u8; 2];
    loop {
        let read = client.peek(&mut first).await?;
        if read == 0 {
            return Ok(false);
        }
        if read >= first.len() {
            return Ok(first == TLS_HANDSHAKE);
        }
        tokio::task::yield_now().await;
    }
}

fn read_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    CertificateDer::pem_file_iter(path)
        .and_then(Iterator::collect)
        .map_err(|source| TlsError::Pem {
            path: path.display().to_string(),
            source,
        })
}

fn read_identity(path: &Path) -> Result<Identity, TlsError> {
    let key = PrivateKeyDer::from_pem_file(path).map_err(|source| TlsError::Pem {
        path: path.display().to_string(),
        source,
    })?;
    Ok(Identity {
        chain: read_certs(path)?,
        key,
    })
}

/// The `.pem` files of `certs` that hold a certificate and an unencrypted key.
fn read_identities(certs: &Path) -> Result<Vec<Identity>, TlsError> {
    let entries = std::fs::read_dir(certs).map_err(|source| TlsError::List {
        path: certs.display().to_string(),
        source,
    })?;
    Ok(entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "pem"))
        .filter_map(|path| read_identity(&path).ok())
        .filter(|identity| !identity.chain.is_empty())
        .collect())
}
