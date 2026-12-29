//! `storedSource`: the part of a document that an index keeps and `returnStoredSource` returns
//! (`StoredSourceDefinition`, `StoredDocumentBuilder`).

use bson::{Bson, Document};

/// The paths to keep, or the paths to leave out of everything.
#[derive(Debug, PartialEq)]
pub struct StoredSource {
    listed: Vec<String>,
    mode: Mode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Include,
    Exclude,
}

impl StoredSource {
    /// What an index definition stores of root documents, or of the documents embedded at
    /// `scope`; `None` when it stores nothing.
    pub fn of(definition: &Document, scope: Option<&str>) -> Option<Self> {
        let place = scope.map_or(Some(definition), |scope| mapping(definition, scope));
        let (listed, mode) = match place?.get("storedSource")? {
            Bson::Boolean(true) => return Some(Self { listed: Vec::new(), mode: Mode::Exclude }),
            Bson::Document(paths) => match (paths.get_array("include"), paths.get_array("exclude")) {
                (Ok(paths), _) => (paths, Mode::Include),
                (_, Ok(paths)) => (paths, Mode::Exclude),
                _ => return None,
            },
            _ => return None,
        };
        Some(Self { listed: listed.iter().filter_map(Bson::as_str).map(str::to_owned).collect(), mode })
    }

    /// Whether the value at a path is stored as a whole.
    pub fn keeps(&self, path: &str) -> bool {
        self.listed.iter().any(|listed| is_below(path, listed)) == (self.mode == Mode::Include)
    }

    /// Whether the value at a path is in the stored part as a whole, `_id` included.
    pub fn keeps_whole(&self, path: &str) -> bool {
        self.keeps(path) || (path == "_id" && self.mode == Mode::Include)
    }

    /// Whether the stored part has a document or array at a path for paths below it, also when
    /// nothing below is there.
    pub fn reaches(&self, path: &str) -> bool {
        self.mode == Mode::Include && self.listed.iter().any(|listed| is_below(listed, path))
    }

    /// The stored part of a document.
    pub fn project(&self, document: &Document) -> Document {
        self.fields(document, "")
    }

    fn fields(&self, document: &Document, prefix: &str) -> Document {
        let kept = |(key, value): (&String, &Bson)| Some((key.clone(), self.value(value, &format!("{prefix}{key}"))?));
        document.iter().filter_map(kept).collect()
    }

    fn value(&self, value: &Bson, path: &str) -> Option<Bson> {
        let (stored, reaches) = (self.keeps_whole(path), self.reaches(path));
        match value {
            _ if !stored && !reaches => None,
            Bson::Document(fields) => Some(self.fields(fields, &format!("{path}.")).into()),
            Bson::Array(items) => Some(items.iter().filter_map(|item| self.value(item, path)).collect::<Vec<_>>().into()),
            value => stored.then(|| value.clone()),
        }
    }
}

/// Whether a path is another one or below it.
fn is_below(path: &str, parent: &str) -> bool {
    path.strip_prefix(parent).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// The `embeddedDocuments` mapping at a path.
fn mapping<'d>(definition: &'d Document, path: &str) -> Option<&'d Document> {
    let mut found = None;
    let mut fields = definition.get_document("mappings").ok();
    for name in path.split('.') {
        let types = match fields?.get_document("fields").ok()?.get(name)? {
            Bson::Array(types) => types.as_slice(),
            one => std::slice::from_ref(one),
        };
        let nested = |kind: &&Document| matches!(kind.get_str("type"), Ok("document" | "embeddedDocuments"));
        found = types.iter().filter_map(Bson::as_document).find(nested);
        fields = found;
    }
    found.filter(|kind| kind.get_str("type").is_ok_and(|kind| kind == "embeddedDocuments"))
}

/// The values of a document at a dotted path; arrays on the way contribute each of their elements.
pub fn values<'a>(document: &'a Document, path: &str) -> Vec<&'a Bson> {
    fn collect<'a>(value: &'a Bson, path: &str, found: &mut Vec<&'a Bson>) {
        match value {
            Bson::Array(items) => items.iter().for_each(|item| collect(item, path, found)),
            other if path.is_empty() => found.push(other),
            Bson::Document(document) => descend(document, path, found),
            _ => {}
        }
    }
    fn descend<'a>(document: &'a Document, path: &str, found: &mut Vec<&'a Bson>) {
        let (head, rest) = path.split_once('.').unwrap_or((path, ""));
        if let Some(value) = document.get(head) {
            collect(value, rest, found);
        }
    }
    let mut found = Vec::new();
    descend(document, path, &mut found);
    found
}

/// The value at a dotted path as it is stored: arrays on the way give an array of their elements'
/// values.
pub fn value(document: &Document, path: &str) -> Option<Bson> {
    let Some((head, rest)) = path.split_once('.') else {
        return document.get(path).cloned();
    };
    match document.get(head)? {
        Bson::Document(inner) => value(inner, rest),
        Bson::Array(items) => Some(items.iter().filter_map(|item| value(item.as_document()?, rest)).collect::<Vec<_>>().into()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;

    #[rstest::rstest]
    #[case(doc! {"storedSource": true}, Some(doc! {"_id": 1, "a": {"b": 1, "c": 2}, "l": [{"b": 1, "c": 2}, 3]}))]
    #[case(doc! {"storedSource": false}, None)]
    #[case(doc! {}, None)]
    #[case(doc! {"storedSource": {"include": ["a.b", "l.c"]}}, Some(doc! {"_id": 1, "a": {"b": 1}, "l": [{"c": 2}]}))]
    #[case(doc! {"storedSource": {"exclude": ["a.b", "l"]}}, Some(doc! {"_id": 1, "a": {"c": 2}}))]
    fn an_index_stores_the_paths_its_definition_names(#[case] definition: Document, #[case] expected: Option<Document>) {
        let document = doc! {"_id": 1, "a": {"b": 1, "c": 2}, "l": [{"b": 1, "c": 2}, 3]};
        assert_eq!(StoredSource::of(&definition, None).map(|stored| stored.project(&document)), expected);
    }

    #[test]
    fn embedded_documents_have_a_stored_source_of_their_own() {
        let items = doc! {"type": "embeddedDocuments", "storedSource": {"include": ["sku"]}};
        let definition = doc! {"mappings": {"fields": {"order": {"type": "document", "fields": {"items": items}}}}, "storedSource": true};
        let stored = StoredSource::of(&definition, Some("order.items")).unwrap();
        assert_eq!(stored.project(&doc! {"sku": "a", "qty": 1}), doc! {"sku": "a"});
        assert_eq!(StoredSource::of(&definition, Some("order")), None);
    }
}
