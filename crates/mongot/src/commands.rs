//! Command dispatch: the first key of a request document names the command.

use std::sync::Arc;

use bson::{Bson, Document, RawDocument, RawDocumentBuf, doc};
use tonic::Status;

use crate::app::App;
use crate::bsonx::encode;
use crate::bulkhead::Rejection;
use crate::errors::{COMMAND_NOT_FOUND, CommandError, ErrorCode, coded_error, error_body};
use crate::metrics::commands::{COMMANDS, QUERIES};
use crate::panics;
use crate::search::{self, Outcome, getmore, plan};
use crate::stream::StreamContext;
use crate::vector_search::{self, VectorCommand};

/// The outcome of `work`, also when it panics: a bug in one command must not leave its caller
/// without a reply. The panic hook has logged it.
async fn unwound<T>(work: impl Future<Output = Result<T, CommandError>>) -> Result<T, CommandError> {
    panics::caught("com.xgen.mongot.server.grpc.ServerCallHandler", work).await.unwrap_or_else(|_text| Err(crate::java::NO_MESSAGE.into()))
}

/// Runs the command in `body` and returns its reply document. `Err` ends the gRPC call.
pub async fn run(app: &Arc<App>, context: &Arc<StreamContext>, body: Result<&RawDocument, &'static str>) -> Result<RawDocumentBuf, Status> {
    let outcome = match &body {
        Err(message) => Err((*message).into()),
        Ok(body) => match body.iter().next() {
            Some(Ok((name, _))) => {
                let started = std::time::Instant::now();
                let requests = if context.is_retry { &COMMANDS.retried_requests } else { &COMMANDS.first_requests };
                // The reference counts the requests of streams only.
                if !context.unary {
                    requests.inc();
                }
                // Boxed, so that the layers around it pass a pointer rather than move the large
                // future of every command from one to the next.
                let outcome = unwound(Box::pin(dispatch(app, context, name.as_str(), body))).await;
                COMMANDS.latency_of(name.as_str()).into_iter().for_each(|latency| latency.since(started));
                outcome
            }
            _ => Err("invalid command format; expected at least one body key".into()),
        },
    };
    let error = match outcome {
        Ok(outcome) => {
            if let (false, Ok(mut owned)) = (outcome.1.is_empty(), context.cursors.lock()) {
                *owned = outcome.1;
            }
            return Ok(outcome.0);
        }
        Err(error) => error,
    };
    if let Some(status) = envoy_retry(&error, context, app.config.retries_via_load_balancer()) {
        return Err(status);
    }
    let error = match error {
        error @ CommandError::Shed => {
            let mut body = coded_error(ErrorCode(489, "SearchRequestRejectedDueToOverload"), &error.to_string());
            body.insert("errorLabels", vec!["SystemOverloadedError", "RetryableError"]);
            body
        }
        CommandError::Coded(code, message) => coded_error(code, &message),
        CommandError::Message(message) | CommandError::Quarantined(message) | CommandError::Unavailable(message) => error_body(&message),
    };
    encode(&error).map_err(|e| Status::internal(e.to_string()))
}

/// The status that makes Envoy send the command to another node instead of a reply
/// (`ServerCallHandler.shouldRetryViaEnvoy`), if it should.
fn envoy_retry(error: &CommandError, context: &StreamContext, via_load_balancer: bool) -> Option<Status> {
    match error {
        CommandError::Quarantined(_) if context.envoy_in_path && context.retries_left => {
            COMMANDS.unavailable_retries.inc();
            Some(Status::unavailable("Index is quarantined on this node"))
        }
        CommandError::Shed if context.retries_left && via_load_balancer => Some(Status::resource_exhausted("Search server at capacity")),
        _ => None,
    }
}

