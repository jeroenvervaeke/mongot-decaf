//! Reads the oplog window of the sync source (`ReplicationOptimeUpdater.recordOplogMetrics`).

use bson::{Document, Timestamp, doc};
use serde::Deserialize;

use super::mongod::{Failure, Mongod};

/// Shows the window from the oldest entry of the oplog of `mongod` to `majority`, its
/// majority-committed optime.
pub async fn measure(mongod: &Mongod, majority: Timestamp) -> Result<(), Failure> {
    crate::metrics::oplog::set(oldest(mongod).await?, majority);
    Ok(())
}

#[derive(Deserialize)]
struct Reply {
    cursor: Batch,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Batch {
    first_batch: Vec<Document>,
}

/// The time of the oldest entry of the oplog (`MongoDbOplog.getOldestTimestamp`).
async fn oldest(mongod: &Mongod) -> Result<Timestamp, Failure> {
    let find = doc! {"find": "oplog.rs", "filter": {}, "sort": {"$natural": 1}, "projection": {"ts": 1}, "limit": 1, "singleBatch": true};
    let reply: Reply = mongod.run("local", find, None).await?;
    let oldest = reply.cursor.first_batch.first().and_then(|entry| entry.get_timestamp("ts").ok());
    oldest.ok_or_else(Failure::malformed_reply)
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use super::*;
    use crate::fake_mongod::{self, cursor, hello};
    use crate::metrics::oplog::OPLOG;

    struct Oplog;

    impl fake_mongod::Answer for Oplog {
        async fn answer(&self, command: Document, address: SocketAddr) -> Document {
            match command.keys().next().map(String::as_str) {
                Some("find") => cursor(0, vec![doc! {"ts": Timestamp { time: 1000, increment: 3 }}]),
                _ => hello(address),
            }
        }
    }

    #[tokio::test]
    async fn the_window_reaches_from_the_oldest_entry_of_the_oplog_to_the_majority_optime() {
        let mongod = Mongod::new(fake_mongod::client(fake_mongod::start(Arc::new(Oplog)).await, 1));
        measure(&mongod, Timestamp { time: 1216, increment: 1 }).await.unwrap();
        assert_eq!((OPLOG.oldest.get(), OPLOG.window.get()), (1000.0, 216.0));
    }
}
