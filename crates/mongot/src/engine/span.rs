//! Lucene's span queries: positions matched as spans, scored as `SpanScorer` scores them.

use std::collections::{BTreeMap, BTreeSet};

use super::bm25::Scorer;
use super::field::Field;
use super::plan::statistics;
use super::segment::Part;
use super::{DocId, Engine, FieldName, IndexOptions, Matches, Queue};

/// A query that matches spans of positions in a field.
#[derive(Debug, Clone, PartialEq)]
pub enum Span {
    /// Every occurrence of a term (`SpanTermQuery`).
    Term(FieldName, String),
    /// The spans of every clause (`SpanOrQuery`).
    Or(Vec<Span>),
    /// One span of each clause, in the order of the clauses, with at most this many positions
    /// between them (`SpanNearQuery` in order).
    Ordered(Vec<Span>, u32),
    /// One span of each clause in any order, within this slop (`SpanNearQuery`).
    Unordered(Vec<Span>, u32),
    /// The spans that end at or before a position (`SpanFirstQuery`).
    First(Box<Span>, u32),
    /// The spans of the first that no span of the second overlaps (`SpanNotQuery`).
    Not(Box<Span>, Box<Span>),
    /// The spans of the first that contain a span of the second (`SpanContainingQuery`).
    Containing(Box<Span>, Box<Span>),
    /// The spans of the second that are inside a span of the first (`SpanWithinQuery`).
    Within(Box<Span>, Box<Span>),
}

/// One span: the positions `start..end`, and the width Lucene's `Spans.width` gives it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Match {
    start: i64,
    end: i64,
    width: i64,
}

/// What a cursor is at before its first span and after its last one, as in Lucene's `Spans`.
const BEFORE: Match = Match { start: -1, end: -1, width: 0 };
const DONE: Match = Match { start: i64::MAX, end: i64::MAX, width: 0 };

/// The spans of one document, read forward.
struct Cursor<'a> {
    spans: &'a [Match],
    next: usize,
}

impl Cursor<'_> {
    fn at(&self) -> Match {
        self.next.checked_sub(1).map_or(BEFORE, |index| self.spans.get(index).copied().unwrap_or(DONE))
    }

    fn advance(&mut self) -> Match {
        self.next += 1;
        self.at()
    }
}

type Spans = BTreeMap<DocId, Vec<Match>>;

impl Span {
    /// `SpanWeight` and `SpanScorer`: BM25 over the terms of the query, on a frequency that
    /// counts every span as `1 / (1 + width)`. Gives the matches of each segment.
    pub fn score(&self, engine: &Engine, boost: f32) -> Vec<Matches> {
        let mut terms = BTreeSet::new();
        self.terms(&mut terms);
        let Some((field, _)) = terms.first() else {
            return engine.parts.iter().map(|_| Matches::new()).collect();
        };
        let known = engine.known(field, terms.iter().map(|(_, term)| *term));
        self.matches(engine, &Scorer::new(engine.similarity(field), statistics(&engine.postings(field)), &known, boost))
    }

    /// How often each document of a segment has the spans.
    pub fn frequencies(&self, engine: &Engine) -> Vec<Matches> {
        self.matches(engine, &Scorer::frequency())
    }

