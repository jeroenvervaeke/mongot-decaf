//! Direct mode: sends `search` and `vectorSearch` to mongot over gRPC as `mongod` does, as OP_MSG
//! on `mongodb.CommandService`, and reads the first batch, `getMore` batches and `killCursors`.

use std::time::Duration;

use bson::{Bson, Document, doc};
use runner::grpc::opmsg::{self, Frame};
use runner::grpc::{CallStream, ChannelOptions, GrpcClient, GrpcError, Received, paths};

/// mongot's error code for load shedding.
const SHED_CODE: i32 = 489;

/// The collection a query runs on.
#[derive(Debug, Clone)]
pub struct Target {
    pub db: String,
    pub collection: String,
    pub uuid: bson::Uuid,
}

/// What a query asks for.
#[derive(Debug, Clone)]
pub enum Command {
    /// The `query` of a `search` command, with the documents to request. With
    /// `sequence_tokens`, every document carries its `$searchSequenceToken`.
    Search {
        query: Document,
        limit: u32,
        sequence_tokens: bool,
    },
    /// The inline fields of a `vectorSearch` command.
    Vector { fields: Document },
}

/// One batch of results.
#[derive(Debug, Clone, PartialEq)]
pub struct Batch {
    pub cursor_id: i64,
    pub documents: Vec<Document>,
    /// `vars.SEARCH_META`, when mongot sent it.
    pub meta: Option<Document>,
}

/// A query that did not return a batch.
#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    #[error("load shed: {0}")]
    Shed(String),
    #[error("no reply within {0:?}")]
    Timeout(Duration),
    #[error("{0}")]
    Failed(String),
}

/// An open query: the stream its batches come on.
pub struct Query {
    stream: CallStream,
    target: Target,
    next_request_id: i32,
}

impl Query {
    /// Sends the command and waits for the first batch.
    pub async fn start(
        client: &mut GrpcClient,
        target: &Target,
        command: &Command,
    ) -> Result<(Self, Batch), QueryError> {
        let body = match command {
            Command::Search {
                query,
                limit,
                sequence_tokens,
            } => {
                let mut cursor_options = doc! { "docsRequested": i64::from(*limit) };
                if *sequence_tokens {
                    cursor_options.insert("requiresSearchSequenceToken", true);
                }
                doc! {
                    "search": &target.collection,
                    "$db": &target.db,
                    "collectionUUID": target.uuid,
                    "query": query,
                    "cursorOptions": cursor_options,
                }
            }
            Command::Vector { fields } => {
                let mut body = doc! {
                    "vectorSearch": &target.collection,
                    "$db": &target.db,
                    "collectionUUID": target.uuid,
                };
                body.extend(fields.clone());
                body
            }
        };
        let frame = encode(&body, 1)?;
        let headers = [(
            "mongodb-wireversion".to_owned(),
            runner::grpc::WIRE_VERSION.to_owned(),
        )];
        let stream = client
            .open(
                paths::COMMAND,
                &headers,
                &ChannelOptions::default(),
                frame.into(),
            )
            .map_err(grpc_error)?;
        let mut query = Self {
            stream,
            target: target.clone(),
            next_request_id: 2,
        };
        let batch = query.reply().await?;
        Ok((query, batch))
    }

    /// Asks for the next batch of an open cursor.
    pub async fn get_more(&mut self, cursor_id: i64) -> Result<Batch, QueryError> {
        let body = doc! {
            "getMore": cursor_id,
            "collection": &self.target.collection,
            "$db": &self.target.db,
        };
        self.send(&body)?;
        self.reply().await
    }

    /// Closes the cursor, as `mongod` does once it has the documents it needs, and ends the
    /// stream.
    pub async fn finish(mut self, cursor_id: i64) -> Result<(), QueryError> {
        if cursor_id != 0 {
            let body = doc! {
                "killCursors": &self.target.collection,
                "cursors": [cursor_id],
                "$db": &self.target.db,
            };
            self.send(&body)?;
            self.reply_document().await?;
        }
        self.stream.half_close();
        Ok(())
    }

    fn send(&mut self, body: &Document) -> Result<(), QueryError> {
        let frame = encode(body, self.next_request_id)?;
        self.next_request_id += 1;
        self.stream.send(frame.into()).map_err(grpc_error)
    }

    async fn reply(&mut self) -> Result<Batch, QueryError> {
        batch(&self.reply_document().await?)
    }

