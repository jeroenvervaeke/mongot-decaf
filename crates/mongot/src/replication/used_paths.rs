//! The paths of the documents an index uses, which decide whether an update applies to it
//! (`FieldDefinitionResolver.isUsed`).

use bson::{Bson, Document, doc};

use crate::definition::AUTO_EMBED_ROOT;

/// The paths an index uses, and how a changed path relates to one it uses.
#[derive(Clone, Debug, PartialEq)]
pub enum UsedPaths {
    /// A search index uses a path that holds, is or lies below a mapped one.
    Mapped(Vec<String>),
    /// A vector index uses its indexed fields and their ancestors
    /// (`VectorFieldDefinitionResolver.isUsed`), and any path that holds, is or lies below a stored
    /// one, which Java leaves out (fault 20 of docs/java-mongot-bugs.md).
    Fields { indexed: Vec<String>, stored: Vec<String> },
}

impl UsedPaths {
    /// Whether a changed path, cut at its first array index, is one the index uses.
    pub fn uses(&self, path: &str) -> bool {
        match self {
            Self::Mapped(used) => used.iter().any(|used| related(path, used)),
            Self::Fields { indexed, stored } => {
                let is_field_or_above = |used: &String| used == path || used.strip_prefix(path).is_some_and(|rest| rest.starts_with('.'));
                indexed.iter().any(is_field_or_above) || stored.iter().any(|used| related(path, used))
            }
        }
    }
}

/// The mapped or indexed, and the stored paths of a definition, `None` when every path is used.
pub fn of(definition: &Document) -> Option<UsedPaths> {
    fn mapped(mapping: &Document, prefix: &str, paths: &mut Vec<String>) -> bool {
        for (name, field) in mapping.get_document("fields").into_iter().flatten() {
            let path = format!("{prefix}{name}");
            let types = field.as_array().map_or_else(|| vec![field], |types| types.iter().collect());
            let nested = types.iter().filter_map(|field| field.as_document()).find(|field| field.contains_key("fields"));
            match nested {
                Some(nested) if types.len() == 1 && mapped(nested, &format!("{path}."), paths) => {}
                _ => paths.push(path),
            }
        }
        matches!(mapping.get("dynamic"), None | Some(Bson::Boolean(false)))
    }
    let stored = match definition.get("storedSource") {
        None | Some(Bson::Boolean(false)) => &[][..],
        Some(Bson::Document(stored)) => stored.get_array("include").ok()?.as_slice(),
        Some(_) => return None,
    };
    let mut paths: Vec<String> = stored.iter().filter_map(Bson::as_str).map(str::to_owned).collect();
    if let Ok(fields) = definition.get_array("fields") {
        let namespace = definition.get_document("indexNamespace").ok().into_iter();
        let indexed = fields.iter().filter_map(Bson::as_document).chain(namespace).filter_map(|field| field.get_str("path").ok());
        return Some(UsedPaths::Fields { indexed: indexed.map(str::to_owned).collect(), stored: paths });
    }
    mapped(definition.get_document("mappings").ok()?, "", &mut paths).then_some(UsedPaths::Mapped(paths))
}

fn related(a: &str, b: &str) -> bool {
    let below = |path: &str, ancestor: &str| path.strip_prefix(ancestor).is_some_and(|rest| rest.starts_with('.'));
    a == b || below(a, b) || below(b, a)
}

/// The definition of the index that follows the materialized view of `definition`
/// (`AutoEmbeddingIndexDefinitionUtils.getDerivedVectorIndexDefinition` and
/// `getDerivedSearchIndexDefinition`): every autoEmbed field becomes a vector at its path in the
/// view, and the view and stored source are gone.
pub fn derived(definition: &Document) -> Document {
    let mut derived = definition.clone();
    derived.remove("view");
    derived.remove("storedSource");
    if let Ok(fields) = derived.get_array_mut("fields") {
        for field in fields.iter_mut().filter_map(Bson::as_document_mut).filter(|field| field.get_str("type").ok() == Some("autoEmbed")) {
            let path = field.get_str("path").map(in_view).unwrap_or_default();
            field.insert("path", path);
        }
    }
    if let Ok(mappings) = derived.get_document_mut("mappings") {
        let mut embedded = Vec::new();
        without_embeds(mappings, "", &mut embedded);
        let vectors: Document = embedded.into_iter().map(|path| (path, Bson::from(doc! {"type": "vector"}))).collect();
        if !vectors.is_empty() {
            let root = doc! {"type": "document", "dynamic": false, "fields": vectors};
            let fields = mappings.entry("fields".to_owned()).or_insert_with(|| Document::new().into());
            if let Some(fields) = fields.as_document_mut() {
                fields.insert(AUTO_EMBED_ROOT, root);
            }
        }
    }
    derived
}

/// Takes the autoEmbed types out of a search mapping and collects their paths. A field left
/// without a type is dropped.
fn without_embeds(mapping: &mut Document, prefix: &str, embedded: &mut Vec<String>) {
    let Ok(fields) = mapping.get_document_mut("fields") else { return };
    let mut emptied = Vec::new();
    for (name, field) in fields.iter_mut() {
        let path = format!("{prefix}{name}");
        let was_array = field.as_array().is_some();
        let mut types = match std::mem::replace(field, Bson::Null) {
            Bson::Array(types) => types,
            single => vec![single],
        };
        let before = types.len();
        types.retain(|field| field.as_document().is_none_or(|field| field.get_str("type").ok() != Some("autoEmbed")));
        if types.len() < before {
            embedded.push(path.clone());
        }
        for nested in types.iter_mut().filter_map(Bson::as_document_mut) {
            without_embeds(nested, &format!("{path}."), embedded);
        }
        match types.pop() {
            None => emptied.push(name.clone()),
            Some(single) if !was_array => *field = single,
            Some(last) => {
                types.push(last);
                *field = Bson::Array(types);
            }
        }
    }
    emptied.iter().for_each(|name| drop(fields.remove(name)));
}

/// Where the view keeps the embedding of the text at `path`.
fn in_view(path: &str) -> String {
    format!("{AUTO_EMBED_ROOT}.{path}")
}
