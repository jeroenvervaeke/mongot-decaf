//! Tests of what a search index keeps of a document.

use bson::doc;

use super::*;
use crate::engine::stored_source::StoredSource;

fn kept(definition: Document, document: &Document) -> Document {
    Keeper::new(&Definition::new(&definition).unwrap()).kept(document)
}

#[rstest::rstest]
#[case::static_strings(
    doc! {"mappings": {"fields": {"title": {"type": "string"}, "secret": {"type": "string", "store": false}, "year": {"type": "number"}}}},
    doc! {"_id": 1, "title": "heat", "secret": "x", "year": 1995, "other": "y"},
    doc! {"_id": 1, "title": "heat"},
)]
#[case::a_multi_that_stores(
    doc! {"mappings": {"fields": {"t": {"type": "string", "store": false, "multi": {"k": {"type": "string", "analyzer": "lucene.keyword"}}}}}},
    doc! {"_id": 1, "t": "a"},
    doc! {"_id": 1, "t": "a"},
)]
#[case::dynamic_strings_only(
    doc! {"mappings": {"dynamic": true}},
    doc! {"_id": {"a": 1}, "s": "x", "n": 1, "d": {"s": "y", "b": true}, "l": ["z", 2, {"n": 3}], "e": {"n": 1}},
    doc! {"_id": {"a": 1}, "s": "x", "d": {"s": "y"}, "l": ["z"]},
)]
#[case::autocomplete(
    doc! {"mappings": {"fields": {"name": {"type": "autocomplete"}}}},
    doc! {"_id": 1, "name": "abc", "n": 2},
    doc! {"_id": 1, "name": "abc"},
)]
#[case::sort_keys(
    doc! {"mappings": {"fields": {"year": {"type": "number"}}}, "sort": {"year": 1}},
    doc! {"_id": 1, "year": [3, 1], "other": 2},
    doc! {"_id": 1, "year": [3, 1]},
)]
#[case::embedded_documents_stay_countable(
    doc! {"mappings": {"fields": {"items": {"type": "embeddedDocuments", "fields": {"sku": {"type": "token"}}}}}},
    doc! {"_id": 1, "items": [{"sku": "a"}, 4, {"sku": "b", "more": {"x": 1}}]},
    doc! {"_id": 1, "items": [{}, {}]},
)]
fn keeps_what_lucene_stores(#[case] definition: Document, #[case] document: Document, #[case] expected: Document) {
    assert_eq!(kept(definition, &document), expected);
}

/// `returnStoredSource` gives the same from what is kept as from the whole document.
#[rstest::rstest]
#[case(doc! {"storedSource": true})]
#[case(doc! {"storedSource": {"include": ["a.b", "l.c", "items.sku"]}})]
#[case(doc! {"storedSource": {"include": ["missing.path"]}})]
#[case(doc! {"storedSource": {"exclude": ["a.b", "l"]}})]
fn the_stored_source_of_what_is_kept_is_that_of_the_document(#[case] stored: Document) {
    let items = doc! {"type": "embeddedDocuments", "storedSource": {"include": ["sku", "_id"]}};
    let mut definition = doc! {"mappings": {"fields": {"items": items, "a": {"type": "document", "fields": {"s": {"type": "string"}}}}}};
    definition.extend(stored);
    let documents = [
        doc! {"_id": 1, "a": {"b": 1, "c": 2, "s": "t"}, "l": [{"b": 1, "c": 2}, 3, {"d": 4}, []], "items": [{"sku": "x", "_id": 7, "q": 1}, {"q": 2}]},
        doc! {"_id": 2, "a": [{"b": [1, {"z": 1}]}, "s"], "l": {"c": {"deep": [1, 2]}}, "missing": {"other": 1}},
        doc! {"_id": 3},
    ];
    let root = StoredSource::of(&definition, None).unwrap();
    let embedded = StoredSource::of(&definition, Some("items")).unwrap();
    for document in &documents {
        let kept = kept(definition.clone(), document);
        assert_eq!(root.project(&kept), root.project(document), "{document}");
        let elements = |document: &Document| -> Vec<Document> {
            let items = document.get_array("items").map(|items| items.iter().filter_map(Bson::as_document).collect::<Vec<_>>());
            items.unwrap_or_default().into_iter().map(|item| embedded.project(item)).collect()
        };
        assert_eq!(elements(&kept), elements(document), "{document}");
    }
}
