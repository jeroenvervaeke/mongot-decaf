use rstest::rstest;

use super::*;
use crate::metrics::replication::Phase;
use crate::replication::batch::Decoded;

const NAMESPACE: &str = "65a000000000000000000001";

/// The reference reads such a document with fields `$numberLong` and `$oid`, as it is.
#[test]
fn an_event_keeps_a_document_that_looks_like_extended_json() {
    let tricky = doc! {"_id": 1, "n": {"$numberLong": "5"}, "o": {"$oid": "5f0000000000000000000000"}};
    let update = doc! {"updatedFields": {"n": {"$numberLong": "6"}}, "removedFields": []};
    let event = doc! {"_id": {"_data": "82"}, "operationType": "update", "documentKey": {"_id": 1}, "fullDocument": tricky.clone(), "updateDescription": update};
    let read = Event::from_raw(&bson::RawDocumentBuf::try_from(&event).unwrap()).unwrap();
    assert_eq!(read.full_document, Some(tricky));
    assert_eq!(read.update_description.map(|u| u.updated_fields), Some(doc! {"n": {"$numberLong": "6"}}));
}

fn source(definition: Document) -> Source {
    Source::new(&entry(definition.clone(), definition), &[])
}

fn entry(served: Document, customer: Document) -> CatalogEntry {
    let mut definition = doc! {"database": "test", "lastObservedCollectionName": "movies"};
    definition.extend(served);
    CatalogEntry {
        key: crate::model::IndexKey { collection_uuid: bson::Uuid::new(), index_name: "default".into() },
        index_id: ObjectId::parse_str(NAMESPACE).unwrap(),
        schema_version: 1,
        definition,
        customer_definition: Some(customer),
    }
}

fn dynamic() -> Source {
    source(doc! {"mappings": {"dynamic": true}})
}

#[test]
fn decodes_the_time_of_a_resume_token() {
    let token = doc! {"_data": "8200000001000000022B0229296E04"};
    assert_eq!(token_time(&token), Some(Timestamp { time: 1, increment: 2 }));
    assert_eq!(token_time(&doc! {"_data": "83000000010000000"}), None);
}

#[test]
fn a_natural_scan_resumes_at_its_token() {
    let time = Timestamp { time: 5, increment: 1 };
    let token = doc! {"$recordId": 7_i64};
    let command = dynamic().scan(&ScanPosition::Natural(token.clone()), time);
    assert_eq!(
        command,
        doc! {
            "aggregate": "movies",
            "cursor": {},
            "pipeline": [{"$addFields": {format!("{NAMESPACE}._id"): "$_id"}}],
            "hint": {"$natural": 1},
            "readConcern": {"level": "majority", "afterClusterTime": time},
            "$_requestResumeToken": true,
            "$_startAt": token,
        }
    );
}

#[rstest]
#[case::dynamic(doc! {"mappings": {"dynamic": true, "fields": {"tag": {"type": "string"}}}}, None)]
#[case::static_mapping(
    doc! {"mappings": {"dynamic": false, "fields": {"tag": {"type": "string"}}}},
    Some(doc! {NAMESPACE: 1, "_id": 1, "tag": 1})
)]
#[case::stored_source_all(doc! {"mappings": {"fields": {"tag": {"type": "string"}}}, "storedSource": true}, None)]
#[case::stored_source_exclusion(
    doc! {"mappings": {"fields": {"tag": {"type": "string"}}}, "storedSource": {"exclude": ["secret", "tag.x"]}},
    Some(doc! {"secret": 0})
)]
#[case::unlistable_field(doc! {"mappings": {"fields": {"a.b": {"type": "string"}}}}, None)]
fn projects_what_the_definition_reads(#[case] definition: Document, #[case] expected: Option<Document>) {
    assert_eq!(scan_projection(&definition, NAMESPACE), expected);
}

#[test]
fn reads_the_fields_of_the_served_definition() {
    let mapping = |field: &str| doc! {"mappings": {"dynamic": false, "fields": {field: {"type": "string"}}}};
    let source = Source::new(&entry(mapping("a"), mapping("b")), &[]);
    assert_eq!(source.projection, Some(doc! {NAMESPACE: 1, "_id": 1, "a": 1}));
    assert_eq!(source.used_paths, Some(UsedPaths::Mapped(vec!["a".to_owned()])));
}

