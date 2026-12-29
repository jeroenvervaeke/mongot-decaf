//! What a search index keeps of the source of a document: what Lucene stores in the reference,
//! which is the `_id`, the values of string fields with `store` (the default) and of autocomplete
//! fields, and the `storedSource` of the root and of each embedded document
//! (`IndexableFieldFactory`, `StoredDocumentBuilder`). The values of the keys of an index sort are
//! kept too, as merges order documents by them, and so are the documents along the paths of
//! embedded documents, which are found in the source by counting them.

use std::collections::HashMap;

use bson::{Bson, Document};

use super::mappings::{Definition, FieldType};
use super::stored_source::StoredSource;

/// Gives what is kept of documents of one index.
pub struct Keeper<'a> {
    definition: &'a Definition,
    /// The `storedSource` of the root, under `None`, and of the embedded documents at each path.
    stored: HashMap<Option<String>, Option<StoredSource>>,
    /// What is kept at each path met so far.
    rules: HashMap<String, Rule>,
}

/// What is kept of the values at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rule {
    Whole,
    /// Documents and arrays with what is kept of their values, and strings when `strings` says so.
    Parts {
        strings: Keep,
        empty: Keep,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Keep {
    Yes,
    No,
}

impl<'a> Keeper<'a> {
    pub fn new(definition: &'a Definition) -> Self {
        Self { definition, stored: HashMap::new(), rules: HashMap::new() }
    }

    /// The part of `document` that the index keeps, in the same order and nesting.
    pub fn kept(&mut self, document: &Document) -> Document {
        self.fields(document, "")
    }

    fn fields(&mut self, document: &Document, prefix: &str) -> Document {
        let mut kept = Document::new();
        for (key, value) in document {
            let path = format!("{prefix}{key}");
            if let Some(value) = self.value(value, &path) {
                kept.insert(key.clone(), value);
            }
        }
        kept
    }

    fn value(&mut self, value: &Bson, path: &str) -> Option<Bson> {
        let Rule::Parts { strings, empty } = self.rule(path) else {
            return Some(value.clone());
        };
        let kept = match value {
            Bson::Document(fields) => Bson::Document(self.fields(fields, &format!("{path}."))),
            Bson::Array(items) => Bson::Array(items.iter().filter_map(|item| self.value(item, path)).collect()),
            Bson::String(_) if strings == Keep::Yes => return Some(value.clone()),
            _ => return None,
        };
        let is_empty =
            matches!(&kept, Bson::Document(fields) if fields.is_empty()) || matches!(&kept, Bson::Array(items) if items.is_empty());
        (!is_empty || empty == Keep::Yes).then_some(kept)
    }

    fn rule(&mut self, path: &str) -> Rule {
        if let Some(rule) = self.rules.get(path) {
            return *rule;
        }
        let keep = |yes: bool| if yes { Keep::Yes } else { Keep::No };
        let rule = if path == "_id" || self.is_whole(path) {
            Rule::Whole
        } else {
            Rule::Parts { strings: keep(self.is_stored_string(path)), empty: keep(self.is_structure(path)) }
        };
        self.rules.insert(path.to_owned(), rule);
        rule
    }

    /// Whether the value at `path` is kept with everything in it.
    fn is_whole(&mut self, path: &str) -> bool {
        let is_sort_key = self.definition.order.as_ref().is_some_and(|order| order.has_key(path));
        is_sort_key || self.stored_sources(path).iter().any(|(stored, relative)| stored.keeps_whole(relative))
    }

    /// Whether a document or array at `path` is kept also when nothing in it is.
    fn is_structure(&mut self, path: &str) -> bool {
        let nests = |kind: &FieldType| matches!(kind, FieldType::Document(_) | FieldType::EmbeddedDocuments(_));
        let on_embedded_path = self.definition.has_embedded() && self.definition.types(path).iter().any(nests);
        on_embedded_path || self.stored_sources(path).iter().any(|(stored, relative)| stored.reaches(relative))
    }

    fn is_stored_string(&self, path: &str) -> bool {
        let stores = |mapping: &super::mappings::StringMapping| mapping.store != Some(false);
        let string = self.definition.string(path).is_some_and(|mapping| stores(mapping) || mapping.multi.values().any(stores));
        string || self.definition.autocomplete(path).is_some()
    }

    /// The `storedSource` of the root and of every embedded document that `path` is in, each with
    /// the path relative to its document.
    fn stored_sources<'p>(&mut self, path: &'p str) -> Vec<(&StoredSource, &'p str)> {
        let parents = std::iter::successors(path.rsplit_once('.'), |(parent, _)| parent.rsplit_once('.')).map(|(parent, _)| parent);
        let embedded: Vec<&str> = parents.filter(|parent| self.definition.is_embedded(parent)).collect();
        let (definition, stored) = (&self.definition.document, &mut self.stored);
        for scope in embedded.iter().map(|scope| Some(*scope)).chain([None]) {
            stored.entry(scope.map(str::to_owned)).or_insert_with(|| StoredSource::of(definition, scope));
        }
        let relative = |scope: &str| path.get(scope.len() + 1..).unwrap_or_default();
        let scoped = embedded.iter().map(|scope| (stored.get(&Some((*scope).to_owned())), relative(scope)));
        let all = scoped.chain([(stored.get(&None), path)]);
        all.filter_map(|(stored, relative)| Some((stored?.as_ref()?, relative))).collect()
    }
}

#[cfg(test)]
#[path = "kept_tests.rs"]
mod tests;
