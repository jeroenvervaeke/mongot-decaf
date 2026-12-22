//! Which texts an update of a source document is embedded again for (`ChangeStreamDocumentUtils
//! .getDocumentEvent`, `AutoEmbeddingDocumentUtils`). An insert, a replace and most updates embed
//! every text of the document. An update that sets only embedded texts embeds those, and one
//! that changes only copied fields embeds nothing: both are written as a `$set`. For an index
//! on a view, the view's [`Dependencies`] tell which texts an update changes.

use bson::{Bson, Document};

use super::dependencies::{Dependencies, ViewDecision};
use super::writer::text;
use crate::definition::{AutoEmbedding, get};

/// The paths an update changed, from its `updateDescription`.
pub struct Update<'a> {
    pub updated: &'a Document,
    /// The removed fields and the truncated arrays.
    pub removed: Vec<&'a str>,
}

/// How an update is written to the materialized view.
#[derive(Debug, Clone, PartialEq)]
pub enum Write {
    /// The view document is replaced, with every text embedded again. `fallback` says why a
    /// `$set` was not correct, when the reference counts it, and `view` how the dependencies of
    /// an index on a view decided.
    Full { fallback: Option<Fallback>, view: Option<ViewDecision> },
    /// A `$set` of the copied fields and of the embeddings of these embedded paths.
    Partial(Vec<String>),
}

/// Why an update or a replace is written in full when a `$set` may have been possible
/// (`PartialEmbedFallbackReason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fallback {
    NullUpdateDescription,
    /// Never: an update without a document is a delete.
    NullFullDocument,
    NoChannelsReported,
    /// Never: an index with autoEmbed fields cannot be dynamic.
    UnsupportedFieldMapping,
    DestructiveIndexedTouch,
    AncestorOverwrite,
    OverlappingEmbeds,
    IndirectEmbedTouch,
    ArrayTraversal,
    /// Never: the document is already parsed.
    TextExtractionFailed,
    EmptyNewValue,
    ReplaceEvent,
    /// Never: the copied fields are read from a parsed document.
    FilterExtractionFailed,
    /// Never: there is no setting that forces the full write.
    FeatureFlagForcedFullUpdate,
    NestedFilterRemapping,
    IntraBatchPredecessorRequiresFull,
}

impl Fallback {
    /// Every reason, in the reference's order.
    pub const ALL: [Self; 16] = [
        Self::NullUpdateDescription,
        Self::NullFullDocument,
        Self::NoChannelsReported,
        Self::UnsupportedFieldMapping,
        Self::DestructiveIndexedTouch,
        Self::AncestorOverwrite,
        Self::OverlappingEmbeds,
        Self::IndirectEmbedTouch,
        Self::ArrayTraversal,
        Self::TextExtractionFailed,
        Self::EmptyNewValue,
        Self::ReplaceEvent,
        Self::FilterExtractionFailed,
        Self::FeatureFlagForcedFullUpdate,
        Self::NestedFilterRemapping,
        Self::IntraBatchPredecessorRequiresFull,
    ];
}

impl AutoEmbedding {
    /// How an update of `document` is written. `view` holds the dependencies of an index on a
    /// view. `update` is missing when mongod sent none.
    pub fn write(&self, view: Option<&Dependencies>, update: Option<&Update>, document: &Document) -> Write {
        self.partial(view, update, document).map_or_else(|full| full, Write::Partial)
    }

    /// Whether an update needs the full write also when a newer event of its document is applied
    /// in its place (`eventRequiresAutoEmbedFullUpdate`).
    pub fn requires_full(&self, view: Option<&Dependencies>, update: Option<&Update>) -> bool {
        let Some(update) = update else { return true };
        let changes_texts = view.map_or_else(|| self.requires_embedding(update), |view| view.requires_full(update));
        changes_texts || self.unsafe_for_a_set(update).is_some()
    }

    /// The dependencies of this index's texts and copied fields through the stages of its view.
    pub fn dependencies(&self, stages: &[Document]) -> Dependencies {
        let copied: Vec<&str> = self.copied().iter().map(String::as_str).collect();
        Dependencies::derive(stages, &self.embedded().collect::<Vec<_>>(), &copied)
    }