async fn dispatch(app: &Arc<App>, context: &Arc<StreamContext>, name: &str, body: &RawDocument) -> Result<Outcome, CommandError> {
    let body = || crate::bsonx::decode(body);
    // A query is parsed before it is admitted, so a malformed one is never shed.
    let admit = |rejection: Rejection| match rejection {
        Rejection::AtCapacity => CommandError::Shed,
        Rejection::StreamCancelled => format!("Command '{name}' {rejection}").into(),
    };
    let cancelled = || context.cancelled.load(std::sync::atomic::Ordering::Relaxed);
    let reply = match name {
        "hello" => handshake("isWritablePrimary"),
        "isMaster" | "ismaster" => handshake("ismaster"),
        "buildinfo" => doc! {"version": "4.2.0", "versionArray": [4, 2, 0, 0], "ok": 1},
        "ping" => doc! {"ok": 1},
        "search" | "searchBeta" => {
            let (request, query) = search::Search::parse(body()?)?;
            let outcome = app.bulkhead.run(cancelled, search::run(app, context, request, query)).await.map_err(admit)?;
            return outcome
                .inspect_err(|error| QUERIES.count_failure("search", error, &QUERIES.invalid_searches, &QUERIES.searches_timed_out));
        }
        "vectorSearch" => {
            let command = VectorCommand::parse(body()?)?;
            let outcome = app.bulkhead.run(cancelled, vector_search::run(app, context, command)).await.map_err(admit)?;
            let (invalid, timed_out) = (&QUERIES.invalid_vector_searches, &QUERIES.vector_searches_timed_out);
            return outcome.inspect_err(|error| QUERIES.count_failure("vectorSearch", error, invalid, timed_out));
        }
        "getMore" => {
            let (app, context, body) = (app.clone(), context.clone(), body()?);
            return crate::offload::run(move || getmore::get_more(&app, &context, &body)).await;
        }
        "killCursors" => return getmore::kill_cursors(app, context, &body()?),
        "planShardedSearch" => return Ok((COMMANDS.plan_sharded_search.encode(&plan::run(&body()?)?)?, Vec::new())),
        "materializeVectorSearch" => {
            let reply = vector_search::materialize(app, &body()?).await?;
            return Ok((COMMANDS.materialize_vector_search.encode(&reply)?, Vec::new()));
        }
        "manageSearchIndex" => crate::manage::run(app, &body()?).await,
        _ => {
            COMMANDS.unknown.inc();
            let message = format!("no command registered for {name}");
            return Err(CommandError::Coded(COMMAND_NOT_FOUND, message));
        }
    };
    Ok((encode(&reply)?, Vec::new()))
}

fn handshake(primary_key: &str) -> Document {
    let mut reply = Document::new();
    reply.insert(primary_key, true);
    reply.extend(doc! {
        "maxBsonObjectSize": 16_777_216,
        "maxMessageSizeBytes": 48_000_000,
        "maxWriteBatchSize": 100_000,
        "localTime": Bson::Int64(jiff::Timestamp::now().as_millisecond()),
        "minWireVersion": 0,
        "maxWireVersion": i32::MAX - 1,
        "readOnly": false,
        "saslSupportedMechs": ["SCRAM-SHA-1", "SCRAM-SHA-256"],
        "ok": 1,
    });
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_command_that_panics_gets_the_reply_of_an_unexpected_exception() {
        let outcome: Result<(), _> = unwound(async { panic!("a bug") }).await;
        assert_eq!(outcome.unwrap_err().to_string(), "unknown error");
    }

    #[test]
    fn a_quarantined_index_is_retried_through_envoy_and_counted() {
        let context = StreamContext { envoy_in_path: true, retries_left: true, ..StreamContext::default() };
        let before = COMMANDS.unavailable_retries.get();
        let status = envoy_retry(&CommandError::Quarantined("q".to_owned()), &context, false);
        assert_eq!(status.map(|status| status.code()), Some(tonic::Code::Unavailable));
        assert!(COMMANDS.unavailable_retries.get() > before);
        let last_attempt = StreamContext { envoy_in_path: true, ..StreamContext::default() };
        assert!(envoy_retry(&CommandError::Quarantined("q".to_owned()), &last_attempt, false).is_none());
    }
}
