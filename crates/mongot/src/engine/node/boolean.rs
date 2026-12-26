//! `BooleanQuery` on one segment: required, optional and excluded clauses, window by window.

use super::{ANY, Hits, Node, ROUNDING, float};
use crate::engine::Occur;
use crate::engine::window::{EMPTY, Mask, Ranks, WINDOW, combine, contains, count, insert, is_empty, narrow, slots};

/// Scoring fewer documents than this in a window takes less time than finding out which of them
/// can be left out.
const FEW: usize = 64;
/// The matches of an optional term are collected once when it has fewer than this in a window,
/// and fewer than the second number when there are more than `MANY` clauses.
const RARE: usize = 8;
pub(super) const RARE_AMONG_MANY: usize = 100;
pub(super) const MANY: usize = 8;

/// A match of a clause that has few.
#[derive(Clone, Copy)]
struct Rare {
    clause: usize,
    slot: usize,
    score: f32,
}

/// `BooleanQuery`: at least `minimum` of the optional clauses have to match.
pub struct Boolean<'a> {
    pub clauses: Vec<(Occur, Node<'a>)>,
    pub(super) minimum: u32,
    /// Per window, the matches of the optional clauses that have few, in the order of the clauses.
    /// They are collected once, because looking a rare term up in every window takes longer than
    /// reading it. Their places in `clauses` hold `Nothing`.
    rare: Vec<Vec<Rare>>,
    /// What one clause finds, and the sums of the required and of the optional clauses of the
    /// documents being scored, in their order. They are kept from window to window because
    /// filling them takes time.
    found: Hits,
    sums: Vec<(f64, f64)>,
    /// The clauses that are not optional, cheapest first, as `docs` asks them.
    order: Vec<usize>,
}

