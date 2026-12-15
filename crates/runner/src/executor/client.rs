use bson::{Bson, Document, doc};
use bytes::Bytes;

use super::setup::reply_document;
use super::{Run, StepFailure};
use crate::grpc::{
    self, ChannelOptions, ClientTls, ClosedStatus, GrpcClient, GrpcError, Received, UnaryReply,
    opmsg, paths,
};
use crate::matcher::{GoldenMode, Matcher, Path};
use crate::render;
use crate::scenario::{ClientStep, Method, MethodName, StreamControl};

/// The stream that steps without a `stream` name use.
const DEFAULT_STREAM: &str = "";
/// The wire version the client sends on `mongodb.CommandService`, the highest mongot accepts.
const WIRE_VERSION: &str = "26";

/// How a method frames its messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Framing {
    OpMsg,
    Bson,
}

impl Run<'_, '_> {
    pub(super) async fn client(&mut self, step: &ClientStep) -> Result<Document, StepFailure> {
        let stream = step
            .stream
            .clone()
            .unwrap_or_else(|| DEFAULT_STREAM.to_owned());
        if step.control == Some(StreamControl::HalfClose) {
            self.streams
                .get_mut(&stream)
                .ok_or_else(|| no_stream(&stream))?
                .half_close();
            return Ok(Document::new());
        }
        if step.control == Some(StreamControl::Cancel) {
            self.streams
                .remove(&stream)
                .ok_or_else(|| no_stream(&stream))?;
            return Ok(Document::new());
        }
        if let Some(expected) = &step.expect_closed {
            return self.expect_closed(&stream, expected).await;
        }
        if step.control == Some(StreamControl::AwaitReply) {
            let framing = framing_of(step.method.as_ref());
            return self.read_reply(&stream, framing).await;
        }
        let method = step
            .method
            .as_ref()
            .ok_or_else(|| StepFailure::scenario("client step without method"))?;
        let payload = self.payload(step, method)?;
        let headers = self.headers(step, method);
        let options = self.channel_options(step)?;
        match method {
            Method::Named(MethodName::Health) => self.health(step, &headers).await,
            Method::Named(MethodName::Manage) => self.unary(&headers, &options, payload).await,
            Method::Named(name) => {
                let (path, framing) = match name {
                    MethodName::Search => (paths::SEARCH, Framing::Bson),
                    MethodName::VectorSearch => (paths::VECTOR_SEARCH, Framing::Bson),
                    MethodName::CommandAuthenticated => {
                        (paths::COMMAND_AUTHENTICATED, Framing::OpMsg)
                    }
                    MethodName::Command | MethodName::Manage | MethodName::Health => {
                        (paths::COMMAND, Framing::OpMsg)
                    }
                };
                self.stream_send(
                    &stream,
                    path,
                    &headers,
                    &options,
                    payload,
                    step.is_async,
                    framing,
                )
                .await
            }
            Method::Full { full_name } => {
                let path = format!("/{full_name}");
                self.stream_send(
                    &stream,
                    &path,
                    &headers,
                    &options,
                    payload,
                    step.is_async,
                    Framing::Bson,
                )
                .await
            }
        }
    }

    /// Sends `manageSearchIndex` on the unary method and returns the reply document.
    pub(super) async fn manage(&mut self, command: Document) -> Result<Document, StepFailure> {
        let bytes = command
            .to_vec()
            .map_err(|e| StepFailure::scenario(e.to_string()))?;
        match self
            .grpc_client()?
            .unary(paths::MANAGE, &[], &ChannelOptions::default(), bytes.into())
            .await
            .map_err(grpc_failure)?
        {
            UnaryReply::Message { bytes, .. } => reply_document(&bytes),
            UnaryReply::Failed(status) => Err(StepFailure::infrastructure(format!(
                "manageSearchIndex failed with {}: {}",
                grpc::code_name(status.code),
                status.message
            ))),
        }
    }

