//! What the parser makes of a text. The expected results are those of Lucene's parser.

use super::{Leaf, Problem, parse};
use crate::engine::{FieldName, Query};

/// The query as Lucene writes it, with every clause as the field and what the parser read.
fn parsed(text: &str) -> Result<String, String> {
    let mut leaf = |path: &str, leaf: Leaf| {
        let text = match leaf {
            Leaf::Text(text) if text == "the" => return Ok(None),
            Leaf::Regexp(pattern) if pattern == "(" => return Err(Problem::from(format!("'{pattern}' is no pattern"))),
            Leaf::Text(text) => text,
            other => format!("{other:?}"),
        };
        let text = if path == "f" { text } else { format!("{path}:{text}") };
        Ok(Some(Query::term(&FieldName::path(path), &text).leaf("", None, text)))
    };
    parse(text, "f", &mut leaf).map(|query| query.map_or_else(String::new, |query| query.text()))
}

#[rstest::rstest]
#[case::optional_by_default("a b", "a b")]
#[case::and_binds_its_neighbours_only("a OR b AND c || d", "a +b +c d")]
#[case::modifiers("+a -b !c NOT d", "+a -b -c -d")]
#[case::an_excluded_clause_stays_excluded_before_and("-a && b", "-a +b")]
#[case::a_group("a (b c)^2 (d)", "a (b c)^2.0 d")]
#[case::a_field_for_a_group("g:(a f:b)", "g:a b")]
#[case::nothing_left("the", "")]
#[case::a_clause_that_is_not_there("+the a", "a")]
#[case::escapes(r"a\:b \u0066ox a\ b", "a:b fox a b")]
#[case::a_lone_operator_is_a_term("a - b", "a - b")]
#[case::patterns(r"fo* f?x /f.x/", r#"Prefix("fo") Wildcard("f?x") Regexp("f.x")"#)]
#[case::fuzzy("a~ b~1 c~0.5", r#"Fuzzy("a", 2.0) Fuzzy("b", 1.0) Fuzzy("c", 0.5)"#)]
#[case::phrases(r#""a b" "a b"~3"#, r#"Phrase("a b", 0) Phrase("a b", 3)"#)]
#[case::ranges("[a TO b} {* TO b]", r#"Range(Some("a"), Some("b"), true, false) Range(None, Some("b"), false, true)"#)]
fn a_text_is_read_as_lucene_reads_it(#[case] text: &str, #[case] expected: &str) {
    assert_eq!(parsed(text).as_deref(), Ok(expected));
}

#[rstest::rstest]
#[case::open_group("(a", "Encountered \"<EOF>\" at line 1, column 2.\nWas expecting one of:\n    <AND> ...")]
#[case::open_phrase("a \"b", "Lexical error at line 1, column 5.  Encountered: <EOF> after prefix \"\\\"b\" (in lexical state 2)")]
#[case::a_last_character_that_starts_nothing("foo]", "Lexical error at line 1, column 5.  Encountered: <EOF> (in lexical state 2)")]
#[case::a_clause_is_made_before_the_next_is_read("/(/ a /", "'(' is no pattern")]
#[case::unfinished_escape(r"\u12", "Truncated Unicode escape sequence.")]
fn an_error_has_the_text_of_lucene(#[case] text: &str, #[case] expected: &str) {
    let error = parsed(text).unwrap_err();
    assert!(error.starts_with(&format!("Cannot parse '{text}': {expected}")), "{error}");
}

#[rstest::rstest]
#[case::one_boost(format!("a^{}", "9".repeat(40)))]
#[case::boosts_in_each_other("(".repeat(200) + "a" + &")^2".repeat(200))]
fn a_boost_that_is_too_large_for_a_float_is_refused(#[case] text: String) {
    let query = parse(&text, "f", &mut |path, _| Ok(Some(Query::term(&FieldName::path(path), "a")))).unwrap().unwrap();
    assert_eq!(query.count_leaves(1024), Err("boost must be a positive float, got Infinity".to_owned()));
}

/// Took minutes when the column of every token was counted from the start of the text.
/// The bound leaves room for a loaded machine: it took 4 s alone and 10 s next to other tests.
#[test]
fn a_long_text_is_read_at_once() {
    let started = std::time::Instant::now();
    let text = "\"\" ".repeat(100_000) + "(";
    let error = parsed(&text).unwrap_err();
    assert!(error.contains("Encountered \"<EOF>\" at line 1, column 300001.\n"), "{error}");
    assert!(started.elapsed() < std::time::Duration::from_secs(60), "{:?}", started.elapsed());
}

#[test]
fn groups_that_would_fill_the_stack_are_refused() {
    let parsed = |depth: usize| {
        let text = "(".repeat(depth) + "a" + &")".repeat(depth);
        crate::on_command_stack(move || parse(&text, "f", &mut |_, _| Ok(None)).map(drop))
    };
    assert_eq!(parsed(super::DEEPEST), Ok(()));
    assert_eq!(parsed(super::DEEPEST + 1), Err("unknown error".to_owned()));
}