#[test]
fn a_view_match_becomes_a_deleted_flag_on_the_change_stream() {
    let stage = doc! {"$match": {"$expr": {"$gte": ["$year", 2000]}}};
    let source = source(doc! {"mappings": {"dynamic": true}, "view": {"name": "v", "effectivePipeline": [stage]}});
    let command = source.change_stream(Timestamp { time: 1, increment: 1 });
    let flag = format!("fullDocument.{NAMESPACE}.deleted");
    assert_eq!(
        command.get_array("pipeline").unwrap().get(2),
        Some(&Bson::Document(doc! {"$addFields": {flag.clone(): {"$cond": [
            format!("${flag}"),
            true,
            {"$not": {"$let": {"vars": {"CURRENT": "$fullDocument"}, "in": {"$gte": ["$year", 2000]}}}},
        ]}}}))
    );
}

#[rstest]
#[case::insert(
    doc! {"operationType": "insert", "documentKey": {"_id": 1}, "fullDocument": {"_id": 1, "a": "x", NAMESPACE: {"_id": 1}}},
    Some(Change::Upsert(doc! {"_id": 1, "a": "x"}))
)]
#[case::left_the_view(
    doc! {"operationType": "update", "documentKey": {"_id": 1}, "fullDocument": {"_id": 1, NAMESPACE: {"_id": 1, "deleted": true}}},
    Some(Change::Delete(Bson::Int32(1)))
)]
#[case::update_of_a_deleted_document(
    doc! {"operationType": "update", "documentKey": {"_id": 1}, "fullDocument": null},
    Some(Change::Delete(Bson::Int32(1)))
)]
#[case::update_without_an_id(
    doc! {"operationType": "update", "documentKey": {"_id": 1}, "fullDocument": {"a": "x"}},
    Some(Change::Delete(Bson::Int32(1)))
)]
#[case::insert_without_an_id(
    doc! {"operationType": "insert", "documentKey": {"_id": 1}, "fullDocument": {"a": "x"}},
    Some(Change::Upsert(doc! {"a": "x"}))
)]
#[case::delete(doc! {"operationType": "delete", "documentKey": {"_id": 1}}, Some(Change::Delete(Bson::Int32(1))))]
fn reads_document_events(#[case] event: Document, #[case] expected: Option<Change>) {
    assert_eq!(change(&dynamic(), event, false).map(|(change, _)| change), expected);
}

fn change(source: &Source, event: Document, requires_full: bool) -> Option<(Change, Option<Write>)> {
    source.change(read(event), requires_full).unwrap()
}

fn view_source(view: Option<Document>) -> Source {
    crate::models::register();
    let embed = doc! {"type": "autoEmbed", "path": "title", "model": "voyage-4", "modality": "text", "numDimensions": 256};
    let mut definition = doc! {"fields": [embed, {"type": "filter", "path": "tag"}]};
    let embedding = crate::definition::parse_stored(crate::definition::IndexKind::VectorSearch, &definition).unwrap().auto_embedding();
    if let Some(view) = view {
        definition.insert("view", view);
    }
    source(definition).with_partial_updates(embedding.unwrap())
}

fn update(id: i32, updated: Document) -> Document {
    doc! {"operationType": "update", "documentKey": {"_id": id}, "fullDocument": {"_id": id, "title": "t", "tag": "a"}, "updateDescription": {"updatedFields": updated, "removedFields": []}}
}

#[rstest]
#[case::a_text(update(1, doc! {"title": "t"}), false, Change::Partial(doc! {"_id": 1, "title": "t", "tag": "a"}, vec!["title".to_owned()]))]
#[case::a_filter(update(1, doc! {"tag": "a"}), false, Change::Partial(doc! {"_id": 1, "title": "t", "tag": "a"}, Vec::new()))]
#[case::behind_an_older_full_one(update(1, doc! {"tag": "a"}), true, Change::Upsert(doc! {"_id": 1, "title": "t", "tag": "a"}))]
#[case::a_replace(
    doc! {"operationType": "replace", "documentKey": {"_id": 1}, "fullDocument": {"_id": 1, "title": "t"}},
    false,
    Change::Upsert(doc! {"_id": 1, "title": "t"})
)]
fn the_source_of_a_materialized_view_writes_some_updates_as_a_set(
    #[case] event: Document,
    #[case] requires_full: bool,
    #[case] expected: Change,
) {
    assert_eq!(change(&view_source(None), event, requires_full).map(|(change, _)| change), Some(expected));
}