    fn payload(&mut self, step: &ClientStep, method: &Method) -> Result<Bytes, StepFailure> {
        if let Some(raw) = &step.send_raw {
            return hex::decode(&raw.hex)
                .map(Bytes::from)
                .map_err(|e| StepFailure::scenario(format!("sendRaw: {e}")));
        }
        let send = step
            .send
            .as_ref()
            .ok_or_else(|| StepFailure::scenario("client step without send"))?;
        let body = render::render_document(send, &self.captures)
            .map_err(|e| StepFailure::scenario(e.to_string()))?;
        let bytes = match framing_of(Some(method)) {
            Framing::OpMsg => {
                let id = self.next_request_id;
                self.next_request_id += 1;
                opmsg::encode(&body, id).map_err(|e| StepFailure::scenario(e.to_string()))?
            }
            Framing::Bson => body
                .to_vec()
                .map_err(|e| StepFailure::scenario(e.to_string()))?,
        };
        Ok(bytes.into())
    }

    /// The default headers of a method, with the step's headers merged over them.
    fn headers(&self, step: &ClientStep, method: &Method) -> Vec<(String, String)> {
        let mut headers: Vec<(String, String)> = Vec::new();
        let command_service = matches!(
            method,
            Method::Named(MethodName::Command | MethodName::CommandAuthenticated)
        ) || matches!(method, Method::Full { full_name } if full_name.starts_with("mongodb.CommandService/"));
        if command_service {
            headers.push(("mongodb-wireversion".to_owned(), WIRE_VERSION.to_owned()));
        }
        for (key, value) in &step.headers {
            if key == ":authority" {
                continue;
            }
            headers.retain(|(k, _)| k != key);
            if let Some(value) = value {
                headers.push((key.clone(), value.clone()));
            }
        }
        headers
    }

    fn channel_options(&self, step: &ClientStep) -> Result<ChannelOptions, StepFailure> {
        let authority = step
            .headers
            .get(":authority")
            .cloned()
            .flatten()
            .or_else(|| step.authority.clone());
        let tls = match &step.tls {
            None => None,
            Some(files) => {
                let ca = files
                    .ca_file
                    .as_deref()
                    .ok_or_else(|| StepFailure::scenario("client tls needs caFile"))?;
                Some(ClientTls {
                    ca: self.fixture(ca)?,
                    identity: files
                        .certificate_key_file
                        .as_deref()
                        .map(|f| self.fixture(f))
                        .transpose()?,
                })
            }
        };
        Ok(ChannelOptions { authority, tls })
    }

    async fn health(
        &mut self,
        step: &ClientStep,
        headers: &[(String, String)],
    ) -> Result<Document, StepFailure> {
        let send = step
            .send
            .as_ref()
            .ok_or_else(|| StepFailure::scenario("health step without send"))?;
        let body = render::render_document(send, &self.captures)
            .map_err(|e| StepFailure::scenario(e.to_string()))?;
        let service = body.get_str("service").unwrap_or_default().to_owned();
        Ok(
            match self
                .grpc_client()?
                .health(headers, &service)
                .await
                .map_err(grpc_failure)?
            {
                Ok(status) => doc! { "grpcStatus": "OK", "reply": { "status": status } },
                Err(status) => closed_result(&status),
            },
        )
    }

    async fn unary(
        &mut self,
        headers: &[(String, String)],
        options: &ChannelOptions,
        payload: Bytes,
    ) -> Result<Document, StepFailure> {
        let reply = self
            .grpc_client()?
            .unary(paths::MANAGE, headers, options, payload)
            .await
            .map_err(grpc_failure)?;
        match reply {
            UnaryReply::Message { bytes, headers } => Ok(doc! {
                "grpcStatus": "OK",
                "reply": reply_document(&bytes)?,
                "headers": headers,
            }),
            UnaryReply::Failed(status) => Ok(closed_result(&status)),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one call site; the arguments are the parts of one send"
    )]
    async fn stream_send(
        &mut self,
        stream: &str,
        path: &str,
        headers: &[(String, String)],
        options: &ChannelOptions,
        payload: Bytes,
        is_async: bool,
        framing: Framing,
    ) -> Result<Document, StepFailure> {
        // A call that ended takes no more messages; like mongod, the next send opens a new one.
        if self
            .streams
            .get(stream)
            .is_some_and(grpc::CallStream::is_closed)
        {
            self.streams.remove(stream);
        }
        match self.streams.get_mut(stream) {
            Some(open) => open.send(payload).map_err(grpc_failure)?,
            None => {
                let opened = self
                    .grpc_client()?
                    .open(path, headers, options, payload)
                    .map_err(grpc_failure)?;
                self.streams.insert(stream.to_owned(), opened);
            }
        }
        if is_async {
            return Ok(Document::new());
        }
        self.read_reply(stream, framing).await
    }

