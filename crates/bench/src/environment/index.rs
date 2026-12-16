//! Search indexes through `manageSearchIndex`, as `mongod` forwards them: create, list status,
//! and wait for a status.

use std::time::{Duration, Instant};

use bson::{Bson, Document, doc};
use runner::grpc::{ChannelOptions, GrpcClient, UnaryReply, paths};

use super::BenchEnv;
use crate::client::Target;
use crate::workload::IndexType;

/// How often index status is polled.
const POLL: Duration = Duration::from_millis(200);

/// The collection an index belongs to, with its UUID.
pub type IndexTarget = Target;

#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    #[error("{0} is not a db.collection namespace")]
    Namespace(String),
    #[error("collection {0} does not exist")]
    NoCollection(String),
    #[error("listCollections failed: {0}")]
    List(String),
    #[error("manageSearchIndex failed: {0}")]
    Manage(String),
    #[error("index {name} is {seen}, not {wanted}, after {after:?}")]
    Timeout {
        name: String,
        seen: String,
        wanted: String,
        after: Duration,
    },
}

impl BenchEnv {
    /// The collection of `ns` with its UUID, as `mongod` sends it to mongot.
    pub async fn target(&self, ns: &str) -> Result<Target, IndexError> {
        let (db, collection) = ns
            .split_once('.')
            .ok_or_else(|| IndexError::Namespace(ns.to_owned()))?;
        let reply = self
            .replset()
            .command(
                db,
                doc! { "listCollections": 1, "filter": { "name": collection } },
            )
            .await
            .map_err(|e| IndexError::List(e.to_string()))?;
        let uuid = reply
            .get_document("cursor")
            .ok()
            .and_then(|c| c.get_array("firstBatch").ok())
            .and_then(|b| b.first())
            .and_then(Bson::as_document)
            .and_then(|info| info.get_document("info").ok())
            .and_then(|info| match info.get("uuid") {
                Some(Bson::Binary(binary)) => binary.to_uuid().ok(),
                _other => None,
            })
            .ok_or_else(|| IndexError::NoCollection(ns.to_owned()))?;
        Ok(Target {
            db: db.to_owned(),
            collection: collection.to_owned(),
            uuid,
        })
    }
}

/// Creates a search index.
pub async fn create(
    client: &mut GrpcClient,
    target: &Target,
    name: &str,
    kind: IndexType,
    definition: Document,
) -> Result<(), IndexError> {
    let kind = match kind {
        IndexType::Search => "search",
        IndexType::VectorSearch => "vectorSearch",
    };
    let reply = manage(
        client,
        target,
        doc! {
            "createSearchIndexes": &target.collection,
            "indexes": [{ "name": name, "type": kind, "definition": definition }],
        },
    )
    .await?;
    if ok(&reply) {
        Ok(())
    } else {
        Err(IndexError::Manage(reply.to_string()))
    }
}

/// Polls until the index has `wanted` status. A failed poll, such as while mongot starts, is
/// retried until the timeout.
pub async fn wait_status(
    client: &mut GrpcClient,
    target: &Target,
    name: &str,
    wanted: &str,
    timeout: Duration,
) -> Result<Duration, IndexError> {
    let started = Instant::now();
    loop {
        let seen = match status(client, target, name).await {
            Ok(seen) if seen == wanted => return Ok(started.elapsed()),
            Ok(seen) => seen,
            Err(e) => format!("unknown ({e})"),
        };
        if started.elapsed() > timeout {
            return Err(IndexError::Timeout {
                name: name.to_owned(),
                seen,
                wanted: wanted.to_owned(),
                after: timeout,
            });
        }
        tokio::time::sleep(POLL).await;
    }
}

/// The index's status, or `DOES_NOT_EXIST`.
pub async fn status(
    client: &mut GrpcClient,
    target: &Target,
    name: &str,
) -> Result<String, IndexError> {
    let reply = manage(
        client,
        target,
        doc! { "$listSearchIndexes": { "name": name } },
    )
    .await?;
    let first = reply
        .get_document("cursor")
        .ok()
        .and_then(|c| c.get_array("firstBatch").ok())
        .and_then(|b| b.first())
        .and_then(Bson::as_document);
    match first {
        None => Ok("DOES_NOT_EXIST".to_owned()),
        Some(index) => index
            .get_str("status")
            .map(str::to_owned)
            .map_err(|_missing| IndexError::Manage(format!("list reply without status: {reply}"))),
    }
}

async fn manage(
    client: &mut GrpcClient,
    target: &Target,
    user_command: Document,
) -> Result<Document, IndexError> {
    let command = doc! {
        "manageSearchIndex": &target.collection,
        "$db": &target.db,
        "collectionUUID": target.uuid,
        "userCommand": user_command,
    };
    let bytes = command
        .to_vec()
        .map_err(|e| IndexError::Manage(e.to_string()))?;
    match client
        .unary(paths::MANAGE, &[], &ChannelOptions::default(), bytes.into())
        .await
        .map_err(|e| IndexError::Manage(e.to_string()))?
    {
        UnaryReply::Message { bytes, .. } => {
            Document::from_reader(bytes.as_ref()).map_err(|e| IndexError::Manage(e.to_string()))
        }
        UnaryReply::Failed(status) => Err(IndexError::Manage(format!(
            "{}: {}",
            runner::grpc::code_name(status.code),
            status.message
        ))),
    }
}

fn ok(reply: &Document) -> bool {
    matches!(reply.get("ok"), Some(Bson::Int32(1)))
        || matches!(reply.get("ok"), Some(Bson::Double(v)) if *v == 1.0)
}