/// A view that computes the embedded `title` from `name` and leaves documents that are not
/// `live`.
fn computing_view() -> Source {
    let stages = [doc! {"$set": {"title": {"$concat": ["$name", "!"]}}}, doc! {"$match": {"$expr": {"$eq": ["$live", true]}}}];
    view_source(Some(doc! {"name": "v", "effectivePipeline": stages.to_vec()}))
}

#[rstest]
#[case::the_source_of_a_text("name", Some(vec!["title"]))]
#[case::a_filter("tag", Some(Vec::new()))]
#[case::a_field_the_view_overwrites("title", Some(Vec::new()))]
#[case::what_decides_membership("live", None)]
fn an_update_on_a_view_is_written_as_a_set_unless_it_may_move_the_document(#[case] path: &str, #[case] set: Option<Vec<&str>>) {
    let mut event = update(1, doc! {path: 1});
    event.insert("fullDocument", doc! {"_id": 1, "title": "n!", "tag": "a", NAMESPACE: {"_id": 1}});
    let document = doc! {"_id": 1, "title": "n!", "tag": "a"};
    let expected = match set {
        Some(paths) => Change::Partial(document, paths.into_iter().map(str::to_owned).collect()),
        None => Change::Upsert(document),
    };
    assert_eq!(change(&computing_view(), event, false).map(|(change, _)| change), Some(expected));
}

#[test]
fn an_older_update_that_may_move_a_document_in_a_view_makes_the_newest_one_take_the_full_write() {
    let newest_first =
        [update(1, doc! {"tag": "b"}), update(1, doc! {"live": true}), update(2, doc! {"tag": "b"}), update(2, doc! {"tag": "c"})];
    let key = |id: i32| bson::serialize_to_vec(&doc! {"_id": id}).unwrap();
    assert_eq!(computing_view().requiring_full(&newest_first.map(read)), HashSet::from([key(1)]));
}

#[test]
fn an_older_event_that_needs_the_full_write_makes_the_newest_one_take_it() {
    let insert = doc! {"operationType": "insert", "documentKey": {"_id": 3}, "fullDocument": {"_id": 3, "title": "t"}};
    let newest_first = [
        update(1, doc! {"tag": "b"}),
        update(1, doc! {"title": "u"}),
        update(2, doc! {"tag": "b"}),
        update(2, doc! {"tag": "c"}),
        update(3, doc! {"tag": "b"}),
        insert,
        update(4, doc! {"title": "u"}),
    ];
    let full = view_source(None).requiring_full(&newest_first.map(read));
    let key = |id: i32| bson::serialize_to_vec(&doc! {"_id": id}).unwrap();
    assert_eq!(full, HashSet::from([key(1), key(3)]));
    assert!(
        source(doc! {"mappings": {"dynamic": true}})
            .requiring_full(&[update(1, doc! {"tag": "b"}), update(1, doc! {"title": "u"})].map(read))
            .is_empty()
    );
}

#[rstest]
#[case::gone(doc! {"operationType": "update", "documentKey": {"_id": 1}, "fullDocument": null}, Some(UpdateToDelete::MissingFullDocument))]
#[case::without_an_id(doc! {"operationType": "update", "documentKey": {"_id": 1}, "fullDocument": {"a": "x"}}, Some(UpdateToDelete::MissingDocumentId))]
#[case::id_in_the_metadata(
    doc! {"operationType": "update", "documentKey": {"_id": 1}, "fullDocument": {"a": "x", NAMESPACE: {"_id": 1}}},
    None
)]
#[case::left_the_view(
    doc! {"operationType": "update", "documentKey": {"_id": 1}, "fullDocument": {NAMESPACE: {"deleted": true}}},
    None
)]
#[case::insert_without_an_id(doc! {"operationType": "insert", "documentKey": {"_id": 1}, "fullDocument": {"a": "x"}}, None)]
#[case::update(doc! {"operationType": "update", "documentKey": {"_id": 1}, "fullDocument": {"_id": 1}}, None)]
fn counts_why_an_update_is_a_delete(#[case] event: Document, #[case] reason: Option<UpdateToDelete>) {
    assert_eq!(dynamic().update_to_delete(&read(event)), reason);
}