    fn matches(&self, engine: &Engine, scorer: &Scorer) -> Vec<Matches> {
        let mut terms = BTreeSet::new();
        self.terms(&mut terms);
        let fields = terms.first().map(|(field, _)| engine.postings(field)).unwrap_or_default();
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_precision_loss,
            clippy::as_conversions,
            reason = "Lucene adds each span in double and narrows the sum to float"
        )]
        let freq = |spans: &[Match]| spans.iter().fold(0.0_f32, |freq, span| (f64::from(freq) + 1.0 / (1.0 + span.width as f64)) as f32);
        let matches = |(part, field): (&Part, &Option<&Field>)| {
            let norm = |doc| field.map_or(0, |field| field.norms.get(doc));
            self.spans(part).into_iter().map(|(doc, spans)| (doc, scorer.score(freq(&spans), norm(doc)))).collect()
        };
        engine.parts.iter().zip(&fields).map(matches).collect()
    }

    /// Fails where Lucene does when it reads the spans: at a term of a field without positions,
    /// and at a distance of one clause.
    pub fn check(&self, engine: &Engine) -> Result<(), String> {
        engine.parts.iter().try_for_each(|part| self.is_readable(engine, part).map(drop))
    }

    /// Whether a segment has what the query needs. Lucene stops reading at what is not there.
    fn is_readable(&self, engine: &Engine, part: &Part) -> Result<bool, String> {
        let both = |one: &Self, other: &Self| Ok(one.is_readable(engine, part)? && other.is_readable(engine, part)?);
        match self {
            Self::Term(field, term) => {
                let is_there = part.segment.fields.get(field).is_some_and(|field| field.find(term).is_some());
                if is_there && engine.index_options(field) < IndexOptions::Positions {
                    let field = engine.lucene_field(field);
                    return Err(format!("field \"{field}\" was indexed without position data; cannot run SpanTermQuery (term={term})"));
                }
                Ok(is_there)
            }
            Self::Or(clauses) => clauses.iter().try_fold(false, |any, clause| Ok(clause.is_readable(engine, part)? || any)),
            Self::Ordered(clauses, _) | Self::Unordered(clauses, _) => {
                for clause in clauses {
                    if !clause.is_readable(engine, part)? {
                        return Ok(false);
                    }
                }
                if clauses.len() < 2 { Err(format!("Less than 2 subSpans.size():{}", clauses.len())) } else { Ok(true) }
            }
            Self::First(span, _) => span.is_readable(engine, part),
            Self::Not(include, exclude) => {
                let found = include.is_readable(engine, part)?;
                if found {
                    exclude.is_readable(engine, part)?;
                }
                Ok(found)
            }
            Self::Containing(big, little) | Self::Within(big, little) => both(big, little),
        }
    }

    /// The terms whose statistics the score uses (`SpanWeight.extractTermStates`).
    pub fn terms<'a>(&'a self, terms: &mut BTreeSet<(&'a FieldName, &'a str)>) {
        match self {
            Self::Term(field, term) => drop(terms.insert((field, term))),
            Self::Or(clauses) | Self::Ordered(clauses, _) | Self::Unordered(clauses, _) => {
                clauses.iter().for_each(|clause| clause.terms(terms))
            }
            Self::First(span, _) | Self::Not(span, _) => span.terms(terms),
            Self::Containing(big, little) | Self::Within(big, little) => [big, little].iter().for_each(|span| span.terms(terms)),
        }
    }

    /// The number of terms, with those that occur again.
    pub fn leaves(&self) -> usize {
        match self {
            Self::Term(..) => 1,
            Self::Or(clauses) | Self::Ordered(clauses, _) | Self::Unordered(clauses, _) => clauses.iter().map(Self::leaves).sum(),
            Self::First(span, _) => span.leaves(),
            Self::Not(one, other) | Self::Containing(one, other) | Self::Within(one, other) => one.leaves() + other.leaves(),
        }
    }

    /// The spans per document, for the documents that have any.
    fn spans(&self, part: &Part) -> Spans {
        let combined = |clauses: Vec<&Span>, combine: &dyn Fn(&[&[Match]]) -> Vec<Match>| {
            let lists: Vec<Spans> = clauses.iter().map(|clause| clause.spans(part)).collect();
            let docs = lists.first().into_iter().flat_map(BTreeMap::keys);
            let of = |doc| lists.iter().map(|list| list.get(doc).map_or(&[][..], Vec::as_slice)).collect::<Vec<_>>();
            let spans = docs.map(|doc| (*doc, combine(&of(doc))));
            spans.filter(|(_, spans)| !spans.is_empty()).collect()
        };
        match self {
            Self::Term(field, term) => {
                let span = |position| Match { start: i64::from(position) - 1, end: i64::from(position), width: 0 };
                let mut spans = Spans::new();
                if let Some(term) = part.segment.fields.get(field).and_then(|field| field.find(term)) {
                    term.positions(|doc, position| spans.entry(doc).or_default().push(span(position)));
                }
                spans
            }
            Self::Or(clauses) => {
                let mut spans = Spans::new();
                for (doc, found) in clauses.iter().flat_map(|clause| clause.spans(part)) {
                    spans.entry(doc).or_default().extend(found);
                }
                spans.values_mut().for_each(|spans| spans.sort_by_key(|span| (span.start, span.end)));
                spans
            }
            Self::Ordered(clauses, slop) => combined(clauses.iter().collect(), &|lists| ordered(lists, i64::from(*slop))),
            Self::Unordered(clauses, slop) => combined(clauses.iter().collect(), &|lists| {
                let mut spans = Vec::new();
                let window = |start, end, _: &[&Match]| spans.push(Match { start, end, width: end - start });
                unordered(lists, i64::from(*slop), |span| (span.start, span.end), window);
                spans
            }),
            Self::First(span, end) => combined(vec![span], &|lists| {
                let spans = lists.concat().into_iter().take_while(|span| span.start < i64::from(*end));
                spans.filter(|span| span.end <= i64::from(*end)).collect()
            }),
            Self::Not(include, exclude) => combined(vec![include, exclude], &|lists| {
                filtered(lists, |span, excluded| {
                    while excluded.at().end <= span.start {
                        excluded.advance();
                    }
                    excluded.at().start >= span.end
                })
            }),
            Self::Containing(big, little) => combined(vec![big, little], &|lists| {
                filtered(lists, |span, little| {
                    while little.at().start < span.start {
                        little.advance();
                    }
                    span.end >= little.at().end
                })
            }),
            Self::Within(big, little) => combined(vec![little, big], &|lists| {
                filtered(lists, |span, big| {
                    while big.at().end < span.end {
                        big.advance();
                    }
                    big.at().start <= span.start
                })
            }),
        }
    }
}

