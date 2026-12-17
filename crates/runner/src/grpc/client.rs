use std::collections::HashMap;
use std::time::Duration;

use bson::{Bson, Document};
use bytes::Bytes;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::ReceiverStream;
use tonic::codegen::http::uri::PathAndQuery;
use tonic::metadata::{
    AsciiMetadataValue, BinaryMetadataKey, BinaryMetadataValue, MetadataKey, MetadataMap,
};
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity};
use tonic::{Request, Response, Status, Streaming};
use tonic_health::pb::HealthCheckRequest;
use tonic_health::pb::health_client::HealthClient;

use super::codec::RawCodec;

/// The largest message the client sends or accepts: above mongot's 48,000,000-byte limit, so
/// the server, not the client, decides about large messages.
const MAX_MESSAGE: usize = 64 * 1024 * 1024;

/// A connection to mongot's gRPC port, with one channel per set of [`ChannelOptions`]. Clones
/// share the channels that exist when they are made.
#[derive(Clone)]
pub struct GrpcClient {
    address: String,
    channels: HashMap<ChannelOptions, Channel>,
    timeout: Duration,
}

/// What a channel is opened with besides the address.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ChannelOptions {
    /// The `:authority` pseudo-header instead of the address.
    pub authority: Option<String>,
    pub tls: Option<ClientTls>,
}

/// TLS for a channel: the CA that signs mongot's certificate, and an optional client
/// certificate with its key, all PEM.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ClientTls {
    pub ca: Vec<u8>,
    pub identity: Option<Vec<u8>>,
}

/// A client call that could not be made or did not answer in time.
#[derive(Debug, thiserror::Error)]
pub enum GrpcError {
    #[error("invalid endpoint or authority {0}: {1}")]
    Endpoint(String, tonic::transport::Error),
    #[error("invalid method path `{0}`")]
    Path(String),
    #[error("invalid request header `{0}`")]
    Header(String),
    #[error("no reply within {0:?}")]
    Timeout(Duration),
    #[error("the stream is closed")]
    StreamClosed,
    #[error("the call task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

/// How a call ended: its status code, message and the metadata that came with it.
#[derive(Debug, Clone)]
pub struct ClosedStatus {
    pub code: tonic::Code,
    pub message: String,
    pub metadata: Document,
}

/// What the next read of a stream returned.
#[derive(Debug, Clone)]
pub enum Received {
    Message { bytes: Bytes, headers: Document },
    Closed(ClosedStatus),
}

/// The reply of a unary call.
#[derive(Debug, Clone)]
pub enum UnaryReply {
    Message { bytes: Bytes, headers: Document },
    Failed(ClosedStatus),
}

/// One bidi stream, opened by its first message.
pub struct CallStream {
    sender: Option<mpsc::Sender<Bytes>>,
    state: StreamState,
    timeout: Duration,
}

enum StreamState {
    Opening(JoinHandle<Result<Response<Streaming<Bytes>>, Status>>),
    Open {
        headers: Document,
        streaming: Streaming<Bytes>,
    },
    Closed(ClosedStatus),
}

impl GrpcClient {
    pub fn new(address: String, timeout: Duration) -> Self {
        Self {
            address,
            channels: HashMap::new(),
            timeout,
        }
    }

    /// Creates the channel for `options` now, so clones made afterwards share its connection.
    pub fn connect(&mut self, options: &ChannelOptions) -> Result<(), GrpcError> {
        self.channel(options).map(drop)
    }

    /// Opens a bidi stream and sends its first message without waiting for a reply.
    pub fn open(
        &mut self,
        path: &str,
        headers: &[(String, String)],
        options: &ChannelOptions,
        first: Bytes,
    ) -> Result<CallStream, GrpcError> {
        let channel = self.channel(options)?;
        let path = parse_path(path)?;
        let (sender, receiver) = mpsc::channel(16);
        sender
            .try_send(first)
            .map_err(|_full| GrpcError::StreamClosed)?;
        let mut request = Request::new(ReceiverStream::new(receiver));
        add_headers(request.metadata_mut(), headers)?;
        let call = tokio::spawn(async move {
            let mut grpc = tonic::client::Grpc::new(channel)
                .max_decoding_message_size(MAX_MESSAGE)
                .max_encoding_message_size(MAX_MESSAGE);
            grpc.ready()
                .await
                .map_err(|e| Status::unavailable(e.to_string()))?;
            grpc.streaming(request, path, RawCodec).await
        });
        Ok(CallStream {
            sender: Some(sender),
            state: StreamState::Opening(call),
            timeout: self.timeout,
        })
    }