impl<'a> Boolean<'a> {
    pub fn new(mut clauses: Vec<(Occur, Node<'a>)>, minimum: u32) -> Self {
        // With many clauses, few documents can be left out by what the others can add.
        let most = if clauses.len() > MANY { RARE_AMONG_MANY } else { RARE };
        let mut rare: Vec<Vec<Rare>> = Vec::new();
        for (clause, (occur, node)) in clauses.iter_mut().enumerate() {
            let Node::Terms(terms, scorer) = node else {
                continue;
            };
            let [term] = terms.as_slice() else {
                continue;
            };
            if *occur != Occur::Should || term.density() >= most {
                continue;
            }
            term.each_window(|window, slot, posting| {
                if window >= rare.len() {
                    rare.resize_with(window + 1, Vec::new);
                }
                let score = scorer.score(float(term.freq(posting)), term.norm(narrow(window * WINDOW + slot)));
                rare.get_mut(window).into_iter().for_each(|rare| rare.push(Rare { clause, slot, score }));
            });
            *node = Node::Nothing;
        }
        let mut order: Vec<usize> =
            (0..clauses.len()).filter(|clause| clauses.get(*clause).is_some_and(|(occur, _)| *occur != Occur::Should)).collect();
        order.sort_by_cached_key(|clause| clauses.get(*clause).map(|(_, node)| node.cost()));
        Self { clauses, minimum, rare, found: Hits::default(), sums: Vec::new(), order }
    }

    fn rare(&self, window: usize) -> &[Rare] {
        self.rare.get(window).map_or(&[], Vec::as_slice)
    }

    /// Keeps of `docs` the documents that match in a window.
    pub(super) fn keep(&self, window: usize, docs: &mut Mask) {
        let clauses = || self.order.iter().filter_map(|clause| self.clauses.get(*clause));
        for (occur, node) in clauses() {
            if *occur == Occur::MustNot {
                let found = node.docs(window, docs);
                combine(docs, &found, |docs, found| docs & !found);
            } else {
                node.keep(window, docs);
            }
            if is_empty(docs) {
                return;
            }
        }
        let required = clauses().any(|(occur, _)| *occur != Occur::MustNot);
        let kept = match self.minimum.max(u32::from(!required)) {
            0 => return,
            1 => {
                let mut any = EMPTY;
                self.rare(window).iter().for_each(|rare| insert(&mut any, rare.slot));
                combine(&mut any, docs, |a, b| a & b);
                self.optional(window, docs).for_each(|found| combine(&mut any, &found, |a, b| a | b));
                any
            }
            minimum => {
                let mut counts = vec![0_u32; WINDOW];
                for rare in self.rare(window).iter().filter(|rare| contains(docs, rare.slot)) {
                    counts.get_mut(rare.slot).into_iter().for_each(|count| *count += 1);
                }
                for found in self.optional(window, docs) {
                    slots(&found).filter_map(|slot| counts.get_mut(slot).map(|count| *count += 1)).for_each(drop);
                }
                let mut enough = EMPTY;
                counts.iter().enumerate().filter(|(_, count)| **count >= minimum).for_each(|(slot, _)| insert(&mut enough, slot));
                enough
            }
        };
        *docs = kept;
    }

    /// What each optional clause finds among `docs`.
    fn optional<'s>(&'s self, window: usize, docs: &'s Mask) -> impl Iterator<Item = Mask> + 's {
        let should = self.clauses.iter().filter(|(occur, _)| *occur == Occur::Should);
        should.map(move |(_, node)| node.docs(window, docs))
    }

    /// The highest score a document of the window can have: the bounds of the clauses summed as
    /// [`Boolean::score`] sums their scores, so that rounding cannot take a score above it. The
    /// rare matches are in the order of their clauses, so one pass over both finds those of each.
    pub(super) fn bound(&self, window: usize) -> f64 {
        let mut rare = self.rare(window).iter().peekable();
        let (mut required, mut optional) = (0.0, 0.0);
        for (clause, (occur, node)) in self.clauses.iter().enumerate() {
            let mut bound = if matches!(occur, Occur::Must | Occur::Should) { node.bound(window).max(0.0) } else { 0.0 };
            while let Some(found) = rare.next_if(|found| found.clause <= clause) {
                if found.clause == clause {
                    bound = bound.max(f64::from(found.score));
                }
            }
            *(if *occur == Occur::Must { &mut required } else { &mut optional }) += bound;
        }
        f64::from(narrow_sum(required) + narrow_sum(optional))
    }

    /// The bounds of the clauses; 0 for those that do not score.
    fn bounds(&self, window: usize) -> Vec<f64> {
        let bound = |(occur, node): &(Occur, Node<'_>)| match occur {
            Occur::Must | Occur::Should => node.bound(window).max(0.0),
            Occur::Filter | Occur::MustNot => 0.0,
        };
        let mut bounds: Vec<f64> = self.clauses.iter().map(bound).collect();
        for rare in self.rare(window) {
            bounds.get_mut(rare.clause).into_iter().for_each(|bound| *bound = bound.max(f64::from(rare.score)));
        }
        bounds
    }

    /// The matches in a window of one of the clauses that have few.
    fn rare_of(&self, window: usize, clause: usize) -> &[Rare] {
        let rare = self.rare(window);
        let place = |clause: usize| rare.partition_point(|rare| rare.clause < clause);
        rare.get(place(clause)..place(clause + 1)).unwrap_or_default()
    }

    /// Keeps of `docs` those that may score above `floor`. A document that does, has in every
    /// clause it matches more than the floor without the most the other clauses can add.
    /// Each clause keeps the documents that pass it, whatever else it is asked about, so the
    /// optional clauses that a candidate needs are asked first when they cost less than the
    /// required ones; the required ones are then asked only about the few documents left.
    fn keep_candidates(&self, window: usize, docs: &mut Mask, floor: f64) {
        if floor == ANY || count(docs) < FEW {
            return;
        }
        let bounds = self.bounds(window);
        let total = bounds.iter().sum::<f64>() * ROUNDING;
        let mut without_optional = 0.0;
        let mut optional = Vec::new();
        for (clause, ((occur, node), bound)) in self.clauses.iter().zip(&bounds).enumerate() {
            match occur {
                Occur::Must => without_optional += bound,
                Occur::Should => optional.push((clause, node, *bound)),
                Occur::Filter | Occur::MustNot => {}
            }
        }
        let needed = (without_optional * ROUNDING <= floor).then(|| needed(optional, without_optional, floor, total));
        let required = || self.clauses.iter().zip(&bounds).filter(|((occur, _), _)| *occur == Occur::Must);
        let keep_required = |docs: &mut Mask| {
            for ((_, node), bound) in required() {
                if is_empty(docs) {
                    return;
                }
                node.keep_above(window, docs, floor - (total - bound));
            }
        };
        let Some(needed) = needed else {
            return keep_required(docs);
        };
        let optional_cost = needed.iter().map(|(_, node, _)| asking_cost(node)).fold(0, usize::saturating_add);
        let required_cost = required().map(|((_, node), _)| asking_cost(node)).min().unwrap_or(usize::MAX);
        if optional_cost < required_cost {
            self.keep_any(window, &needed, docs);
            keep_required(docs);
        } else {
            keep_required(docs);
            self.keep_any(window, &needed, docs);
        }
    }

    /// Keeps of `docs` those that match one of the `needed` optional clauses with more than its
    /// least score.
    fn keep_any(&self, window: usize, needed: &[(usize, &Node<'_>, f64)], docs: &mut Mask) {
        let mut any = EMPTY;
        for (clause, node, least) in needed {
            let rare = self.rare_of(window, *clause).iter().filter(|rare| f64::from(rare.score) > *least);
            rare.filter(|rare| contains(docs, rare.slot)).for_each(|rare| insert(&mut any, rare.slot));
            let mut found = *docs;
            node.keep_above(window, &mut found, *least);
            combine(&mut any, &found, |a, b| a | b);
        }
        *docs = any;
    }

    /// Required clauses are summed in double, optional clauses are summed in double, and the two
    /// sums are added as floats.
    pub(super) fn hits(&mut self, window: usize, accept: &Mask, floor: f64, hits: &mut Hits) {
        hits.docs = *accept;
        self.keep(window, &mut hits.docs);
        hits.scored = hits.docs;
        self.keep_candidates(window, &mut hits.scored, floor);
        self.score(window, hits);
    }

    /// The same scores, of only the matches that may score above `floor`: the candidates are
    /// found first, and only they are matched against every clause.
    pub(super) fn best(&mut self, window: usize, accept: &Mask, floor: f64, hits: &mut Hits) {
        hits.docs = *accept;
        self.keep_candidates(window, &mut hits.docs, floor);
        self.keep(window, &mut hits.docs);
        hits.scored = hits.docs;
        self.score(window, hits);
    }

    /// Scores the documents of `hits.scored`. The sums of a document are at its rank among them,
    /// so that only as many are cleared as there are documents to score.
    fn score(&mut self, window: usize, hits: &mut Hits) {
        if is_empty(&hits.scored) {
            return;
        }
        let ranks = Ranks::new(&hits.scored);
        self.sums.clear();
        self.sums.resize(ranks.len(), (0.0, 0.0));
        let mut rare = self.rare.get(window).map_or(&[][..], Vec::as_slice).iter().peekable();
        for (clause, (occur, node)) in self.clauses.iter_mut().enumerate() {
            while let Some(rare) = rare.next_if(|rare| rare.clause == clause) {
                if let Some((_, optional)) = ranks.of(rare.slot).and_then(|rank| self.sums.get_mut(rank)) {
                    *optional += f64::from(rare.score);
                }
            }
            if matches!(occur, Occur::Must | Occur::Should) && !matches!(node, Node::Nothing) {
                let sums = &mut self.sums;
                node.each_score(window, ranks.docs(), &mut self.found, |slot, score| {
                    if let Some((required, optional)) = ranks.of(slot).and_then(|rank| sums.get_mut(rank)) {
                        *(if *occur == Occur::Must { required } else { optional }) += f64::from(score);
                    }
                });
            }
        }
        let Hits { scored, scores, .. } = hits;
        for (slot, (required, optional)) in slots(scored).zip(&self.sums) {
            scores.get_mut(slot).into_iter().for_each(|score| *score = narrow_sum(*required) + narrow_sum(*optional));
        }
    }
}

/// A sum of clauses, which is added in double, as a float, as in Lucene.
#[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "the double sums narrow to float, as in Lucene")]
fn narrow_sum(sum: f64) -> f32 {
    sum as f32
}

/// The optional clauses of which a candidate matches one, each with the least score it needs
/// there: the optional clauses with the lowest bounds do not reach the floor together, so a
/// candidate matches one of the others too.
fn needed<'n, 'a>(
    mut optional: Vec<(usize, &'n Node<'a>, f64)>,
    without_optional: f64,
    floor: f64,
    total: f64,
) -> Vec<(usize, &'n Node<'a>, f64)> {
    optional.sort_by(|a, b| a.2.total_cmp(&b.2));
    let mut reach = without_optional;
    let needed = optional.into_iter().skip_while(|(.., bound)| {
        reach += *bound;
        reach * ROUNDING <= floor
    });
    needed.map(|(clause, node, bound)| (clause, node, floor - (total - bound))).collect()
}

/// Roughly how much work asking a clause about the documents of a window is. A check reads every
/// document it is asked about, so it is asked last.
fn asking_cost(node: &Node<'_>) -> usize {
    match node {
        Node::Check(..) => usize::MAX,
        node => node.cost(),
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Bound;

    use bson::doc;

    use super::*;
    use crate::engine::node::{CHECKS_ASKED, TERMS_ASKED};
    use crate::engine::plan::plan;
    use crate::engine::typed::Value;
    use crate::engine::{Engine, FieldName, Predicate, Query};

    /// The best score of each window of the first segment.
    fn best_scores(engine: &Engine, query: &Query) -> Vec<f64> {
        let mut best = vec![ANY; 3];
        for (doc, score) in query.clone().run(engine) {
            best.get_mut(usize::try_from(doc).unwrap() / WINDOW).into_iter().for_each(|best| *best = best.max(f64::from(score)));
        }
        best
    }

    /// No document scores above the bound of its window, also where a clause has rare matches.
    #[test]
    fn the_bound_of_a_window_is_at_least_every_score_in_it() {
        let mut engine = Engine::new("default", &doc! {"mappings": {"dynamic": true}});
        let body = |id: usize| match (id % 1000, id % 3) {
            (0, _) => "a z",
            (_, 0) => "a a b",
            _ => "a",
        };
        let documents: Vec<_> = (0..3 * WINDOW).map(|id| doc! {"_id": i64::try_from(id).unwrap(), "body": body(id)}).collect();
        engine.merge(vec![engine.analyze(&documents)]);
        let words = ["b", "z", "a"].map(|word| (Occur::Should, Query::term(&FieldName::path("body"), word)));
        let query = Query::Boolean(words.into());
        let Some(Node::Boolean(boolean)) = plan(&engine, &query, 1.0).into_iter().next() else { panic!("a boolean node") };
        assert!((0..3).any(|window| !boolean.rare(window).is_empty()), "some window has rare matches");
        for (window, best) in best_scores(&engine, &query).into_iter().enumerate() {
            assert!(boolean.bound(window) >= best, "window {window}: bound {} below {best}", boolean.bound(window));
        }
    }

    /// Where a document reaches the bound of every clause, the bound of its window is its score,
    /// without a margin: a window whose best document ties the worst of the best hits so far
    /// cannot add a hit, and is not scored.
    #[test]
    fn the_bound_of_a_window_is_the_score_of_a_document_that_reaches_every_clause() {
        let engine = tokens(2);
        let x = Value::Token("x".to_owned());
        let equals = Query::Typed("c".to_owned(), Predicate::Range(Bound::Included(x.clone()), Bound::Included(x)));
        let query = Query::Boolean(vec![(Occur::Must, Query::term(&FieldName::path("t"), "a")), (Occur::Should, equals)]);
        let node = plan(&engine, &query, 1.0).into_iter().next().unwrap();
        let bounds: Vec<f64> = (0..3).map(|window| node.bound(window)).collect();
        assert_eq!(bounds, best_scores(&engine, &query));
    }

    /// 3 windows of documents with `a` in each, `b` in every 100th and `x` at `c` in every 100th
    /// or in every other one.
    fn tokens(x_every: usize) -> Engine {
        let fields = doc! {"t": {"type": "string"}, "c": {"type": "token"}};
        let mut engine = Engine::new("default", &doc! {"mappings": {"fields": fields}});
        let document = |id: usize| {
            let body = if id % 100 == 7 { "a b" } else { "a" };
            let c = if id % x_every == 7 % x_every { "x" } else { "y" };
            doc! {"_id": i64::try_from(id).unwrap(), "t": body, "c": c}
        };
        let documents: Vec<_> = (0..3 * WINDOW).map(document).collect();
        engine.merge(vec![engine.analyze(&documents)]);
        engine
    }

    /// Once the best hits need an optional clause, the cheaper of it and the required term is asked
    /// about every candidate and the other only about those left: a term in every document only
    /// about the documents of a rare value, and a check of a common value, which reads every
    /// document it is asked about, only about the documents of a rare term. The hits stay those
    /// of every match scored.
    #[rstest::rstest]
    #[case::common_term_and_rare_value("a", 100, &TERMS_ASKED, 3 * WINDOW / 100)]
    #[case::rare_term_and_common_value("b", 2, &CHECKS_ASKED, 3 * WINDOW / 100)]
    fn the_cheaper_clause_is_asked_first(
        #[case] word: &str,
        #[case] x_every: usize,
        #[case] asked: &'static std::thread::LocalKey<std::cell::Cell<usize>>,
        #[case] most: usize,
    ) {
        let engine = tokens(x_every);
        let x = Value::Token("x".to_owned());
        let equals = Query::Typed("c".to_owned(), Predicate::Range(Bound::Included(x.clone()), Bound::Included(x)));
        let query = Query::Boolean(vec![(Occur::Must, Query::term(&FieldName::path("t"), word)), (Occur::Should, equals)]);
        let before = asked.with(std::cell::Cell::get);
        let top = query.clone().top(&engine, None, None, 3, 1);
        assert!(asked.with(std::cell::Cell::get) - before <= most, "asked about {}", asked.with(std::cell::Cell::get) - before);
        let mut all = query.run(&engine);
        all.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        assert_eq!(top.hits, all[..3].to_vec());
    }
}
