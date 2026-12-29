//! Embedding the texts that the view documents of a batch want.

use bson::{Bson, Document, doc};

use super::{ViewWriter, text};
use crate::definition::AutoEmbed;
use crate::embedding::bundle::bundles;
use crate::embedding::view;
use crate::metrics::embedding::Workload;
use crate::replication::mongod::Failure;

impl ViewWriter {
    /// The statements that replace the view documents of source documents. An embedding that the
    /// stored view document has of the same text is used again. The documents that want texts
    /// are embedded in [`bundles`].
    pub(super) async fn embed(&self, documents: &[Pending], workload: Workload) -> Result<Vec<Document>, Failure> {
        let mut slots: Vec<Vec<Slot>> = documents.iter().map(|pending| self.slots(pending)).collect();
        for bundle in bundles(slots.iter().map(|slots| slots.iter().any(Slot::is_wanted))) {
            let wanted: Vec<(&AutoEmbed, &str)> = bundle
                .iter()
                .filter_map(|&position| slots.get(position))
                .flatten()
                .filter(|slot| slot.is_wanted())
                .map(|slot| (slot.field, slot.text))
                .collect();
            let embeddings = self.access.embedder.embed_bundle(wanted, workload).await?;
            for &position in &bundle {
                for slot in slots.get_mut(position).into_iter().flatten().filter(|slot| slot.is_wanted()) {
                    slot.vector = embeddings.get(slot.field, slot.text).cloned();
                }
            }
        }
        let statement = |(pending, slots): (&Pending, Vec<Slot>)| {
            let embedded: Vec<(&str, &str, Bson)> =
                slots.into_iter().filter_map(|slot| Some((slot.field.path.as_str(), slot.text, slot.vector?))).collect();
            let (document, id) = (&pending.document, pending.document.get("_id"));
            match pending.set {
                Some(_) => doc! {"q": {"_id": id}, "u": {"$set": view::partial(document, &self.definition, &embedded)}},
                None => doc! {"q": {"_id": id}, "u": view::document(document, &self.definition, &embedded), "upsert": true},
            }
        };
        Ok(documents.iter().zip(slots).map(statement).collect())
    }

    /// The text of each field the write of `pending` embeds, with the embedding that its stored
    /// view document has of it.
    fn slots<'a>(&'a self, pending: &'a Pending) -> Vec<Slot<'a>> {
        let Pending { document, stored, set } = pending;
        let is_written = |field: &&AutoEmbed| set.as_ref().is_none_or(|paths| paths.contains(&field.path));
        let slot = |field: &'a AutoEmbed| {
            let text = text(document, field)?;
            let path = field.path.as_str();
            let vector = view::embedding(stored, path).filter(|_| view::stored_hash(stored, path) == Some(&view::text_hash(text)));
            Some(Slot { field, text, vector: vector.cloned() })
        };
        self.definition.fields.iter().filter(is_written).filter_map(slot).collect()
    }
}

/// A source document to write to the view, with the view document stored for it when that was
/// read, and the embedded paths of a `$set` when the write is one.
pub(super) struct Pending {
    pub document: Document,
    pub stored: Document,
    pub set: Option<Vec<String>>,
}

/// The text of one field of a document, and its embedding once it is known.
struct Slot<'a> {
    field: &'a AutoEmbed,
    text: &'a str,
    vector: Option<Bson>,
}

impl Slot<'_> {
    fn is_wanted(&self) -> bool {
        self.vector.is_none()
    }
}