    /// Makes a unary call.
    pub async fn unary(
        &mut self,
        path: &str,
        headers: &[(String, String)],
        options: &ChannelOptions,
        message: Bytes,
    ) -> Result<UnaryReply, GrpcError> {
        let channel = self.channel(options)?;
        let path = parse_path(path)?;
        let mut request = Request::new(message);
        add_headers(request.metadata_mut(), headers)?;
        let call = async move {
            let mut grpc = tonic::client::Grpc::new(channel)
                .max_decoding_message_size(MAX_MESSAGE)
                .max_encoding_message_size(MAX_MESSAGE);
            grpc.ready()
                .await
                .map_err(|e| Status::unavailable(e.to_string()))?;
            grpc.unary(request, path, RawCodec).await
        };
        match tokio::time::timeout(self.timeout, call).await {
            Err(_elapsed) => Err(GrpcError::Timeout(self.timeout)),
            Ok(Ok(response)) => Ok(UnaryReply::Message {
                headers: metadata_document(response.metadata()),
                bytes: response.into_inner(),
            }),
            Ok(Err(status)) => Ok(UnaryReply::Failed(closed(&status))),
        }
    }

    /// Calls `grpc.health.v1.Health/Check`. Returns the status name or the failure.
    pub async fn health(
        &mut self,
        headers: &[(String, String)],
        service: &str,
    ) -> Result<Result<String, ClosedStatus>, GrpcError> {
        let mut client = HealthClient::new(self.channel(&ChannelOptions::default())?);
        let mut request = Request::new(HealthCheckRequest {
            service: service.to_owned(),
        });
        add_headers(request.metadata_mut(), headers)?;
        match tokio::time::timeout(self.timeout, client.check(request)).await {
            Err(_elapsed) => Err(GrpcError::Timeout(self.timeout)),
            Ok(Ok(response)) => Ok(Ok(response.into_inner().status().as_str_name().to_owned())),
            Ok(Err(status)) => Ok(Err(closed(&status))),
        }
    }

    fn channel(&mut self, options: &ChannelOptions) -> Result<Channel, GrpcError> {
        if let Some(channel) = self.channels.get(options) {
            return Ok(channel.clone());
        }
        let scheme = if options.tls.is_some() {
            "https"
        } else {
            "http"
        };
        let url = format!("{scheme}://{}", self.address);
        let mut endpoint = Endpoint::from_shared(url.clone())
            .map_err(|e| GrpcError::Endpoint(url.clone(), e))?
            .connect_timeout(self.timeout);
        if let Some(authority) = &options.authority {
            let origin = format!("{scheme}://{authority}");
            let uri = origin
                .parse()
                .map_err(|_invalid| GrpcError::Header(format!(":authority {authority}")))?;
            endpoint = endpoint.origin(uri);
        }
        if let Some(tls) = &options.tls {
            let mut config = ClientTlsConfig::new().ca_certificate(Certificate::from_pem(&tls.ca));
            if let Some(identity) = &tls.identity {
                config = config.identity(Identity::from_pem(identity, identity));
            }
            endpoint = endpoint
                .tls_config(config)
                .map_err(|e| GrpcError::Endpoint(url.clone(), e))?;
        }
        let channel = endpoint.connect_lazy();
        self.channels.insert(options.clone(), channel.clone());
        Ok(channel)
    }
}

/// Dropping a stream cancels it: the server sees RST_STREAM even before its reply headers came.
impl Drop for CallStream {
    fn drop(&mut self) {
        match &self.state {
            StreamState::Opening(call) => call.abort(),
            StreamState::Open { .. } | StreamState::Closed(_) => {}
        }
    }
}

impl CallStream {
    /// Whether the call has ended with a status; a closed call takes no more messages.
    pub fn is_closed(&self) -> bool {
        matches!(self.state, StreamState::Closed(_))
    }

    /// Sends one more message on the stream.
    pub fn send(&mut self, message: Bytes) -> Result<(), GrpcError> {
        self.sender
            .as_ref()
            .ok_or(GrpcError::StreamClosed)?
            .try_send(message)
            .map_err(|_closed| GrpcError::StreamClosed)
    }

    /// Ends the client side of the stream.
    pub fn half_close(&mut self) {
        self.sender = None;
    }

