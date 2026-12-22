//! The gRPC server: two services that carry commands as OP_MSG frames or raw BSON documents.

mod http;
mod opmsg;

use std::sync::Arc;

use axum::extract::State;
use bson::RawDocumentBuf;
use bytes::{Buf, BufMut, Bytes};
use futures::future::BoxFuture;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_stream::wrappers::ReceiverStream;
use tonic::codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder};
use tonic::metadata::MetadataMap;
use tonic::server::{Grpc, StreamingService};
use tonic::{Request, Response, Status, Streaming};

use crate::app::App;
use crate::commands;
use crate::stream::StreamContext;

pub use http::serve as serve_http;

/// `CursorConfig.DEFAULT_MESSAGE_SIZE_LIMIT`, the largest inbound gRPC message.
const MAX_MESSAGE_BYTES: usize = 48_000_000;
/// The newest MongoDB wire version the server accepts and reports (8.1).
const MAX_WIRE_VERSION: i32 = 26;
const ACCEPT_RETRY_WAIT: std::time::Duration = std::time::Duration::from_millis(100);
/// How long the end of a request stream waits to learn that it was a cancel.
const CANCEL_GRACE: std::time::Duration = std::time::Duration::from_millis(20);
const ALLOWED_MONGODB_HEADERS: [&str; 3] = ["mongodb-wireversion", "mongodb-clientid", "mongodb-client"];

type HttpRequest = ::http::Request<axum::body::Body>;
type HttpResponse = ::http::Response<axum::body::Body>;

/// The first byte of a TLS connection: a handshake record.
const TLS_HANDSHAKE: u8 = 0x16;
/// How long a new connection may take to send its first byte to a TLS listener.
const FIRST_BYTE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Serves gRPC on `listener` until `shutdown` resolves.
pub async fn serve_grpc(
    app: Arc<App>,
    listener: tokio::net::TcpListener,
    tls: Option<tonic::transport::ServerTlsConfig>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), tonic::transport::Error> {
    let health = app.health.grpc_router();
    let router = axum::Router::new().fallback(route).with_state((app, health));
    let mut builder = tonic::transport::Server::builder();
    let encrypted = tls.is_some();
    if let Some(tls) = tls {
        builder = builder.tls_config(tls)?;
    }
    // A TLS listener closes a connection that does not open with a handshake, as the
    // reference's does: answering it with an alert reads as a protocol error to a plaintext
    // client. Each connection is checked on its own task, so a silent one holds up no other.
    let (accepted, connections) = mpsc::channel(64);
    tokio::spawn(async move {
        loop {
            let (connection, _) = retried(|| listener.accept()).await;
            // A reply is written in several parts; without this each waits 40 ms for the client's
            // delayed acknowledgement of the one before. Failing leaves the connection slow.
            connection.set_nodelay(true).ok();
            let accepted = accepted.clone();
            tokio::spawn(async move {
                let mut first = [0];
                let opens_tls = tokio::time::timeout(FIRST_BYTE_WAIT, connection.peek(&mut first)).await;
                if !encrypted || matches!(opens_tls, Ok(Ok(1)) if first == [TLS_HANDSHAKE]) {
                    drop(accepted.send(Ok::<_, std::io::Error>(connection)).await);
                }
            });
        }
    });
    builder.add_routes(router.into()).serve_with_incoming_shutdown(ReceiverStream::new(connections), shutdown).await
}

/// The result of `accept`, which is tried again until it succeeds. It fails when the process is out
/// of file descriptors, for example; the next connection may work again.
async fn retried<T, A: Future<Output = std::io::Result<T>>>(accept: impl Fn() -> A) -> T {
    loop {
        match accept().await {
            Ok(accepted) => return accepted,
            Err(e) => {
                crate::warn!("com.xgen.mongot.server.grpc.GrpcStreamingServer", "Failed to accept a connection, will retry", "error" => e.to_string())
            }
        }
        tokio::time::sleep(ACCEPT_RETRY_WAIT).await;
    }
}

/// How a method frames its messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Framing {
    OpMsg,
    Bson,
}

