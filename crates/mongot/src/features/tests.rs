//! Tests of the features on queries from the parsers of the query module.

use bson::{Document, doc};

use super::explain::{Request, Usage, Verbosity};
use super::{Execution, RowOptions, SearchQuery};

/// Every shape the parser can produce goes through the features that look inside a query.
#[rstest::rstest]
#[case::boosts("apple^2 (pie tart)^0.5", "BooleanQuery", &["apple", "pie"])]
#[case::open_range("[ap TO *]", "TermRangeQuery", &["apple", "warm", "pie"])]
#[case::half_open_range("{apple TO pie]", "TermRangeQuery", &["pie"])]
#[case::patterns_in_a_group("(app* pia~1)^2", "BoostQuery", &["apple", "pie"])]
#[case::sloppy_phrase("\"apple pie\"~2", "PhraseQuery", &["apple", "pie"])]
#[case::exclusion("+pie -tart", "BooleanQuery", &["pie"])]
fn explain_highlights_and_score_details_know_the_query(#[case] text: &str, #[case] class: &str, #[case] hits: &[&str]) {
    let mut engine = crate::engine::Engine::new("default", &doc! {"mappings": {"fields": {"f": {"type": "string"}}}});
    engine.upsert(&doc! {"_id": 1, "f": "apple warm pie"});
    engine.upsert(&doc! {"_id": 2, "f": "nothing"});
    let query = doc! {"queryString": {"defaultPath": "f", "query": text}, "highlight": {"path": "f"}, "scoreDetails": true};
    let options = RowOptions { sequence_tokens: false, intermediate: false, omit_rows: false, explained: false };
    let run = |options: RowOptions, explain: Option<Request>| {
        let mut execution = Execution::new(SearchQuery::parse(&query).unwrap(), &engine, options, 1024).unwrap();
        let summary = execution.start(10, explain).unwrap();
        (summary, execution.rows(10).unwrap())
    };
    let request = Request {
        verbosity: Verbosity::QueryPlanner,
        index: "default".to_owned(),
        cursor_options: None,
        optimization_flags: None,
        started: (std::time::Instant::now(), Usage::now()),
    };
    let (summary, _) = run(RowOptions { explained: true, ..options }, Some(request));
    let plan = summary.explain.unwrap().to_string();
    assert!(plan.contains(&format!("\"type\": \"{class}\"")), "{plan}");
    let (_, rows) = run(options, None);
    let row = Document::try_from(&rows[0]).unwrap();
    let texts = row.get_array("$searchHighlights").unwrap()[0].as_document().unwrap().get_array("texts").unwrap().clone();
    let shown = texts.iter().map(|text| text.as_document().unwrap()).filter(|text| text.get_str("type").is_ok_and(|kind| kind == "hit"));
    assert_eq!(shown.map(|text| text.get_str("value").unwrap()).collect::<Vec<_>>(), hits);
    let details = row.get_document("$searchScoreDetails").unwrap();
    assert_eq!(details.get_f64("value").unwrap(), row.get_f64("$searchScore").unwrap(), "{details}");
}