    /// The embedded paths a `$set` of an update carries, or the full write and why.
    fn partial(&self, view: Option<&Dependencies>, update: Option<&Update>, document: &Document) -> Result<Vec<String>, Write> {
        let fallback = |reason| Write::Full { fallback: reason, view: view.map(|_| ViewDecision::PartialUpdateFallback) };
        let changed = match (view, update) {
            (Some(view), update) => view.changed_texts(update).map_err(|decision| Write::Full { fallback: None, view: Some(decision) })?,
            (None, Some(update)) if !self.requires_embedding(update) => Vec::new(),
            (None, update) => self.changed_texts(update).map_err(|reason| fallback(Some(reason)))?,
        };
        // `extractChangedEmbedTexts`: mongod rejects a `$set` through an array, and a `$set`
        // cannot clear the embedding of a text that is gone.
        if changed.iter().any(|path| traverses_array(document, path)) {
            return Err(fallback(Some(Fallback::ArrayTraversal)));
        }
        if !changed.iter().all(|path| self.field(path).and_then(|field| text(document, field)).is_some()) {
            return Err(fallback(Some(Fallback::EmptyNewValue)));
        }
        if let Some(reason) = update.and_then(|update| self.unsafe_for_a_set(update)) {
            return Err(fallback(Some(reason)));
        }
        if changed.is_empty() && self.copy(document).is_empty() {
            return Err(fallback(None));
        }
        Ok(changed)
    }

    /// `requiresEmbeddingGeneration`: whether the update may change an embedded text.
    fn requires_embedding(&self, update: &Update) -> bool {
        let mut affected = update.updated.keys().map(String::as_str).chain(update.removed.iter().copied()).peekable();
        affected.peek().is_none() || affected.any(|path| may_affect(path, self.embedded()))
    }

    /// `computePartialEmbedChangedTexts`: the embedded paths an update sets, or why only a full
    /// write is correct.
    fn changed_texts(&self, update: Option<&Update>) -> Result<Vec<String>, Fallback> {
        let update = update.ok_or(Fallback::NullUpdateDescription)?;
        if update.updated.is_empty() && update.removed.is_empty() {
            return Err(Fallback::NoChannelsReported);
        }
        if update.removed.iter().any(|path| may_affect(path, self.indexed())) {
            return Err(Fallback::DestructiveIndexedTouch);
        }
        let mut changed = Vec::new();
        for path in update.updated.keys() {
            if is_strict_ancestor(path, self.indexed()) {
                return Err(Fallback::AncestorOverwrite);
            }
            if self.field(path).is_some() {
                if self.embedded().any(|other| other != path && related(path, other)) {
                    return Err(Fallback::OverlappingEmbeds);
                }
                changed.push(path.clone());
            } else if may_affect(path, self.embedded()) {
                return Err(Fallback::IndirectEmbedTouch);
            }
        }
        Ok(changed)
    }

    /// `partialUpdateFallbackReason`: why a `$set` would leave a copied value behind that the
    /// source no longer has.
    fn unsafe_for_a_set(&self, update: &Update) -> Option<Fallback> {
        let is_nested = |path: &&str| self.nested_root.as_ref().is_some_and(|root| is_below(path, root));
        let (nested, top): (Vec<&str>, Vec<&str>) = self.copied().iter().map(String::as_str).partition(is_nested);
        let groups = [
            (nested, Fallback::NestedFilterRemapping, Fallback::NestedFilterRemapping),
            (top, Fallback::DestructiveIndexedTouch, Fallback::AncestorOverwrite),
        ];
        let removes = update
            .removed
            .iter()
            .find_map(|path| groups.iter().find(|(copied, ..)| may_affect(path, copied.iter().copied())).map(|(_, removed, _)| *removed));
        let overwrites = || {
            update.updated.iter().find_map(|(path, value)| {
                let drops = |copied: &Vec<&str>| {
                    is_strict_ancestor(path, copied.iter().copied()) && !keeps_below(value, path, copied.iter().copied())
                };
                groups.iter().find(|(copied, ..)| drops(copied)).map(|(.., overwritten)| *overwritten)
            })
        };
        removes.or_else(overwrites).or_else(|| self.overwrites_a_document(update))
    }

