use bson::doc;
use rstest::rstest;

use super::*;
use crate::definition::{IndexKind, parse_stored};

fn embedding() -> AutoEmbedding {
    of(&["title", "plot", "nested.text", "blank"])
}

/// An index that embeds `embedded` and filters on `tag` and `meta.category`.
fn of(embedded: &[&str]) -> AutoEmbedding {
    crate::models::register();
    let embed = |path: &&str| doc! {"type": "autoEmbed", "path": *path, "model": "voyage-4", "modality": "text", "numDimensions": 256, "similarity": "euclidean"};
    let mut fields: Vec<Document> = embedded.iter().map(embed).collect();
    fields.extend(["tag", "meta.category"].map(|path| doc! {"type": "filter", "path": path}));
    parse_stored(IndexKind::VectorSearch, &doc! {"fields": fields}).unwrap().auto_embedding().unwrap()
}

fn document() -> Document {
    doc! {"_id": 1, "title": "t", "plot": "p", "tag": "a", "meta": {"category": "c"}, "nested": [{"text": "n"}], "blank": ""}
}

fn full(reason: Fallback) -> Write {
    Write::Full { fallback: Some(reason), view: None }
}

fn update(updated: Document, removed: &[&'static str]) -> (Document, Vec<&'static str>) {
    (updated, removed.to_vec())
}

#[rstest]
#[case::an_embedded_text(update(doc! {"plot": "p"}, &[]), Write::Partial(vec!["plot".into()]))]
#[case::two_embedded_texts(update(doc! {"title": "t", "plot": "p"}, &[]), Write::Partial(vec!["title".into(), "plot".into()]))]
#[case::a_filter(update(doc! {"tag": "a"}, &[]), Write::Partial(Vec::new()))]
#[case::the_parent_of_a_filter_with_it(update(doc! {"meta": {"category": "c"}}, &[]), Write::Partial(Vec::new()))]
#[case::the_parent_of_a_filter_without_it(update(doc! {"meta": 5}, &[]), full(Fallback::AncestorOverwrite))]
#[case::an_array_element_holding_a_filter(update(doc! {"meta.0": {"category": "c"}}, &[]), full(Fallback::AncestorOverwrite))]
#[case::a_removed_text(update(doc! {}, &["title"]), full(Fallback::DestructiveIndexedTouch))]
#[case::a_removed_filter(update(doc! {}, &["tag"]), full(Fallback::DestructiveIndexedTouch))]
#[case::a_truncated_unrelated_array(update(doc! {"plot": "p"}, &["other"]), Write::Partial(vec!["plot".into()]))]
#[case::below_an_embedded_text(update(doc! {"title.sub": 1}, &[]), full(Fallback::IndirectEmbedTouch))]
#[case::an_array_element_of_an_embedded_text(update(doc! {"nested.0.text": "n"}, &[]), full(Fallback::IndirectEmbedTouch))]
#[case::an_embedded_text_through_an_array(update(doc! {"nested.text": "n"}, &[]), full(Fallback::ArrayTraversal))]
#[case::an_embedded_text_without_text(update(doc! {"blank": ""}, &[]), full(Fallback::EmptyNewValue))]
#[case::nothing_reported(update(doc! {}, &[]), full(Fallback::NoChannelsReported))]
fn an_update_is_written_as_the_reference_writes_it(#[case] (updated, removed): (Document, Vec<&'static str>), #[case] expected: Write) {
    assert_eq!(embedding().write(None, Some(&Update { updated: &updated, removed }), &document()), expected);
}

#[test]
fn an_update_of_one_of_two_overlapping_texts_is_written_in_full() {
    let document = doc! {"_id": 1, "doc": {"text": "t"}, "title": "t"};
    let updated = doc! {"title": "t"};
    assert_eq!(
        of(&["doc", "title"]).write(None, Some(&Update { updated: &updated, removed: Vec::new() }), &document),
        Write::Partial(vec!["title".into()])
    );
    let updated = doc! {"doc.text": "t"};
    assert_eq!(
        of(&["doc", "doc.text"]).write(None, Some(&Update { updated: &updated, removed: Vec::new() }), &document),
        full(Fallback::OverlappingEmbeds)
    );
}

#[test]
fn an_update_without_a_description_is_written_in_full() {
    assert_eq!(embedding().write(None, None, &document()), full(Fallback::NullUpdateDescription));
    assert!(embedding().requires_full(None, None));
}

#[rstest]
#[case::a_filter(update(doc! {"tag": "a"}, &[]), false)]
#[case::an_unrelated_field(update(doc! {"other": 1}, &[]), false)]
#[case::an_embedded_text(update(doc! {"plot": "p"}, &[]), true)]
#[case::a_removed_filter(update(doc! {}, &["tag"]), true)]
fn an_update_that_needs_the_full_write_also_needs_it_behind_a_newer_one(
    #[case] (updated, removed): (Document, Vec<&'static str>),
    #[case] expected: bool,
) {
    assert_eq!(embedding().requires_full(None, Some(&Update { updated: &updated, removed })), expected);
}

#[test]
fn a_filter_below_the_nested_root_is_counted_as_remapped() {
    crate::models::register();
    let embed = doc! {"type": "autoEmbed", "path": "title", "model": "voyage-4", "modality": "text", "numDimensions": 256, "similarity": "euclidean"};
    let fields = [embed, doc! {"type": "filter", "path": "meta.category"}, doc! {"type": "filter", "path": "tag"}];
    let definition = doc! {"fields": fields.to_vec(), "nestedRoot": "meta"};
    let embedding = parse_stored(IndexKind::VectorSearch, &definition).unwrap().auto_embedding().unwrap();
    let (updated, removed) = (doc! {}, vec!["meta.category"]);
    assert_eq!(embedding.write(None, Some(&Update { updated: &updated, removed }), &document()), full(Fallback::NestedFilterRemapping));
    let updated = doc! {"meta": 5};
    assert_eq!(
        embedding.write(None, Some(&Update { updated: &updated, removed: Vec::new() }), &document()),
        full(Fallback::NestedFilterRemapping)
    );
}

#[rstest]
#[case::a_value(doc! {"m": 5}, full(Fallback::AncestorOverwrite))]
#[case::a_value_where_a_document_or_a_token_is_mapped(doc! {"d": "x"}, full(Fallback::AncestorOverwrite))]
#[case::a_document(doc! {"m": {"o": 5}}, Write::Partial(Vec::new()))]
#[case::an_array(doc! {"m": [{"o": 5}]}, Write::Partial(Vec::new()))]
fn a_value_set_where_a_search_index_maps_documents_is_written_in_full(#[case] updated: Document, #[case] expected: Write) {
    crate::models::register();
    let embed = doc! {"type": "autoEmbed", "model": "voyage-4", "modality": "text", "numDimensions": 256, "similarity": "euclidean", "quantization": "float"};
    let document_or_token = [doc! {"type": "document", "fields": {}}, doc! {"type": "token"}];
    let mappings = doc! {"fields": {"a": embed, "m": {"type": "embeddedDocuments", "fields": {"o": {"type": "number"}}}, "d": document_or_token.to_vec()}};
    let embedding = parse_stored(IndexKind::Search, &doc! {"mappings": mappings}).unwrap().auto_embedding().unwrap();
    let document = doc! {"_id": 1, "a": "t", "m": 5};
    assert_eq!(embedding.write(None, Some(&Update { updated: &updated, removed: Vec::new() }), &document), expected);
}

#[test]
fn an_update_on_a_view_that_its_document_cannot_take_as_a_set_says_so_for_the_view_too() {
    let view = embedding().dependencies(&[]);
    let updated = doc! {"blank": ""};
    let expected = Write::Full { fallback: Some(Fallback::EmptyNewValue), view: Some(ViewDecision::PartialUpdateFallback) };
    assert_eq!(embedding().write(Some(&view), Some(&Update { updated: &updated, removed: Vec::new() }), &document()), expected);
}
