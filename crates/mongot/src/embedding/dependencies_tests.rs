use bson::doc;
use rstest::rstest;

use super::*;

/// The source fields whose change needs embedding or the full write (`getTriggerFields`), or
/// `None` when every update takes the full write.
fn triggers(stages: &[Document], embedded: &[&str], copied: &[&str]) -> Option<BTreeSet<String>> {
    let bounded = Dependencies::derive(stages, embedded, copied).0?;
    Some(bounded.triggers.into_iter().chain(bounded.feeders.into_iter().flat_map(|(_, feeders)| feeders)).collect())
}

fn set(paths: &[&str]) -> Option<BTreeSet<String>> {
    Some(paths.iter().map(|path| (*path).to_owned()).collect())
}

fn customer_view() -> Vec<Document> {
    vec![
        doc! {"$match": {"$expr": {"$eq": ["$isPublished", true]}}},
        doc! {"$set": {
            "combinedSearchText": {"$concat": [
                {"$ifNull": ["$title", ""]}, "\n\n", {"$ifNull": ["$description", ""]}, "\n\n",
                {"$reduce": {
                    "input": {"$map": {"input": {"$ifNull": ["$steps", []]}, "as": "s",
                        "in": {"$concat": [{"$ifNull": ["$$s.title", ""]}, ". ", {"$ifNull": ["$$s.description", ""]}]}}},
                    "initialValue": "",
                    "in": {"$cond": [{"$eq": ["$$value", ""]}, "$$this", {"$concat": ["$$value", "\n\n", "$$this"]}]}}}]},
            "langCode": {"$switch": {"branches": [
                {"case": {"$eq": [{"$type": "$language"}, "object"]}, "then": {"$ifNull": ["$language.langCode", null]}},
                {"case": {"$eq": [{"$type": "$language"}, "string"]}, "then": "$language"}], "default": null}},
            "applicationNames": {"$setUnion": [{"$filter": {
                "input": {"$map": {"input": {"$ifNull": ["$applications", []]}, "as": "a", "in": "$$a.applicationName"}},
                "as": "n", "cond": {"$and": [{"$ne": ["$$n", null]}, {"$ne": ["$$n", ""]}]}}}, []]},
        }},
    ]
}

#[rstest]
#[case::match_fields(customer_view(), &[], &[], set(&["isPublished"]))]
#[case::embed_feeders(
    customer_view(),
    &["combinedSearchText", "langCode", "applicationNames"],
    &[],
    set(&["isPublished", "title", "description", "steps", "language", "applications"])
)]
#[case::an_embedded_field_the_view_leaves(vec![doc! {"$match": {"$expr": {"$eq": ["$active", true]}}}], &["title"], &[], set(&["active", "title"]))]
#[case::through_earlier_stages(vec![doc! {"$set": {"a": "$x"}}, doc! {"$set": {"b": {"$concat": ["$a", "$y"]}}}], &["b"], &[], set(&["x", "y"]))]
#[case::a_later_stage_replaces(vec![doc! {"$set": {"a": "$x"}}, doc! {"$set": {"a": "$z"}}], &["a"], &[], set(&["z"]))]
#[case::current_and_root(vec![doc! {"$set": {"c": {"$concat": ["$$CURRENT.title", "$$ROOT.summary"]}}}], &["c"], &[], set(&["title", "summary"]))]
#[case::the_whole_root(vec![doc! {"$set": {"copy": "$$ROOT"}}], &["copy"], &[], None)]
#[case::a_literal(vec![doc! {"$set": {"c": {"$literal": "$title"}}}], &["c"], &[], set(&[]))]
#[case::one_stage_reads_its_input(vec![doc! {"$set": {"a": "$x", "b": "$a"}}], &["b"], &[], set(&["a"]))]
#[case::a_parent_replaces_a_child(vec![doc! {"$set": {"a.b": "$x"}}, doc! {"$set": {"a": "$y"}}], &["a.b"], &[], set(&["y"]))]
#[case::a_copied_field_below_two(vec![doc! {"$set": {"a": "$x"}}, doc! {"$set": {"a.b": "$y"}}], &[], &["a.b"], set(&["y"]))]
#[case::a_copied_parent(vec![doc! {"$set": {"a.b": "$y"}}], &[], &["a"], set(&["y"]))]
#[case::a_parent_and_child_in_one_stage(vec![doc! {"$set": {"a": "$x", "a.b": "$y"}}], &["a"], &[], set(&["x", "y"]))]
#[case::a_child_after_its_parent(vec![doc! {"$set": {"a": "$y"}}, doc! {"$set": {"a.b": "$x"}}], &["a"], &[], set(&["x", "y"]))]
#[case::a_field_name_operator(vec![doc! {"$set": {"c": {"$getField": "title"}}}], &["c"], &[], None)]
#[case::two_matches(
    vec![doc! {"$match": {"$expr": {"$eq": ["$isPublished", true]}}}, doc! {"$match": {"$expr": {"$gt": ["$rating", 3]}}}],
    &[],
    &[],
    set(&["isPublished", "rating"])
)]
#[case::a_match_on_a_computed_field(
    vec![doc! {"$set": {"flag": {"$gt": ["$count", 5]}}}, doc! {"$match": {"$expr": {"$eq": ["$flag", true]}}}],
    &[],
    &[],
    set(&["count"])
)]
#[case::a_computed_copied_field(
    vec![doc! {"$set": {"flag": {"$cond": [{"$gt": ["$score", 5]}, "$$REMOVE", "low"]}}}],
    &[],
    &["flag", "category"],
    set(&["score"])
)]
#[case::another_stage(vec![doc! {"$project": {"x": 1}}], &[], &[], None)]
#[case::two_stages_in_one(vec![doc! {"$set": {"a": "$x"}, "$match": {"b": 1}}], &[], &[], None)]
fn a_view_depends_on_the_fields_its_stages_read(
    #[case] stages: Vec<Document>,
    #[case] embedded: &[&str],
    #[case] copied: &[&str],
    #[case] expected: Option<BTreeSet<String>>,
) {
    assert_eq!(triggers(&stages, embedded, copied), expected);
}

