//! Where the text of a field has what a query asks for (`FieldOffsetStrategy`, `PhraseHelper`
//! and `MultiTermHighlighting` of Lucene's `UnifiedHighlighter`).

use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Bound, RangeBounds};

use crate::analysis::Units;
use crate::engine::{Engine, FieldName, Label, MultiTerm, Occur, Query, Size, Span, TermPattern, unordered};
use crate::features::lucene::only_required;
use crate::query::term::{Pattern, TermRange};

/// One place in a text that a query asks for, in UTF-16 units.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Occurrence {
    pub start: usize,
    pub end: usize,
    /// What it is an occurrence of, and how often the document has that.
    pub term: String,
    pub freq: usize,
}

/// What a query asks of a text. Like the reference's highlighter it does not look at which
/// string field a term is for.
#[derive(Debug, Default)]
pub struct Terms {
    /// Every term in the query.
    all: BTreeSet<String>,
    /// The terms that count wherever they are, when the query has spans too.
    anywhere: BTreeSet<String>,
    spans: Vec<Span>,
    patterns: Vec<(MultiTerm, FieldName, String)>,
    /// A query of which the highlighter cannot tell what it matches without the text.
    opaque: bool,
}

/// A token of the text: its position and offsets.
#[derive(Debug, Clone)]
struct Place {
    term: String,
    position: i64,
    start: usize,
    end: usize,
}

/// The positions `start..end` of a span and the tokens that make it.
#[derive(Debug, Clone, PartialEq)]
struct Found {
    start: i64,
    end: i64,
    tokens: Vec<usize>,
}

impl Terms {
    /// `seen` is false for a query that is wrapped for explain, which hides all of it.
    pub fn of(query: &Query, seen: bool) -> Self {
        let mut terms = Self::default();
        terms.collect(query, seen);
        terms
    }

    pub fn is_empty(&self) -> bool {
        self.all.is_empty() && !self.needs_analysis()
    }

    /// Whether the terms of the query are not known before the text is analyzed.
    pub fn needs_analysis(&self) -> bool {
        !self.patterns.is_empty() || self.opaque
    }