    /// `searchDocumentOverwriteFallbackReason`: a value that is neither a document nor an array
    /// set where a search index maps a document.
    fn overwrites_a_document(&self, update: &Update) -> Option<Fallback> {
        let is_scalar = |value: &Bson| !matches!(value, Bson::Document(_) | Bson::Array(_));
        let overwrites = update.updated.iter().any(|(path, value)| self.documents.contains(path) && is_scalar(value));
        overwrites.then_some(Fallback::AncestorOverwrite)
    }

    fn embedded(&self) -> impl Iterator<Item = &str> + Clone {
        self.fields.iter().map(|field| field.path.as_str())
    }

    /// The embedded and the copied paths.
    fn indexed(&self) -> impl Iterator<Item = &str> + Clone {
        self.embedded().chain(self.copied().iter().map(String::as_str))
    }
}

/// `mayAffectDeclaredField`: whether a changed path is, holds or is held by a declared one, also
/// once its array indexes are left out.
fn may_affect<'a>(path: &str, declared: impl Iterator<Item = &'a str> + Clone) -> bool {
    let touches = |path: &str| declared.clone().any(|declared| related(path, declared));
    touches(path) || without_indexes(path).is_some_and(|path| touches(&path))
}

/// `isStrictAncestorOfAny`: whether a declared path lies below `path`.
fn is_strict_ancestor<'a>(path: &str, declared: impl Iterator<Item = &'a str> + Clone) -> bool {
    let holds = |path: &str| declared.clone().any(|declared| is_below(declared, path));
    holds(path) || without_indexes(path).is_some_and(|path| holds(&path))
}

/// `replacementPreservesDeclaredFields`: whether the new value at `path` still has every
/// declared path below it.
fn keeps_below<'a>(value: &Bson, path: &str, declared: impl Iterator<Item = &'a str>) -> bool {
    if without_indexes(path).is_some() {
        return false;
    }
    let mut below = declared.filter_map(|declared| declared.strip_prefix(path)?.strip_prefix('.'));
    below.all(|relative| contains(value, &relative.split('.').collect::<Vec<_>>()))
}

/// `containsPath`: every element of an array on the way must have the rest.
fn contains(value: &Bson, segments: &[&str]) -> bool {
    let Some((first, rest)) = segments.split_first() else { return true };
    match value {
        Bson::Array(elements) => elements.iter().all(|element| contains(element, segments)),
        Bson::Document(document) => document.get(*first).is_some_and(|child| contains(child, rest)),
        _ => false,
    }
}

/// `sourcePathTraversesArray`: mongod rejects a `$set` of a dotted path through an array.
fn traverses_array(document: &Document, path: &str) -> bool {
    let segments: Vec<&str> = path.split('.').collect();
    let parents = segments.len().saturating_sub(1);
    (1..=parents).any(|end| segments.get(..end).is_some_and(|parent| matches!(get(document, &parent.join(".")), Some(Bson::Array(_)))))
}

/// `stripArrayIndexSegments`: the path without its array indexes, if it had some and more.
fn without_indexes(path: &str) -> Option<String> {
    let is_index = |segment: &&str| !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit());
    let segments: Vec<&str> = path.split('.').collect();
    let kept: Vec<&str> = segments.iter().copied().filter(|segment| !is_index(segment)).collect();
    (kept.len() < segments.len() && !kept.is_empty()).then(|| kept.join("."))
}

/// `FieldPath.isDirectRelation`: the same path, or one below the other.
pub(super) fn related(one: &str, other: &str) -> bool {
    one == other || is_below(one, other) || is_below(other, one)
}

/// `FieldPath.isChildOf`: whether `path` lies somewhere below `ancestor`.
pub(super) fn is_below(path: &str, ancestor: &str) -> bool {
    path.strip_prefix(ancestor).is_some_and(|rest| rest.starts_with('.'))
}

#[cfg(test)]
#[path = "partial_tests.rs"]
mod tests;