fn updated(path: &str) -> Document {
    doc! {path: 1}
}

/// What an update of `path` is: `None` for the full write, otherwise the changed texts.
fn classify(dependencies: &Dependencies, path: &str) -> (bool, Option<Vec<String>>) {
    let updated = updated(path);
    let update = Update { updated: &updated, removed: Vec::new() };
    (dependencies.requires_full(&update), dependencies.changed_texts(Some(&update)).ok())
}

#[rstest]
#[case::its_source("seed", (true, Some(vec!["items.text".to_owned()])))]
#[case::its_container("items", (true, None))]
#[case::through_an_array("items.0.text", (true, None))]
#[case::the_computed_field("items.text", (false, Some(Vec::new())))]
#[case::a_neighbour("items.other", (false, Some(Vec::new())))]
fn replacing_the_parent_of_a_computed_text_takes_the_full_write(#[case] path: &str, #[case] expected: (bool, Option<Vec<String>>)) {
    let dependencies = Dependencies::derive(&[doc! {"$set": {"items.text": "$seed"}}], &["items.text"], &[]);
    assert_eq!(classify(&dependencies, path), expected);
}

#[test]
fn a_deep_computed_text_is_replaced_with_any_ancestor() {
    let dependencies = Dependencies::derive(&[doc! {"$set": {"a.b.c": "$seed"}}], &["a.b.c"], &[]);
    assert_eq!(classify(&dependencies, "a"), (true, None));
    assert_eq!(classify(&dependencies, "a.b.c"), (false, Some(Vec::new())));
    let reading_itself = Dependencies::derive(&[doc! {"$set": {"items.text": "$items.seed"}}], &["items.text"], &[]);
    assert_eq!(classify(&reading_itself, "items"), (true, None));
}

#[rstest]
#[case::the_match_field("isPublished", (true, None))]
#[case::a_text_source("title", (true, Some(vec!["combinedSearchText".to_owned()])))]
#[case::an_array_element_of_a_source("applications.0.applicationName", (true, Some(vec!["applicationNames".to_owned()])))]
#[case::another_field("views", (false, Some(Vec::new())))]
fn an_update_of_the_customer_view(#[case] path: &str, #[case] expected: (bool, Option<Vec<String>>)) {
    let dependencies = Dependencies::derive(&customer_view(), &["combinedSearchText", "langCode", "applicationNames"], &[]);
    assert_eq!(classify(&dependencies, path), expected);
}

#[rstest]
#[case::nothing(doc! {}, Vec::new(), ViewDecision::NoChangedPaths)]
#[case::a_removed_field(doc! {"views": 1}, vec!["other"], ViewDecision::RemovedOrTruncatedFields)]
fn an_update_a_set_cannot_carry_takes_the_full_write(
    #[case] updated: Document,
    #[case] removed: Vec<&str>,
    #[case] expected: ViewDecision,
) {
    let dependencies = Dependencies::derive(&customer_view(), &["combinedSearchText"], &[]);
    let update = Update { updated: &updated, removed };
    assert!(dependencies.requires_full(&update));
    assert_eq!(dependencies.changed_texts(Some(&update)), Err(expected));
    assert_eq!(dependencies.changed_texts(None), Err(ViewDecision::NoChangedPaths));
}

#[test]
fn a_view_that_cannot_be_followed_takes_the_full_write() {
    let dependencies = Dependencies::derive(&[doc! {"$set": {"copy": "$$ROOT"}}], &["copy"], &[]);
    assert_eq!(classify(&dependencies, "tags"), (true, None));
    assert!(!dependencies.is_bounded());
    assert_eq!(dependencies.changed_texts(None), Err(ViewDecision::DependsOnEverything));
}

#[rstest]
#[case::the_container_of_a_computed_text("items", ViewDecision::ComputedEmbedContainerOverwrite)]
#[case::a_match_field("live", ViewDecision::TriggerHit)]
fn an_update_that_may_move_a_document_or_drop_a_text_says_why(#[case] path: &str, #[case] expected: ViewDecision) {
    let stages = [doc! {"$set": {"items.text": "$seed"}}, doc! {"$match": {"$expr": {"$eq": ["$live", true]}}}];
    let dependencies = Dependencies::derive(&stages, &["items.text"], &[]);
    let updated = updated(path);
    assert_eq!(dependencies.changed_texts(Some(&Update { updated: &updated, removed: Vec::new() })), Err(expected));
}

#[rstest]
#[case("a.0.b", "a")]
#[case("a.b.0", "a.b")]
#[case("0.a", "0")]
#[case("a.b", "a.b")]
fn a_changed_path_ends_before_its_first_array_index(#[case] path: &str, #[case] expected: &str) {
    assert_eq!(above_indexes(path), expected);
}