    /// Gathers the terms. Phrases below a query that `WeightedSpanTermExtractor` does not know
    /// are not `seen`: their terms count on their own, unless another phrase is seen.
    fn collect(&mut self, query: &Query, seen: bool) {
        match query {
            Query::Terms(_, terms, _) => {
                self.all.extend(terms.iter().cloned());
                self.anywhere.extend(terms.iter().filter(|_| seen).cloned());
            }
            Query::Phrase(field, positions, slop) => {
                self.all.extend(positions.iter().flat_map(|(_, terms)| terms).cloned());
                let any = |terms: &Vec<String>| Span::Or(terms.iter().map(|term| Span::Term(field.clone(), term.clone())).collect());
                let clauses: Vec<Span> = positions.iter().map(|(_, terms)| any(terms)).collect();
                let size = u32::try_from(clauses.len()).unwrap_or(u32::MAX);
                let reach = positions.last().zip(positions.first()).map_or(0, |(last, first)| last.0 - first.0 + 1);
                let gaps = reach.saturating_sub(size);
                let near = if *slop == 0 { Span::Ordered(clauses, gaps) } else { Span::Unordered(clauses, slop + gaps) };
                self.spans.extend(seen.then_some(near));
            }
            Query::Span(span) => {
                let mut terms = BTreeSet::new();
                span.terms(&mut terms);
                self.all.extend(terms.into_iter().map(|(_, term)| term.to_owned()));
                self.spans.extend(seen.then(|| span.clone()));
                self.opaque |= seen && rewrites(span);
            }
            Query::Graph(_, graph) => self.all.extend(graph.iter().flatten().flatten().cloned()),
            Query::Matching(..) | Query::Nearest(..) => {}
            Query::Boolean(clauses) | Query::AtLeast(_, clauses) => {
                // `DisableBulkScorerQuery` around the only required clause of a compound hides it.
                let compound = clauses.iter().any(|(_, query)| matches!(query, Query::Labeled(Label::Clause(_), _)));
                let hidden = only_required(clauses).filter(|_| compound && matches!(query, Query::Boolean(_)));
                let bare = |query: &'_ Query| {
                    if let Query::Labeled(Label::Clause(_), inner) = query { inner.as_ref().clone() } else { query.clone() }
                };
                let mut filters: Vec<Query> = Vec::new();
                for (position, (occur, clause)) in clauses.iter().enumerate().filter(|(_, (occur, _))| *occur != Occur::MustNot) {
                    // Equal filters are one to Lucene; other clauses count as often as they are given.
                    if *occur == Occur::Filter {
                        let clause = bare(clause);
                        if filters.contains(&clause) {
                            continue;
                        }
                        filters.push(clause);
                    }

                    self.collect(clause, seen && hidden != Some(position));
                }
            }
            Query::DisMax(queries, _) => queries.iter().for_each(|query| self.collect(query, seen)),
            Query::Boost(query, _) | Query::Constant(query) | Query::Function(query, _) | Query::Labeled(Label::Clause(_), query) => {
                self.collect(query, seen);
            }
            Query::Embedded(_, query, _) | Query::Descendants(_, query) => self.collect(query, false),
            Query::Labeled(Label::Automaton, query) => {
                self.opaque = true;
                self.collect(query, false);
            }
            // What the converter adds is not here yet.
            Query::Labeled(Label::Leaf(_) | Label::Wrapper(_) | Label::OrElse(..), _) => {}
            Query::Labeled(Label::Pattern(kind, field, text), _) => match selection(*kind, text) {
                Selection::Nothing => {}
                Selection::Term(term) => drop(self.all.insert(term)),
                Selection::Pattern => self.patterns.push((*kind, field.clone(), text.clone())),
            },
            Query::MatchAll | Query::Typed(..) | Query::Exists(_) | Query::Labeled(Label::Equals, _) => {}
        }
    }

    /// The occurrences in the values of a field, in the order of the text.
    pub fn occurrences(&self, engine: &Engine, field: &FieldName, values: &[&str]) -> Vec<Occurrence> {
        let mut places = Vec::new();
        let (mut position, mut before) = (-1, 0);
        for value in values {
            let units = Units::of(value);
            let (tokens, gap) = engine.tokens(field, value);
            for token in tokens {
                position += i64::from(token.position_increment);
                let (start, end) = (before + units.at(token.start), before + units.at(token.end));
                places.push(Place { term: token.term, position, start, end });
            }
            position += i64::from(gap);
            before += value.encode_utf16().count() + 1;
        }
        let mut found = Vec::new();
        let mut add = |term: &str, mut offsets: Vec<(usize, usize)>| {
            offsets.sort_unstable();
            let freq = offsets.len();
            found.extend(offsets.into_iter().map(|(start, end)| Occurrence { start, end, term: term.to_owned(), freq }));
        };
        let offsets = |wanted: &dyn Fn(&str) -> bool| {
            places.iter().filter(|place| wanted(&place.term)).map(|place| (place.start, place.end)).collect()
        };
        let anywhere = if self.spans.is_empty() { &self.all } else { &self.anywhere };
        anywhere.iter().for_each(|term| add(term, offsets(&|own| own == term)));
        let in_spans: BTreeSet<usize> = self.spans.iter().flat_map(|span| spans(span, &places)).flat_map(|found| found.tokens).collect();
        let mut by_term: BTreeMap<&str, BTreeSet<(usize, usize)>> = BTreeMap::new();
        for place in in_spans.into_iter().filter_map(|at| places.get(at)).filter(|place| !anywhere.contains(&place.term)) {
            by_term.entry(&place.term).or_default().insert((place.start, place.end));
        }
        by_term.into_iter().for_each(|(term, offsets)| add(term, offsets.into_iter().collect()));
        for (kind, field, text) in &self.patterns {
            // Queries with the same text count as one term.
            let edits =
                if let MultiTerm::Fuzzy(edits, _) | MultiTerm::Automaton(edits, _) = kind { format!("~{edits}") } else { String::new() };
            let star = if *kind == MultiTerm::Prefix { "*" } else { "" };
            add(&format!("$type:{field}:{text}{edits}{star}"), offsets(&matcher(*kind, text)));
        }
        found.sort_by(|a, b| (a.start, a.end, &a.term).cmp(&(b.start, b.end, &b.term)));
        found
    }
}

/// Whether Lucene rewrites a span query before it looks for it
/// (`WeightedSpanTermExtractor.mustRewriteQuery`).
fn rewrites(span: &Span) -> bool {
    match span {
        Span::Term(..) => false,
        Span::Or(clauses) | Span::Ordered(clauses, _) | Span::Unordered(clauses, _) => clauses.iter().any(rewrites),
        Span::First(span, _) => rewrites(span),
        Span::Not(include, exclude) => rewrites(include) || rewrites(exclude),
        Span::Containing(..) | Span::Within(..) => true,
    }
}

