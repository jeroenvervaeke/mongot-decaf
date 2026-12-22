//! A batch of change stream events as the changes it makes
//! (`ChangeStreamDocumentUtils.handleDocumentEvents`).

use std::collections::HashSet;

use super::mongod::Failure;
use super::source::{Event, Source};
use crate::embedding::partial::Write;
use crate::live::Change;
use crate::metrics::progress::UpdateToDelete;
use crate::metrics::replication::Phase;

/// What a batch changes, and what it counts.
#[derive(Debug, Default, PartialEq)]
pub struct Decoded {
    pub changes: Vec<Change>,
    /// Per update with a post-image that was looked at: whether it changes anything the index
    /// uses.
    pub witnessed: Vec<bool>,
    /// Why updates were applied as deletes.
    pub to_delete: Vec<UpdateToDelete>,
    /// How updates and replaces were written to a materialized view.
    pub writes: Vec<Write>,
}

impl Source {
    /// The newest event that changes anything, per document, of `events` in the order they
    /// happened. An initial sync leaves out the updates that change nothing the index uses
    /// first (`BufferlessChangeStreamApplier.processBatch`).
    pub fn decode(&self, events: Vec<Event>, phase: Phase) -> Result<Decoded, Failure> {
        let is_kept = |event: &Event| event.is_document_change() && (phase == Phase::SteadyState || self.is_applicable(event));
        let events: Vec<Event> = events.into_iter().rev().filter(is_kept).collect();
        let full = self.requiring_full(&events);
        let mut changed = HashSet::new();
        let mut decoded = Decoded::default();
        for event in events {
            let key = event.key();
            if changed.contains(&key) {
                continue;
            }
            let requires_full = full.contains(&key);
            if let Some(applicable) = self.witnessed_update(&event) {
                decoded.witnessed.push(applicable || requires_full);
            }
            let to_delete = self.update_to_delete(&event);
            if let Some((change, write)) = self.change(event, requires_full)? {
                decoded.to_delete.extend(to_delete);
                decoded.writes.extend(write);
                decoded.changes.push(change);
                changed.insert(key);
            }
        }
        Ok(decoded)
    }
}