    async fn reply_document(&mut self) -> Result<Document, QueryError> {
        match self.stream.next().await.map_err(grpc_error)? {
            Received::Closed(status) => {
                if status.code == tonic::Code::ResourceExhausted {
                    Err(QueryError::Shed(status.message))
                } else {
                    Err(QueryError::Failed(format!(
                        "stream closed with {}: {}",
                        runner::grpc::code_name(status.code),
                        status.message
                    )))
                }
            }
            Received::Message { bytes, .. } => {
                let frame = Frame::decode(&bytes)
                    .map_err(|e| QueryError::Failed(format!("bad OP_MSG reply: {e}")))?;
                let body = frame
                    .body()
                    .cloned()
                    .ok_or_else(|| QueryError::Failed("reply without a body".into()))?;
                check_ok(body)
            }
        }
    }
}

fn encode(body: &Document, request_id: i32) -> Result<Vec<u8>, QueryError> {
    opmsg::encode(body, request_id).map_err(|e| QueryError::Failed(e.to_string()))
}

fn grpc_error(error: GrpcError) -> QueryError {
    match error {
        GrpcError::Timeout(after) => QueryError::Timeout(after),
        GrpcError::Endpoint(..)
        | GrpcError::Path(_)
        | GrpcError::Header(_)
        | GrpcError::StreamClosed
        | GrpcError::Task(_) => QueryError::Failed(error.to_string()),
    }
}

/// An `ok: 0` reply becomes an error; code 489 is load shedding.
fn check_ok(body: Document) -> Result<Document, QueryError> {
    let ok = match body.get("ok") {
        Some(Bson::Double(v)) => *v == 1.0,
        Some(Bson::Int32(v)) => *v == 1,
        Some(Bson::Int64(v)) => *v == 1,
        Some(Bson::Boolean(v)) => *v,
        _other => false,
    };
    if ok {
        return Ok(body);
    }
    let message = body.get_str("errmsg").unwrap_or("no errmsg").to_owned();
    match body.get_i32("code") {
        Ok(SHED_CODE) => Err(QueryError::Shed(message)),
        Ok(code) => Err(QueryError::Failed(format!("code {code}: {message}"))),
        Err(_missing) => Err(QueryError::Failed(message)),
    }
}

fn batch(body: &Document) -> Result<Batch, QueryError> {
    let cursor = body
        .get_document("cursor")
        .map_err(|_missing| QueryError::Failed(format!("reply without a cursor: {body}")))?;
    let cursor_id = match cursor.get("id") {
        Some(Bson::Int64(id)) => *id,
        Some(Bson::Int32(id)) => i64::from(*id),
        _other => {
            return Err(QueryError::Failed(format!(
                "cursor without an id: {cursor}"
            )));
        }
    };
    let documents = cursor
        .get_array("nextBatch")
        .or_else(|_| cursor.get_array("firstBatch"))
        .map_err(|_missing| QueryError::Failed(format!("cursor without a batch: {cursor}")))?
        .iter()
        .filter_map(|d| d.as_document().cloned())
        .collect();
    let meta = body
        .get_document("vars")
        .ok()
        .and_then(|vars| vars.get_document("SEARCH_META").ok())
        .cloned();
    Ok(Batch {
        cursor_id,
        documents,
        meta,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_batch_with_meta() {
        let body = doc! {
            "cursor": { "id": 7_i64, "ns": "a.b", "nextBatch": [ { "_id": 1, "$searchScore": 1.5 } ] },
            "vars": { "SEARCH_META": { "count": { "total": 3_i64 } } },
            "ok": 1.0,
        };
        let batch = batch(&check_ok(body).unwrap()).unwrap();
        assert_eq!(batch.cursor_id, 7);
        assert_eq!(
            batch.documents,
            vec![doc! { "_id": 1, "$searchScore": 1.5 }]
        );
        assert_eq!(batch.meta, Some(doc! { "count": { "total": 3_i64 } }));
    }

    #[test]
    fn code_489_is_load_shedding() {
        let shed = check_ok(doc! { "ok": 0.0, "code": 489, "errmsg": "too busy" });
        assert!(matches!(shed, Err(QueryError::Shed(m)) if m == "too busy"));
        let other = check_ok(doc! { "ok": 0.0, "code": 2, "errmsg": "bad" });
        assert!(matches!(other, Err(QueryError::Failed(_))));
    }
}