/// What a multi-term query is after `CompiledAutomaton` simplified it.
enum Selection {
    Nothing,
    Term(String),
    Pattern,
}

fn selection(kind: MultiTerm, text: &str) -> Selection {
    let literal = match kind {
        MultiTerm::Range => match TermRange::parse(text, |term| Ok(term.to_owned())).map(|range| range.bounds) {
            Ok((Bound::Included(from), Bound::Included(to))) if from == to => Some(from),
            Ok((Bound::Included(from) | Bound::Excluded(from), Bound::Included(to) | Bound::Excluded(to))) if from >= to => {
                return Selection::Nothing;
            }
            _ => None,
        },
        MultiTerm::Wildcard | MultiTerm::Regexp => {
            let pattern = if kind == MultiTerm::Regexp { Pattern::Regex } else { Pattern::Wildcard }.terms(text);
            match pattern {
                Ok(TermPattern { size: Size::None, .. }) => return Selection::Nothing,
                Ok(TermPattern { size: Size::One, prefix, .. }) => Some(prefix),
                _ => None,
            }
        }
        MultiTerm::Prefix | MultiTerm::Fuzzy(..) | MultiTerm::Automaton(..) => None,
    };
    literal.map_or(Selection::Pattern, Selection::Term)
}

/// Whether a term is one that the multi-term query selects.
fn matcher(kind: MultiTerm, text: &str) -> Box<dyn Fn(&str) -> bool> {
    let pattern = match kind {
        MultiTerm::Range => {
            let range = TermRange::parse(text, |term| Ok(term.to_owned()));
            return Box::new(move |term| range.as_ref().is_ok_and(|range| range.bounds.contains(&term.to_owned())));
        }
        MultiTerm::Prefix => Pattern::Prefix,
        MultiTerm::Wildcard => Pattern::Wildcard,
        MultiTerm::Regexp => Pattern::Regex,
        MultiTerm::Fuzzy(edits, prefix) | MultiTerm::Automaton(edits, prefix) => {
            let (text, prefix) = (text.to_owned(), text.chars().zip(0..prefix).map(|(c, _)| c).collect::<String>());
            return Box::new(move |term| {
                let close = u32::try_from(strsim::osa_distance(&text, term)).is_ok_and(|distance| distance <= edits);
                close && term.starts_with(&prefix)
            });
        }
    };
    match pattern.terms(text) {
        Ok(terms) => Box::new(move |term| terms.matches(term)),
        Err(_) => Box::new(|_| false),
    }
}

/// The spans of a query in the order Lucene's `Spans` give them, each with its tokens.
fn spans(span: &Span, places: &[Place]) -> Vec<Found> {
    let all = |clauses: &[Span]| clauses.iter().map(|clause| spans(clause, places)).collect::<Vec<_>>();
    match span {
        Span::Term(_, term) => {
            let own = places.iter().enumerate().filter(|(_, place)| place.term == *term);
            own.map(|(at, place)| Found { start: place.position, end: place.position + 1, tokens: vec![at] }).collect()
        }
        Span::Or(clauses) => {
            let mut found = all(clauses).concat();
            found.sort_by_key(|found| (found.start, found.end));
            found
        }
        Span::Ordered(clauses, slop) => ordered(&all(clauses), i64::from(*slop)),
        Span::Unordered(clauses, slop) => {
            let (clauses, mut found) = (all(clauses), Vec::new());
            let clauses: Vec<&[Found]> = clauses.iter().map(Vec::as_slice).collect();
            unordered(
                &clauses,
                i64::from(*slop),
                |span| (span.start, span.end),
                |start, end, window| {
                    found.push(Found { start, end, tokens: window.iter().flat_map(|span| span.tokens.iter().copied()).collect() });
                },
            );
            found
        }
        Span::First(span, end) => spans(span, places).into_iter().filter(|found| found.end <= i64::from(*end)).collect(),
        Span::Not(include, exclude) => {
            let excluded = spans(exclude, places);
            let overlaps = |found: &Found| excluded.iter().any(|other| other.start < found.end && other.end > found.start);
            spans(include, places).into_iter().filter(|found| !overlaps(found)).collect()
        }
        Span::Containing(big, little) => {
            let little = spans(little, places);
            let inside = |big: &Found| little.iter().find(|little| little.start >= big.start && little.end <= big.end);
            let big = spans(big, places).into_iter();
            big.filter_map(|big| Some(Found { tokens: [big.tokens.as_slice(), &inside(&big)?.tokens].concat(), ..big })).collect()
        }
        Span::Within(big, little) => {
            let big = spans(big, places);
            let around = |little: &Found| big.iter().find(|big| big.start <= little.start && big.end >= little.end);
            let little = spans(little, places).into_iter();
            little
                .filter_map(|little| Some(Found { tokens: [&around(&little)?.tokens, little.tokens.as_slice()].concat(), ..little }))
                .collect()
        }
    }
}