/// The spans of the first list that `keep` accepts, given a cursor over the second list.
fn filtered(lists: &[&[Match]], mut keep: impl FnMut(&Match, &mut Cursor<'_>) -> bool) -> Vec<Match> {
    let [spans, others] = lists else {
        return Vec::new();
    };
    let mut cursor = Cursor { spans: others, next: 0 };
    spans.iter().filter(|span| keep(span, &mut cursor)).copied().collect()
}

/// `NearSpansOrdered`: for each span of the first clause, the next span of every later clause
/// that starts at or after the end of the one before it. The width is the sum of the gaps.
fn ordered(lists: &[&[Match]], slop: i64) -> Vec<Match> {
    let Some((first, rest)) = lists.split_first() else {
        return Vec::new();
    };
    let mut cursors: Vec<Cursor<'_>> = rest.iter().map(|spans| Cursor { spans, next: 0 }).collect();
    let mut found = Vec::new();
    for lead in *first {
        let (mut previous, mut width) = (*lead, 0);
        for cursor in &mut cursors {
            while cursor.at().start < previous.end {
                cursor.advance();
            }
            if cursor.at() == DONE {
                return found;
            }
            width += cursor.at().start - previous.end;
            previous = cursor.at();
        }
        if width <= slop {
            found.push(Match { start: lead.start, end: previous.end, width });
        }
    }
    found
}

/// `NearSpansUnordered`: a window of one span per clause, moved by advancing the clause that
/// starts first. It matches when the positions it covers outside its spans fit the slop. `place`
/// gives the start and end of a span, and `found` gets those of each matching window with its spans.
pub fn unordered<T>(clauses: &[&[T]], slop: i64, place: impl Fn(&T) -> (i64, i64), mut found: impl FnMut(i64, i64, &[&T])) {
    let mut rest: Vec<_> = clauses.iter().map(|spans| spans.iter()).collect();
    let Some(mut window) = rest.iter_mut().map(Iterator::next).collect::<Option<Vec<&T>>>() else {
        return;
    };
    // The order of Lucene's queue says which of two equal spans moves on first.
    let less = |a: &((i64, i64), usize), b: &((i64, i64), usize)| a.0 < b.0;
    let mut queue = Queue::new();
    window.iter().enumerate().for_each(|(clause, span)| queue.push((place(span), clause), less));
    let mut max_end = window.iter().map(|span| place(span).1).max().unwrap_or_default();
    let mut total: i64 = window.iter().map(|span| place(span)).map(|(start, end)| end - start).sum();
    while let Some(((start, end), clause)) = queue.top().copied() {
        if max_end - start - total <= slop {
            found(start, max_end, &window);
        }
        let Some(next) = rest.get_mut(clause).and_then(Iterator::next) else {
            return;
        };
        let moved = place(next);
        window.iter_mut().skip(clause).take(1).for_each(|span| *span = next);
        queue.replace_top((moved, clause), less);
        total += moved.1 - moved.0 - (end - start);
        max_end = max_end.max(moved.1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spans(positions: &[(i64, i64)]) -> Vec<Match> {
        positions.iter().map(|(start, end)| Match { start: *start, end: *end, width: 0 }).collect()
    }

    fn found(spans: &[Match]) -> Vec<(i64, i64, i64)> {
        spans.iter().map(|span| (span.start, span.end, span.width)).collect()
    }

    #[rstest::rstest]
    // "a b" in "a b": adjacent. "a x b": one gap. "b a": out of order.
    #[case(&[(0, 1)], &[(1, 2)], 0, &[(0, 2, 0)])]
    #[case(&[(0, 1)], &[(2, 3)], 1, &[(0, 3, 1)])]
    #[case(&[(0, 1)], &[(2, 3)], 0, &[])]
    #[case(&[(1, 2)], &[(0, 1)], 5, &[])]
    // Every "a" pairs with the next "b" after it.
    #[case(&[(0, 1), (1, 2)], &[(2, 3)], 1, &[(0, 3, 1), (1, 3, 0)])]
    fn ordered_spans_are_as_wide_as_their_gaps(
        #[case] a: &[(i64, i64)],
        #[case] b: &[(i64, i64)],
        #[case] slop: i64,
        #[case] expected: &[(i64, i64, i64)],
    ) {
        assert_eq!(found(&ordered(&[&spans(a), &spans(b)], slop)), expected);
    }

    #[rstest::rstest]
    #[case(&[(0, 1)], &[(1, 2)], 0, &[(0, 2)])]
    #[case(&[(2, 3)], &[(0, 1)], 1, &[(0, 3)])]
    #[case(&[(2, 3)], &[(0, 1)], 0, &[])]
    #[case(&[(0, 1), (3, 4)], &[(2, 3)], 0, &[(2, 4)])]
    // Of two equal spans the one that Lucene's heap has on top moves first; checked with Lucene.
    #[case::equal_spans(&[(0, 1), (9, 10)], &[(0, 1), (2, 3)], 1, &[(0, 1)])]
    fn unordered_spans_are_windows(#[case] a: &[(i64, i64)], #[case] b: &[(i64, i64)], #[case] slop: i64, #[case] expected: &[(i64, i64)]) {
        let mut windows = Vec::new();
        unordered(&[a, b], slop, |span| *span, |start, end, _| windows.push((start, end)));
        assert_eq!(windows, expected);
    }
}