async fn route(State((app, health)): State<(Arc<App>, axum::Router)>, request: HttpRequest) -> HttpResponse {
    let path = request.uri().path().to_owned();
    let framing = match path.as_str() {
        "/mongodb.CommandService/UnauthenticatedCommandStream" | "/mongodb.CommandService/AuthenticatedCommandStream" => Framing::OpMsg,
        "/mongodb.BsonCommandService/search"
        | "/mongodb.BsonCommandService/vectorSearch"
        | "/mongodb.BsonCommandService/manageSearchIndex" => Framing::Bson,
        _ if path.starts_with("/grpc.health.v1.Health/") => {
            let response = tower::ServiceExt::oneshot(health, request).await;
            return response.unwrap_or_else(|never| match never {});
        }
        _ => {
            let method = path.trim_start_matches('/');
            return Status::unimplemented(format!("Method not found: {method}")).into_http();
        }
    };
    let metadata = MetadataMap::from_headers(request.headers().clone());
    let mut response = match check(&app, framing, &metadata) {
        Err(status) => status.into_http(),
        Ok(()) => {
            let unary = path.ends_with("/manageSearchIndex");
            let context = StreamContext::from_request(&metadata, request.uri().authority().map(|a| a.as_str()), unary);
            let handler = Handler { app, framing, context: Arc::new(context) };
            let mut grpc = Grpc::new(RawCodec).max_decoding_message_size(MAX_MESSAGE_BYTES).max_encoding_message_size(usize::MAX);
            // A unary call is a stream of one message each way, so one handler serves both.
            let response = grpc.streaming(handler, request).await;
            response.map(axum::body::Body::new)
        }
    };
    if framing == Framing::OpMsg {
        response.headers_mut().insert("mongodb-maxwireversion", ::http::HeaderValue::from(MAX_WIRE_VERSION));
    }
    response
}

/// The checks that run before a call reaches its handler: `MongoDbGrpcProtocolInterceptor` for
/// the OP_MSG service, then the health gate.
fn check(app: &App, framing: Framing, metadata: &MetadataMap) -> Result<(), Status> {
    if framing == Framing::OpMsg {
        check_mongodb_headers(metadata)?;
    }
    if app.health.is_healthy() { Ok(()) } else { Err(Status::new(tonic::Code::Unavailable, "")) }
}

fn ascii<'a>(metadata: &'a MetadataMap, key: &str) -> Option<&'a str> {
    metadata.get(key).map(|v| v.to_str().unwrap_or(""))
}

fn check_mongodb_headers(metadata: &MetadataMap) -> Result<(), Status> {
    match ascii(metadata, "mongodb-wireversion").map(|raw| parse_java_int(raw).ok_or(raw)) {
        None => {
            return Err(Status::failed_precondition(
                "Clients must specify the server wire version they are targeting in the \"mongodb-wireversion\" metadata entry",
            ));
        }
        Some(Err(raw)) => {
            return Err(Status::invalid_argument(format!("Invalid wire version: \"{raw}\"")));
        }
        Some(Ok(version)) if version > MAX_WIRE_VERSION => {
            return Err(Status::failed_precondition(format!(
                "Provided wire version ({version}) exceeds cluster's max wire version ({MAX_WIRE_VERSION})"
            )));
        }
        Some(Ok(_)) => {}
    }
    for key in metadata.keys() {
        let key = match key {
            tonic::metadata::KeyRef::Ascii(key) => key.as_str(),
            tonic::metadata::KeyRef::Binary(key) => key.as_str(),
        };
        if key.starts_with("mongodb-") && !ALLOWED_MONGODB_HEADERS.contains(&key) {
            return Err(Status::invalid_argument(format!("Unrecognized reserved metadata key: \"{key}\"")));
        }
    }
    match ascii(metadata, "mongodb-clientid") {
        Some(id) if !is_java_uuid(id) => Err(Status::invalid_argument(format!("The provided client ID (\"{id}\") is not a valid UUID"))),
        _ => Ok(()),
    }
}

