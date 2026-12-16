//! Writes for loaded datasets: inserts and updates take their text from the held-out rows, in
//! order, so they look like the rest of the data.

use bson::{Document, doc};
use futures::TryStreamExt;
use mongodb::Collection;

use crate::load::WriteSource;

/// The held-out rows of a collection, used in turn.
pub struct HeldOut {
    rows: Vec<Document>,
    /// The field an update sets.
    update_field: String,
    next: usize,
}

impl HeldOut {
    /// Reads every held-out row. `update_field` is the text field updates set.
    pub async fn read(
        collection: &Collection<Document>,
        update_field: &str,
    ) -> Result<Self, mongodb::error::Error> {
        let rows: Vec<Document> = collection
            .find(doc! {})
            .sort(doc! { "_id": 1 })
            .await?
            .try_collect()
            .await?;
        Ok(Self {
            rows,
            update_field: update_field.to_owned(),
            next: 0,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    fn take(&mut self) -> Document {
        let row = self
            .rows
            .get(self.next % self.rows.len().max(1))
            .cloned()
            .unwrap_or_default();
        self.next += 1;
        row
    }
}

impl WriteSource for HeldOut {
    fn document(&mut self) -> Document {
        let mut row = self.take();
        row.remove("_id");
        row
    }

    fn update(&mut self) -> Document {
        let row = self.take();
        let text = row
            .get(&self.update_field)
            .cloned()
            .unwrap_or(bson::Bson::Null);
        doc! { self.update_field.clone(): text }
    }
}