/// `NearSpansOrdered`: each span of the first clause with the next span of every later one.
fn ordered(clauses: &[Vec<Found>], slop: i64) -> Vec<Found> {
    let Some((first, rest)) = clauses.split_first() else {
        return Vec::new();
    };
    let near = |lead: &Found| {
        let (mut found, mut gaps) = (lead.clone(), 0);
        for clause in rest {
            let next = clause.iter().find(|next| next.start >= found.end)?;
            gaps += next.start - found.end;
            found.end = next.end;
            found.tokens.extend(&next.tokens);
        }
        (gaps <= slop).then_some(found)
    };
    first.iter().filter_map(near).collect()
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;

    fn hits(query: &Query, text: &str) -> Vec<(usize, usize, usize)> {
        let engine = Engine::new("default", &doc! {"mappings": {"dynamic": true}});
        let found = Terms::of(query, true).occurrences(&engine, &FieldName::path("f"), &[text]);
        found.iter().map(|occurrence| (occurrence.start, occurrence.end, occurrence.freq)).collect()
    }

    fn phrase(terms: &[&str], slop: u32) -> Query {
        Query::Phrase(FieldName::path("other"), (0..).zip(terms).map(|(at, term)| (at, vec![(*term).to_owned()])).collect(), slop)
    }

    fn range(text: &str) -> Query {
        Query::NONE.labeled(Label::Pattern(MultiTerm::Range, FieldName::path("f"), text.into()))
    }

    #[rstest::rstest]
    #[case::only_the_phrase_is_a_hit(phrase(&["a", "b"], 0), "b a b a", &[(2, 3, 1), (4, 5, 1)])]
    #[case::the_next_term_completes_it(phrase(&["a", "b", "c"], 2), "a b b c", &[(0, 1, 1), (2, 3, 1), (6, 7, 1)])]
    #[case::a_term_next_to_a_phrase_counts_anywhere(
        Query::Boolean(vec![(Occur::Should, phrase(&["a", "b"], 0)), (Occur::Should, Query::term(&FieldName::path("f"), "b"))]),
        "b a b",
        &[(0, 1, 2), (2, 3, 1), (4, 5, 2)]
    )]
    #[case::an_excluded_term_is_no_hit(Query::Boolean(vec![(Occur::MustNot, Query::term(&FieldName::path("f"), "a"))]), "a", &[])]
    #[case::a_pattern_counts_all_its_terms(
        Query::NONE.labeled(Label::Pattern(MultiTerm::Wildcard, FieldName::path("f"), "a*".into())),
        "ab x ac",
        &[(0, 2, 2), (5, 7, 2)]
    )]
    #[case::a_pattern_is_not_the_term_with_the_same_text(
        Query::Boolean(vec![
            (Occur::Should, Query::term(&FieldName::path("f"), "ab")),
            (Occur::Should, Query::NONE.labeled(Label::Pattern(MultiTerm::Fuzzy(1, 0), FieldName::path("f"), "ab".into()))),
        ]),
        "ab ac",
        &[(0, 2, 2), (0, 2, 1), (3, 5, 2)]
    )]
    #[case::a_range_with_one_term_is_that_term(
        Query::Boolean(vec![(Occur::Should, range("[a TO a]")), (Occur::Should, phrase(&["b", "c"], 0))]),
        "a b c",
        &[(2, 3, 1), (4, 5, 1)]
    )]
    #[case::equal_filters_count_once(Query::Boolean(vec![(Occur::Filter, range("[a TO b]")), (Occur::Filter, range("[a TO b]"))]), "a c", &[(0, 1, 1)])]
    fn hits_are_what_the_query_asks_for(#[case] query: Query, #[case] text: &str, #[case] expected: &[(usize, usize, usize)]) {
        assert_eq!(hits(&query, text), expected);
    }
}