    async fn read_reply(
        &mut self,
        stream: &str,
        framing: Framing,
    ) -> Result<Document, StepFailure> {
        let open = self
            .streams
            .get_mut(stream)
            .ok_or_else(|| no_stream(stream))?;
        match open.next().await.map_err(grpc_failure)? {
            Received::Message { bytes, headers } => {
                let mut result = doc! { "grpcStatus": "OK", "headers": headers };
                match framing {
                    Framing::Bson => {
                        result.insert("reply", reply_document(&bytes)?);
                    }
                    Framing::OpMsg => {
                        let frame = opmsg::Frame::decode(&bytes).map_err(|e| {
                            StepFailure::infrastructure(format!("reply is not OP_MSG: {e}"))
                        })?;
                        if let Some(body) = frame.body() {
                            result.insert("reply", body.clone());
                        }
                        result.insert("opMsg", frame.to_document());
                    }
                }
                Ok(result)
            }
            Received::Closed(status) => Ok(closed_result(&status)),
        }
    }

    async fn expect_closed(
        &mut self,
        stream: &str,
        expected: &crate::template::Template,
    ) -> Result<Document, StepFailure> {
        let open = self
            .streams
            .get_mut(stream)
            .ok_or_else(|| no_stream(stream))?;
        let result = match open.next().await.map_err(grpc_failure)? {
            Received::Closed(status) => closed_result(&status),
            Received::Message { bytes, .. } => {
                return Err(StepFailure::scenario(format!(
                    "expected stream `{stream}` to close, but it sent a message of {} bytes",
                    bytes.len()
                )));
            }
        };
        let matcher = Matcher::new(&self.captures, GoldenMode::Record);
        let Some(expected) = expected.get("grpcStatus") else {
            return Err(StepFailure::scenario("expectClosed needs grpcStatus"));
        };
        matcher
            .check(
                expected,
                result.get("grpcStatus"),
                &Path::root("expectClosed.grpcStatus"),
            )
            .map_err(StepFailure::mismatch)?;
        Ok(result)
    }

    fn grpc_client(&mut self) -> Result<&mut GrpcClient, StepFailure> {
        self.grpc
            .as_mut()
            .ok_or_else(|| StepFailure::scenario("mongot is not running"))
    }
}

fn framing_of(method: Option<&Method>) -> Framing {
    match method {
        Some(Method::Named(MethodName::Command | MethodName::CommandAuthenticated)) => {
            Framing::OpMsg
        }
        Some(Method::Full { full_name }) if full_name.starts_with("mongodb.CommandService/") => {
            Framing::OpMsg
        }
        _ => Framing::Bson,
    }
}

/// The result of a call that ended with a status instead of a reply.
fn closed_result(status: &ClosedStatus) -> Document {
    let mut result = doc! {
        "grpcStatus": grpc::code_name(status.code),
        "headers": status.metadata.clone(),
    };
    if !status.message.is_empty() {
        result.insert("grpcMessage", Bson::String(status.message.clone()));
    }
    result
}

fn no_stream(name: &str) -> StepFailure {
    StepFailure::scenario(format!("stream `{name}` is not open"))
}

fn grpc_failure(error: GrpcError) -> StepFailure {
    match error {
        GrpcError::Timeout(_) => StepFailure::timeout(error.to_string()),
        GrpcError::StreamClosed => StepFailure::scenario(error.to_string()),
        GrpcError::Endpoint(..)
        | GrpcError::Path(_)
        | GrpcError::Header(_)
        | GrpcError::Task(_) => StepFailure::infrastructure(error.to_string()),
    }
}