#[rstest]
#[case::drop(doc! {"operationType": "drop"}, None)]
#[case::renamed_over(doc! {"operationType": "rename", "to": {"db": "test", "coll": "movies"}}, None)]
#[case::rename(doc! {"operationType": "rename", "to": {"db": "test", "coll": "films"}}, Some(STREAM_EVENT))]
#[case::invalidate(doc! {"operationType": "invalidate"}, Some(STREAM_EVENT))]
#[case::other(doc! {"operationType": "createIndexes"}, Some(STREAM_EVENT))]
fn stream_ending_events_fail(#[case] event: Document, #[case] resync_code: Option<i32>) {
    let code = match dynamic().change(read(event), false) {
        Err(Failure::Dropped) => None,
        Err(Failure::Resync(cause)) => Some(cause.code),
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(code, resync_code);
}

fn read(mut event: Document) -> Event {
    event.insert("_id", doc! {"_data": "82"});
    bson::deserialize_from_document(event).unwrap()
}

#[test]
fn an_update_behind_an_older_full_one_is_written_in_full_also_when_it_changes_nothing_the_index_uses() {
    let unused = update(1, doc! {"other": 1});
    assert_eq!(change(&view_source(None), unused.clone(), false), None);
    let full = Write::Full { fallback: Some(Fallback::IntraBatchPredecessorRequiresFull), view: None };
    assert_eq!(change(&view_source(None), unused, true), Some((Change::Upsert(doc! {"_id": 1, "title": "t", "tag": "a"}), Some(full))));
}

#[test]
fn a_replace_counts_as_a_fallback_only_where_an_update_could_be_a_set() {
    let replace =
        doc! {"operationType": "replace", "documentKey": {"_id": 1}, "fullDocument": {"_id": 1, "title": "t", NAMESPACE: {"_id": 1}}};
    let written = |source: &Source| change(source, replace.clone(), false).and_then(|(_, write)| write);
    assert_eq!(written(&computing_view()), Some(Write::Full { fallback: Some(Fallback::ReplaceEvent), view: None }));
    let unbounded = view_source(Some(doc! {"name": "v", "effectivePipeline": [{"$set": {"copy": "$$ROOT"}}]}));
    assert!(unbounded.has_unbounded_view());
    assert_eq!(written(&unbounded), None);
    assert_eq!(written(&dynamic()), None);
}

#[rstest]
#[case::steady_state(Phase::SteadyState, Change::Upsert(doc! {"_id": 1, "title": "t", "tag": "a"}), Write::Full { fallback: Some(Fallback::IntraBatchPredecessorRequiresFull), view: None })]
#[case::initial_sync(Phase::InitialSync, Change::Partial(doc! {"_id": 1, "title": "t", "tag": "a"}, vec!["title".to_owned()]), Write::Partial(vec!["title".to_owned()]))]
fn an_initial_sync_leaves_out_updates_that_change_nothing_the_index_uses_first(
    #[case] phase: Phase,
    #[case] change: Change,
    #[case] write: Write,
) {
    let events = [update(1, doc! {"title": "u"}), update(1, doc! {"other": 1})].map(read).into();
    let expected = Decoded { changes: vec![change], witnessed: vec![true], to_delete: Vec::new(), writes: vec![write] };
    assert_eq!(view_source(None).decode(events, phase).unwrap(), expected);
}

#[rstest]
#[case::a_field("title", true)]
#[case::an_ancestor_of_a_field("meta", true)]
#[case::an_array_element_of_an_ancestor("meta.0.category", true)]
#[case::the_namespace("tenant", true)]
#[case::below_a_field("title.sub", false)]
#[case::another_field("other", false)]
fn a_vector_index_uses_its_fields_and_their_ancestors(#[case] path: &str, #[case] expected: bool) {
    let fields = [
        doc! {"type": "vector", "path": "title", "numDimensions": 3, "similarity": "cosine"},
        doc! {"type": "filter", "path": "meta.category"},
    ];
    let source = source(doc! {"fields": fields.to_vec(), "indexNamespace": {"path": "tenant"}});
    let event = doc! {"operationType": "update", "documentKey": {"_id": 1}, "fullDocument": {"_id": 1}, "updateDescription": {"updatedFields": {path: 1}, "removedFields": []}};
    assert_eq!(source.witnessed_update(&read(event)), Some(expected));
}

/// The stored source of a vector index changes with any path that holds, is or lies below an
/// included one, unlike Java (fault 20 of docs/java-mongot-bugs.md).
#[rstest]
#[case::the_included_path("meta", "meta", true)]
#[case::below_the_included_path("meta", "meta.title", true)]
#[case::above_the_included_path("meta.title", "meta", true)]
#[case::beside_the_included_path("meta.title", "meta.year", false)]
fn a_vector_index_uses_the_paths_of_its_stored_source(#[case] included: &str, #[case] path: &str, #[case] expected: bool) {
    let field = doc! {"type": "vector", "path": "v", "numDimensions": 2, "similarity": "euclidean"};
    let source = source(doc! {"fields": [field], "storedSource": {"include": [included]}});
    let event = doc! {"operationType": "update", "documentKey": {"_id": 1}, "fullDocument": {"_id": 1}, "updateDescription": {"updatedFields": {path: 1}, "removedFields": []}};
    assert_eq!(source.witnessed_update(&read(event)), Some(expected));
}

#[rstest]
#[case::an_embedded_document_field("reviews.0.text", true)]
#[case::the_embedded_documents("reviews", true)]
#[case::a_field_of_a_document("info.genre", true)]
#[case::the_document("info", true)]
#[case::an_unmapped_field_of_a_static_document("info.other", false)]
#[case::a_stored_field("year", true)]
#[case::another_field("other", false)]
fn a_search_index_uses_its_mapped_and_stored_paths(#[case] path: &str, #[case] expected: bool) {
    let reviews = doc! {"type": "embeddedDocuments", "fields": {"text": {"type": "string"}}};
    let info = doc! {"type": "document", "fields": {"genre": {"type": "token"}}};
    let source = source(doc! {"mappings": {"fields": {"reviews": reviews, "info": info}}, "storedSource": {"include": ["year"]}});
    let event = doc! {"operationType": "update", "documentKey": {"_id": 1}, "fullDocument": {"_id": 1}, "updateDescription": {"updatedFields": {path: 1}, "removedFields": []}};
    assert_eq!(source.witnessed_update(&read(event)), Some(expected));
}

fn embedding_update(updated: Document) -> Event {
    let event = doc! {"_id": {"_data": "82"}, "operationType": "update", "documentKey": {"_id": 1}, "fullDocument": {"_id": 1}, "updateDescription": {"updatedFields": updated, "removedFields": []}};
    Event::from_raw(&bson::RawDocumentBuf::try_from(&event).unwrap()).unwrap()
}

/// The index of an autoEmbed definition follows the materialized view, where the embedding of
/// `description` lives at `_autoEmbed.description` (`getDerivedVectorIndexDefinition`).
#[rstest]
#[case::vector(doc! {"fields": [{"type": "autoEmbed", "path": "description", "model": "voyage-4", "modality": "text"}, {"type": "filter", "path": "tag"}]})]
#[case::search(doc! {"mappings": {"fields": {"description": [{"type": "autoEmbed", "model": "voyage-4", "modality": "text"}, {"type": "string"}], "tag": {"type": "token"}}}})]
fn a_new_embedding_in_the_materialized_view_applies_to_its_index(#[case] definition: Document) {
    let view = Source::materialized_view(&entry(definition.clone(), definition), "mv", bson::Uuid::new());
    let embedded = doc! {"_autoEmbed.description": [1.0], "_autoEmbed._hash.description": "h"};
    assert!(view.is_applicable(&embedding_update(embedded)));
    assert!(view.is_applicable(&embedding_update(doc! {"tag": "a"})));
    assert!(!view.is_applicable(&embedding_update(doc! {"_autoEmbed._hash.description": "h", "other": 1})));
}
