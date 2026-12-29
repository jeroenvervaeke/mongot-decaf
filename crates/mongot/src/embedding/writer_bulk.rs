//! The bulk writes of a view writer, retried as the reference does, and the mongod errors
//! that it counts.

use bson::{Document, doc};

use super::{RETRY_WAIT, ViewWriter};
use crate::metrics::embedding::stored;
use crate::metrics::summary;
use crate::replication::mongod::{Cause, Failure, RETRYABLE_CODES};
use crate::store::{DATABASE, MetadataError};

const WRITE_ATTEMPTS: u32 = 3;
const DUPLICATE_KEY: i32 = 11000;
/// The error codes of mongod that are counted, each with its counter and the reason it gives a
/// view that cannot be resolved (`MaterializedViewTransientException.Reason`).
const COUNTED_CODES: [(i32, &str, &str); 6] = [
    (14031, "mongodDiskFullErrors", "EXCEEDED_DISK_LIMIT"),
    (371, "mongodUserWritesBlockedErrors", "USER_WRITES_BLOCKED"),
    (433, "mongodSystemOverloadErrors", "SYSTEM_OVERLOADED"),
    (449, "mongodSystemOverloadErrors", "SYSTEM_OVERLOADED"),
    (450, "mongodSystemOverloadErrors", "SYSTEM_OVERLOADED"),
    (473, "mongodSystemOverloadErrors", "SYSTEM_OVERLOADED"),
];

impl ViewWriter {
    /// Runs unordered, majority-acknowledged statements, and those that failed for a moment again.
    pub(super) async fn write(&self, command: &str, list: &str, mut statements: Vec<Document>) -> Result<(), Failure> {
        let mut problem =
            Cause::own(0, "Failed to write to materialized view due to too many sub-retry attempts, will retry the whole batch.");
        for _ in 0..WRITE_ATTEMPTS {
            if statements.is_empty() {
                return Ok(());
            }
            self.access.limiter.acquire().await;
            let mut body = doc! {command: &self.name};
            body.insert(list, &statements);
            body.extend(doc! {"ordered": false, "writeConcern": {"w": "majority"}});
            record_bulk_write(&statements);
            let access = self.access.clone();
            let written = async move { access.mongod.run::<Reply>(DATABASE, body, None).await };
            let request = self
                .requests
                .spawn(stored("materializedViewWriter.materializedViewCollection", "materializedViewBulkWrite", written))
                .await;
            match request.unwrap_or_else(|e| Err(Failure::Transient(Cause::own(0, &e.to_string())))) {
                Ok(reply) => {
                    let failed = reply.write_errors;
                    if !failed.is_empty() {
                        crate::metrics::count("materializedViewWriter.partialBulkWriteErrors", &[]);
                    }
                    failed.iter().for_each(|error| count(error.code));
                    if failed.iter().any(|error| error.code == DUPLICATE_KEY) {
                        return Err(Failure::Fenced);
                    }
                    if let Some(error) = failed.iter().find(|e| !RETRYABLE_CODES.contains(&e.code) && !is_counted(e.code)) {
                        let problem = format!("Failed to write to materialized view due to non-retryable error: {}", error.errmsg);
                        return Err(Failure::Rejected(problem));
                    }
                    statements = failed.iter().filter_map(|error| statements.get(error.index).cloned()).collect();
                }
                Err(Failure::Transient(cause) | Failure::Resync(cause)) => {
                    count(cause.code);
                    let retried = RETRYABLE_CODES.contains(&cause.code) && !is_counted(cause.code);
                    problem = cause;
                    if !retried {
                        break;
                    }
                    tokio::time::sleep(RETRY_WAIT).await;
                }
                Err(other) => return Err(other),
            }
        }
        if statements.is_empty() { Ok(()) } else { Err(Failure::Transient(problem)) }
    }
}

#[derive(serde::Deserialize)]
struct Reply {
    #[serde(rename = "writeErrors", default)]
    write_errors: Vec<WriteError>,
}

#[derive(serde::Deserialize)]
struct WriteError {
    index: usize,
    code: i32,
    errmsg: String,
}

fn record_bulk_write(statements: &[Document]) {
    let bytes = statements.iter().filter_map(|statement| bson::serialize_to_vec(statement).ok()).map(|bytes| bytes.len()).sum::<usize>();
    let whole = |count: usize| u64::try_from(count).unwrap_or(u64::MAX);
    summary("materializedViewWriter.bulkWriteNumDocs", &[]).record(whole(statements.len()));
    summary("materializedViewWriter.bulkWritePayloadSize", &[]).record(whole(bytes));
}

/// Why the view's collection could not be resolved, from the failure `error`.
pub(super) fn unresolved(error: &MetadataError) -> &'static str {
    let reason = COUNTED_CODES.iter().find(|(code, ..)| Some(*code) == error.code()).map(|(.., reason)| *reason);
    reason.unwrap_or("COLLECTION_RESOLUTION_FAILED")
}

fn is_counted(code: i32) -> bool {
    COUNTED_CODES.iter().any(|(counted, ..)| *counted == code)
}

fn count(code: i32) {
    if let Some((_, counter, _)) = COUNTED_CODES.iter().find(|(counted, ..)| *counted == code) {
        crate::metrics::count(&format!("materializedViewWriter.{counter}"), &[]);
    }
}