/// `Integer.parseInt`: an optional sign and decimal digits within the int range.
fn parse_java_int(raw: &str) -> Option<i32> {
    let digits = raw.strip_prefix(['+', '-']).unwrap_or(raw);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

/// `UUID.fromString` accepts five hyphen-separated hex groups of any length up to its field size.
fn is_java_uuid(raw: &str) -> bool {
    let groups: Vec<&str> = raw.split('-').collect();
    let limits = [8, 4, 4, 4, 12];
    groups.len() == limits.len()
        && groups
            .iter()
            .zip(limits)
            .all(|(group, limit)| !group.is_empty() && group.len() <= limit && group.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[derive(Clone)]
struct Handler {
    app: Arc<App>,
    framing: Framing,
    context: Arc<StreamContext>,
}

impl Handler {
    /// Runs one message and returns the encoded reply, or the status that ends the call.
    async fn handle(&self, message: Bytes) -> Result<Bytes, Status> {
        match self.framing {
            Framing::Bson => {
                let body = RawDocumentBuf::from_bytes(message.to_vec()).map_err(|_e| Status::internal("cannot decode RawBsonDocument"))?;
                let reply = commands::run(&self.app, &self.context, Ok(body)).await?;
                Ok(Bytes::from(reply.into_bytes()))
            }
            Framing::OpMsg => {
                let frame = opmsg::decode(&message).map_err(|e| Status::internal(e.to_string()))?;
                let body = match frame.sections.into_iter().next() {
                    None => Err("OP_MSG must have at least one body section"),
                    Some(None) => Err("OP_MSG must have first section as a body section"),
                    Some(Some(body)) => Ok(body),
                };
                let reply = commands::run(&self.app, &self.context, body).await?;
                Ok(opmsg::encode(frame.request_id, reply.as_bytes()))
            }
        }
    }
}

impl StreamingService<Bytes> for Handler {
    type Response = Bytes;
    type ResponseStream = ReceiverStream<Result<Bytes, Status>>;
    type Future = BoxFuture<'static, Result<Response<Self::ResponseStream>, Status>>;

    fn call(&mut self, request: Request<Streaming<Bytes>>) -> Self::Future {
        let handler = self.clone();
        Box::pin(async move {
            let (replies, receiver) = mpsc::channel(16);
            tokio::spawn(handler.run_stream(request.into_inner(), replies));
            Ok(Response::new(ReceiverStream::new(receiver)))
        })
    }
}

impl Handler {
    /// Commands of one stream run concurrently and reply in completion order. After the client
    /// half-closes, the reply stream ends once every pending reply is sent. A cancel kills the
    /// cursors the stream created.
    async fn run_stream(self, mut inbound: Streaming<Bytes>, replies: mpsc::Sender<Result<Bytes, Status>>) {
        // Shutdown waits for the streams that hold a clone of this.
        let _open = self.app.open_streams.clone();
        let mut pending = JoinSet::new();
        let cancelled = loop {
            tokio::select! {
                message = inbound.message() => match message {
                    Ok(Some(message)) => {
                        let (handler, replies) = (self.clone(), replies.clone());
                        pending.spawn(async move {
                            let reply = handler.handle(message).await;
                            let kill = handler.context.shadow.then_some(|| handler.app.kill_stream_cursors(&handler.context));
                            send_reply(&replies, reply, kill).await
                        });
                    }
                    // tonic reports a cancel as the end of the request stream too; only a
                    // cancel also drops the reply stream, shortly after.
                    Ok(None) => break !self.context.unary && tokio::time::timeout(CANCEL_GRACE, replies.closed()).await.is_ok(),
                    Err(status) => {
                        // Refused before it is read, so that it takes no memory.
                        if let Some(refused) = too_large(&status) {
                            replies.send(Err(refused)).await.ok();
                        }
                        break true;
                    }
                },
                () = replies.closed() => break true,
            }
        };
        if cancelled {
            self.context.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        while pending.join_next().await.is_some() {}
        if cancelled {
            self.app.kill_stream_cursors(&self.context);
        }
    }
}

/// Sends the reply of one command. On a shadow stream the stream's cursors are killed first, so
/// that a getMore the client sends after the reply cannot find one.
async fn send_reply<T>(replies: &mpsc::Sender<T>, reply: T, kill: Option<impl FnOnce()>) -> bool {
    if let Some(kill) = kill {
        kill();
    }
    replies.send(reply).await.is_ok()
}

/// The reference's status for a message that says it is longer than [`MAX_MESSAGE_BYTES`], from
/// tonic's, which has the length in its text only.
fn too_large(status: &Status) -> Option<Status> {
    let length = status.message().strip_prefix("Error, decoded message length too large: found ")?;
    let length: u32 = length.split(' ').next()?.parse().ok()?;
    // Java reads the length as a signed number.
    Some(Status::resource_exhausted(format!("gRPC message exceeds maximum size {MAX_MESSAGE_BYTES}: {}", length.cast_signed())))
}

/// Passes message bytes through unchanged.
#[derive(Debug, Clone, Copy, Default)]
struct RawCodec;

impl Codec for RawCodec {
    type Encode = Bytes;
    type Decode = Bytes;
    type Encoder = RawCodec;
    type Decoder = RawCodec;

    fn encoder(&mut self) -> Self::Encoder {
        RawCodec
    }

    fn decoder(&mut self) -> Self::Decoder {
        RawCodec
    }
}

impl Encoder for RawCodec {
    type Item = Bytes;
    type Error = Status;

    fn encode(&mut self, item: Bytes, dst: &mut EncodeBuf<'_>) -> Result<(), Status> {
        dst.put(item);
        Ok(())
    }
}

impl Decoder for RawCodec {
    type Item = Bytes;
    type Error = Status;

    fn decode(&mut self, src: &mut DecodeBuf<'_>) -> Result<Option<Bytes>, Status> {
        Ok(Some(src.copy_to_bytes(src.remaining())))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    #[tokio::test]
    async fn a_failed_accept_is_tried_again() {
        let attempts = AtomicU32::new(0);
        let accept = || {
            let attempt = attempts.fetch_add(1, Ordering::Relaxed);
            std::future::ready(if attempt < 2 { Err(std::io::Error::other("too many open files")) } else { Ok(attempt) })
        };
        assert_eq!(retried(accept).await, 2);
    }

    #[rstest::rstest]
    #[case(48_000_001, "gRPC message exceeds maximum size 48000000: 48000001")]
    #[case(u32::MAX, "gRPC message exceeds maximum size 48000000: -1")]
    #[tokio::test]
    async fn a_message_is_refused_by_the_length_it_starts_with(#[case] length: u32, #[case] expected: &str) {
        let start = Bytes::from([&[0][..], &length.to_be_bytes()].concat());
        let body = axum::body::Body::from(start);
        let status = Streaming::new_request(RawCodec, body, None, Some(MAX_MESSAGE_BYTES)).message().await.unwrap_err();
        let refused = too_large(&status).unwrap();
        assert_eq!((refused.code(), refused.message()), (tonic::Code::ResourceExhausted, expected));
    }

    #[tokio::test]
    async fn a_shadow_stream_kills_its_cursors_before_the_reply_leaves() {
        let (replies, mut client) = mpsc::channel(1);
        let cursors = std::sync::Mutex::new(std::collections::HashSet::from([7_i64]));
        let mut found_by_get_more = None;
        // The kill is held until the client had its chance: if the reply is already out, the
        // client's getMore runs first, as it can on another thread.
        let kill = || {
            if client.try_recv().is_ok() {
                found_by_get_more = Some(cursors.lock().unwrap().contains(&7));
            }
            cursors.lock().unwrap().remove(&7);
        };
        assert!(send_reply(&replies, "reply", Some(kill)).await);
        assert_eq!(found_by_get_more, None, "the reply left before the kill");
        assert_eq!(client.try_recv(), Ok("reply"));
        assert!(!cursors.lock().unwrap().contains(&7));
    }

    #[rstest::rstest]
    #[case("26", Some(26))]
    #[case("-5", Some(-5))]
    #[case("+007", Some(7))]
    #[case("21.0", None)]
    #[case("2147483648", None)]
    #[case("", None)]
    #[case("+", None)]
    fn parses_integers_like_java(#[case] raw: &str, #[case] expected: Option<i32>) {
        assert_eq!(parse_java_int(raw), expected);
    }

    #[rstest::rstest]
    #[case("123e4567-e89b-12d3-a456-426614174000", true)]
    #[case("1-2-3-4-5", true)]
    #[case("not-a-uuid", false)]
    #[case("", false)]
    fn accepts_uuids_like_java(#[case] raw: &str, #[case] valid: bool) {
        assert_eq!(is_java_uuid(raw), valid);
    }
}
