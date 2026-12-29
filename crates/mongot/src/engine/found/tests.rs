use std::ops::Bound;

use bson::{Document, doc};
use rstest::rstest;

use super::*;
use crate::engine::typed::{Expression, Value};
use crate::engine::{FieldName, Occur, Predicate};

/// Three segments with deleted documents: words at `t` and numbers at `n`.
fn engine() -> Engine {
    let fields = doc! {"t": {"type": "string"}, "n": {"type": "number"}};
    let mut engine = Engine::new("default", &doc! {"mappings": {"fields": fields}});
    let words = ["a b c", "b c", "c a", "a a b", "d"];
    let documents: Vec<Document> = (0..9000_i32)
        .map(|id| doc! {"_id": id, "t": words.get(usize::try_from(id).unwrap() % 5).copied().unwrap(), "n": id % 97})
        .collect();
    let segments = documents.chunks(3000).map(|chunk| engine.analyze(chunk)).collect();
    engine.merge(segments);
    for id in (0..9000).step_by(11) {
        engine.upsert(&doc! {"_id": id, "t": "e"});
    }
    engine
}

fn term(word: &str) -> Query {
    Query::term(&FieldName::path("t"), word)
}

fn range(low: i64) -> Query {
    Query::Typed("n".to_owned(), Predicate::Range(Bound::Included(Value::Long(low)), Bound::Unbounded))
}

/// Finding the matches without scores finds the documents that scoring them finds, and the scores
/// of some of them are the scores that scoring all of them gives.
#[rstest]
#[case::a_term(term("a"))]
#[case::a_rare_term(term("e"))]
#[case::every_document(Query::MatchAll)]
#[case::a_conjunction(Query::Boolean(vec![(Occur::Must, term("a")), (Occur::Filter, range(40)), (Occur::Should, term("b"))]))]
#[case::a_disjunction(Query::Boolean(vec![(Occur::Should, term("a")), (Occur::Should, term("d")), (Occur::MustNot, range(90))]))]
#[case::a_phrase(Query::Phrase(FieldName::path("t"), vec![(0, vec!["a".to_owned()]), (1, vec!["b".to_owned()])], 0))]
#[case::a_function(Query::Function(Box::new(term("c")), Expression::boost("n".to_owned(), 1.0)))]
#[case::a_constant(Query::Constant(Box::new(term("b"))))]
#[case::a_dismax(Query::DisMax(vec![term("a"), term("b")], 0.5))]
fn found_matches_are_the_scored_ones(#[case] query: Query) {
    let engine = engine();
    let matches = query.clone().run(&engine);
    let found = query.clone().found_in(&engine, None);
    assert!(!matches.is_empty());
    assert_eq!(found.len(), matches.len());
    assert_eq!(found.docs().collect::<Vec<_>>(), matches.iter().map(|(doc, _)| *doc).collect::<Vec<_>>());
    assert!(matches.iter().all(|(doc, _)| found.contains(*doc)));
    let some: Matches = matches.iter().step_by(7).copied().collect();
    let docs: Vec<DocId> = some.iter().map(|(doc, _)| *doc).collect();
    assert_eq!(query.scores_in(&engine, None, &docs), some);
}

#[test]
fn a_document_that_does_not_match_has_no_score() {
    let engine = engine();
    assert_eq!(term("d").scores_in(&engine, None, &[0, 4, 3000, 8998]), vec![(4, term("d").run(&engine).first().unwrap().1)]);
}
