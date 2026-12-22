//! Reading the view alongside a scan of its collection, one window per scanned batch
//! (`AutoEmbeddingSortedIdCollectionScanner.getMatViewDocsInRange`).

use std::collections::HashMap;

use bson::{Bson, Document, Timestamp, doc};

use crate::engine::id_key;
use crate::replication::mongod::{Failure, Mongod};

/// How the view is read while a scan cursor of its collection is open.
pub struct ScanRead {
    /// The client of the scan, which reads the view too (`getAutoEmbeddingResyncMongoClient`).
    mongod: Mongod,
    /// The time the scan reads the collection after.
    read_after: Timestamp,
    /// The next window is the first of the cursor, which starts with the last document the view
    /// was compared up to.
    first_page: bool,
    /// The collection has no more after the next batch, so the next window reaches the end of
    /// the view.
    last_page: bool,
}

impl ScanRead {
    pub fn new(mongod: Mongod, read_after: Timestamp) -> Self {
        Self { mongod, read_after, first_page: true, last_page: false }
    }

    /// Whether the next window is the first of the cursor.
    pub fn is_first_page(&self) -> bool {
        self.first_page
    }

    /// Whether the window that reaches the end of the view is still to be read.
    pub fn is_last_page(&self) -> bool {
        self.last_page
    }

    /// Told when the scan cursor has no more after the batch it fetched last.
    pub fn exhausted(&mut self) {
        self.last_page = true;
    }

    /// The documents of the view `name` after `from`, or from it on the first page, up to
    /// `upper` unless this is the last page, by the bytes of their `_id`.
    pub async fn next(&mut self, name: &str, from: Bson, upper: Option<Bson>) -> Result<HashMap<Vec<u8>, Document>, Failure> {
        let lower = bound(if std::mem::take(&mut self.first_page) { "$gte" } else { "$gt" }, from);
        let filter = match upper {
            Some(upper) if !std::mem::take(&mut self.last_page) => doc! {"$and": [lower, bound("$lte", upper)]},
            _ => lower,
        };
        self.last_page = false;
        let by_id = doc! {"_id": 1};
        let read_concern = doc! {"level": "majority", "afterClusterTime": self.read_after};
        let command = doc! {"find": name, "sort": by_id.clone(), "hint": by_id, "filter": filter, "readConcern": read_concern};
        let (mut cursor, first) = self.mongod.open::<Document>(crate::store::DATABASE, command).await?;
        let mut found = first.documents;
        while cursor.is_open() {
            found.extend(cursor.more::<Document>().await?.documents);
        }
        Ok(found.into_iter().map(|document| (id_key(document.get("_id").unwrap_or(&Bson::Null)), document)).collect())
    }
}

/// `$expr` compares across BSON types, so the window holds for every `_id` type.
fn bound(operator: &str, id: Bson) -> Document {
    doc! {"$expr": {operator: ["$_id", {"$literal": id}]}}
}
