//! `http` with `tls`: a request over TLS, with an optional client certificate.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use bson::{Bson, Document, doc};
use http_body_util::{BodyExt, Empty};
use hyper_util::rt::TokioIo;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use super::http::response_document;
use super::{Run, StepFailure};
use crate::scenario::TlsFiles;

/// The CA of the test certificates.
const FIXTURE_CA: &str = "<fixtures>/certs/ca.pem";

impl Run<'_, '_> {
    /// `connectionRefused: true` when nothing accepts the TCP connection, and
    /// `tlsHandshakeFailure: true` when the connection fails before a response: with TLS 1.3 a
    /// refused client certificate surfaces only on the first read.
    pub(super) async fn https(
        &self,
        port: u16,
        method: reqwest::Method,
        path: &str,
        files: &TlsFiles,
    ) -> Result<Document, StepFailure> {
        let config = self.client_config(files)?;
        let Ok(tcp) = TcpStream::connect(("127.0.0.1", port)).await else {
            return Ok(doc! { "connectionRefused": true });
        };
        match request(config, tcp, method, path).await {
            Ok(document) => Ok(document),
            Err(e) => {
                tracing::debug!(error = %e, "https request failed");
                Ok(doc! { "tlsHandshakeFailure": true })
            }
        }
    }

    /// Whether a TLS server answers at `address`, checked with the fixture CA. Used as the start
    /// check when mongot serves gRPC over TLS.
    pub(super) async fn tls_handshake(&self, address: &str) -> bool {
        let files = TlsFiles {
            ca_file: Some(FIXTURE_CA.to_owned()),
            certificate_key_file: None,
        };
        let Ok(config) = self.client_config(&files) else {
            return false;
        };
        let Ok(tcp) = TcpStream::connect(address).await else {
            return false;
        };
        let name = ServerName::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST).into());
        TlsConnector::from(Arc::new(config))
            .connect(name, tcp)
            .await
            .is_ok()
    }

    /// Whether the rendered config serves gRPC over TLS.
    pub(super) fn grpc_uses_tls(&self) -> bool {
        let mode = self
            .config
            .get("server")
            .and_then(|s| s.get("grpc"))
            .and_then(|g| g.get("tls"))
            .and_then(|t| t.get("mode"))
            .and_then(serde_norway::Value::as_str);
        matches!(mode, Some(mode) if !mode.eq_ignore_ascii_case("disabled"))
    }

    fn client_config(&self, files: &TlsFiles) -> Result<ClientConfig, StepFailure> {
        let invalid = |e: &dyn std::fmt::Display| StepFailure::scenario(format!("tls: {e}"));
        let ca = files
            .ca_file
            .as_deref()
            .ok_or_else(|| StepFailure::scenario("http tls needs caFile"))?;
        let mut roots = RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(&self.fixture(ca)?) {
            roots
                .add(cert.map_err(|e| invalid(&e))?)
                .map_err(|e| invalid(&e))?;
        }
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let builder = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| invalid(&e))?
            .with_root_certificates(roots);
        match files.certificate_key_file.as_deref() {
            None => Ok(builder.with_no_client_auth()),
            Some(file) => {
                let pem = self.fixture(file)?;
                let chain = CertificateDer::pem_slice_iter(&pem)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| invalid(&e))?;
                let key = PrivateKeyDer::from_pem_slice(&pem).map_err(|e| invalid(&e))?;
                builder
                    .with_client_auth_cert(chain, key)
                    .map_err(|e| invalid(&e))
            }
        }
    }
}

/// The request failed after the TCP connection was made.
#[derive(Debug, thiserror::Error)]
enum RequestError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Http(#[from] hyper::Error),
    #[error(transparent)]
    Request(#[from] hyper::http::Error),
}

async fn request(
    config: ClientConfig,
    tcp: TcpStream,
    method: reqwest::Method,
    path: &str,
) -> Result<Document, RequestError> {
    // mongot's certificate names 127.0.0.1, where its ports are published.
    let name = ServerName::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST).into());
    let tls = TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls)).await?;
    let driver = tokio::spawn(connection);
    let request = hyper::Request::builder()
        .method(method.as_str())
        .uri(path)
        .header(hyper::header::HOST, "127.0.0.1")
        .body(Empty::<bytes::Bytes>::new())?;
    let response = sender.send_request(request).await?;
    let status = i64::from(response.status().as_u16());
    let headers: Document = response
        .headers()
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_owned(),
                Bson::String(String::from_utf8_lossy(v.as_bytes()).into_owned()),
            )
        })
        .collect();
    let body = response.into_body().collect().await?.to_bytes();
    driver.abort();
    Ok(response_document(
        status,
        headers,
        String::from_utf8_lossy(&body).into_owned(),
    ))
}