    /// Waits for the next message or for the end of the stream.
    pub async fn next(&mut self) -> Result<Received, GrpcError> {
        if let StreamState::Opening(call) = &mut self.state {
            let opened = match tokio::time::timeout(self.timeout, call).await {
                Err(_elapsed) => return Err(GrpcError::Timeout(self.timeout)),
                Ok(joined) => joined?,
            };
            self.state = match opened {
                Ok(response) => StreamState::Open {
                    headers: metadata_document(response.metadata()),
                    streaming: response.into_inner(),
                },
                Err(status) => StreamState::Closed(closed(&status)),
            };
        }
        match &mut self.state {
            StreamState::Opening(_) => Err(GrpcError::StreamClosed),
            StreamState::Closed(status) => Ok(Received::Closed(status.clone())),
            StreamState::Open { headers, streaming } => {
                let next = tokio::time::timeout(self.timeout, streaming.message())
                    .await
                    .map_err(|_elapsed| GrpcError::Timeout(self.timeout))?;
                match next {
                    Ok(Some(bytes)) => Ok(Received::Message {
                        bytes,
                        headers: headers.clone(),
                    }),
                    Ok(None) => {
                        let mut metadata = headers.clone();
                        if let Ok(Some(trailers)) = streaming.trailers().await {
                            metadata.extend(metadata_document(&trailers));
                        }
                        let status = ClosedStatus {
                            code: tonic::Code::Ok,
                            message: String::new(),
                            metadata,
                        };
                        self.state = StreamState::Closed(status.clone());
                        Ok(Received::Closed(status))
                    }
                    Err(status) => {
                        let mut status = closed(&status);
                        let mut metadata = headers.clone();
                        metadata.extend(status.metadata);
                        status.metadata = metadata;
                        self.state = StreamState::Closed(status.clone());
                        Ok(Received::Closed(status))
                    }
                }
            }
        }
    }
}

fn parse_path(path: &str) -> Result<PathAndQuery, GrpcError> {
    path.parse()
        .map_err(|_invalid| GrpcError::Path(path.to_owned()))
}

fn add_headers(metadata: &mut MetadataMap, headers: &[(String, String)]) -> Result<(), GrpcError> {
    for (key, value) in headers {
        let invalid = || GrpcError::Header(key.clone());
        if key.ends_with("-bin") {
            let key = BinaryMetadataKey::from_bytes(key.as_bytes()).map_err(|_e| invalid())?;
            let bytes = base64_decode(value).ok_or_else(invalid)?;
            metadata.append_bin(key, BinaryMetadataValue::from_bytes(&bytes));
        } else {
            let key = MetadataKey::from_bytes(key.as_bytes()).map_err(|_e| invalid())?;
            let value: AsciiMetadataValue = value.parse().map_err(|_e| invalid())?;
            metadata.append(key, value);
        }
    }
    Ok(())
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(text).ok()
}

fn closed(status: &Status) -> ClosedStatus {
    ClosedStatus {
        code: client_code(status),
        message: status.message().to_owned(),
        metadata: metadata_document(status.metadata()),
    }
}

/// Response metadata as a document of lowercase keys and string values.
fn metadata_document(metadata: &MetadataMap) -> Document {
    metadata
        .clone()
        .into_headers()
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_owned(),
                Bson::String(String::from_utf8_lossy(v.as_bytes()).into_owned()),
            )
        })
        .collect()
}

/// The code a gRPC core client, such as mongod's, reports. A status that mongot sent carries
/// no source. One with a source was made by the client from a failed connection, such as a
/// TLS handshake mongot refused, which tonic reports as `UNKNOWN` and gRPC core as
/// `UNAVAILABLE`. A stream that mongot's GOAWAY closed, as during a graceful shutdown, is
/// `INTERNAL` in tonic and `UNAVAILABLE` in gRPC core.
fn client_code(status: &Status) -> tonic::Code {
    let code = status.code();
    let from_transport = std::error::Error::source(status).is_some();
    let refused = (code == tonic::Code::Unknown && from_transport)
        || (code == tonic::Code::Internal && closed_by_go_away(status));
    if refused {
        tonic::Code::Unavailable
    } else {
        code
    }
}

/// Whether the status comes from a GOAWAY frame that mongot sent.
fn closed_by_go_away(status: &Status) -> bool {
    std::iter::successors(std::error::Error::source(status), |e| e.source())
        .filter_map(|e| e.downcast_ref::<h2::Error>())
        .any(|e| e.is_go_away() && e.is_remote())
}
