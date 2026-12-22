//! The nodes of a planned query: each gives the matches and the scores of one window.

use std::sync::Arc;

use super::bm25::Scorer;
use super::field::Term;
use super::phrase::Phrase;
use super::typed::{Checked, Column, Nearest};
use super::window::{EMPTY, FULL, Mask, WINDOW, at, combine, contains, count, insert, is_empty, narrow, slots, window_of};
use super::{Expression, Matches, Occur};

/// No score is below this.
pub const ANY: f64 = f64::NEG_INFINITY;
/// What a bound is multiplied by, so that rounding cannot make a score exceed it.
const ROUNDING: f64 = 1.000_001;
/// Scoring fewer documents than this in a window takes less time than finding out which of them
/// can be left out.
const FEW: usize = 64;
/// The matches of an optional term are collected once when it has fewer than this in a window,
/// and fewer than the second number when there are more than `MANY` clauses.
const RARE: usize = 8;
const RARE_AMONG_MANY: usize = 100;
const MANY: usize = 8;

/// What a node finds in a window.
pub struct Hits {
    /// Every matching document.
    pub docs: Mask,
    /// The documents that have a score in `scores`. The other matching documents score at most
    /// the floor that was asked for.
    pub scored: Mask,
    scores: Vec<f32>,
}

impl Default for Hits {
    fn default() -> Self {
        Self { docs: EMPTY, scored: EMPTY, scores: vec![0.0; WINDOW] }
    }
}

impl Hits {
    pub fn score(&self, slot: usize) -> f32 {
        self.scores.get(slot).copied().unwrap_or_default()
    }

    pub fn set(&mut self, slot: usize, score: f32) {
        if let Some(own) = self.scores.get_mut(slot) {
            *own = score;
        }
    }
}

/// A planned query on one segment.
pub enum Node<'a> {
    Nothing,
    /// Documents that all score the same, with their number if that is known.
    Same(Arc<Vec<u64>>, Option<usize>, f32),
    /// Documents that all score the same, checked one by one among those asked about.
    Check(Checked<'a>, f32),
    /// Documents with their scores, in document order.
    Scored(Matches),
    Terms(Vec<Term<'a>>, Arc<Scorer>),
    Phrase(Phrase<'a>),
    Constant(Box<Node<'a>>, f32),
    Near(Nearest<'a>),
    /// The query inside, the function, and the numbers at the paths it reads.
    Function(Box<Node<'a>>, &'a Expression, Vec<(&'a str, Option<&'a Column>)>, f32),
    Boolean(Box<Boolean<'a>>),
    DisMax(Vec<Node<'a>>, f32),
}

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
    minimum: u32,
    /// Per window, the matches of the optional clauses that have few, in the order of the clauses.
    /// They are collected once, because looking a rare term up in every window takes longer than
    /// reading it. Their places in `clauses` hold `Nothing`.
    rare: Vec<Vec<Rare>>,
    /// What one clause finds, and the sums of the required and of the optional clauses. They
    /// are kept from window to window because filling them takes time.
    found: Hits,
    sums: Vec<(f64, f64)>,
    /// The clauses that are not optional, cheapest first, as `docs` asks them.
    order: Vec<usize>,
}

impl<'a> Node<'a> {
    /// The matching documents in a window that `accept` has.
    pub fn docs(&self, window: usize, accept: &Mask) -> Mask {
        let mut found = EMPTY;
        match self {
            Self::Nothing => {}
            Self::Same(docs, ..) => found = window_of(docs, window),
            Self::Check(checked, _) => {
                slots(accept).filter(|slot| checked.holds(narrow(window * WINDOW + slot))).for_each(|slot| insert(&mut found, slot))
            }
            Self::Scored(matches) => in_window(matches, window).for_each(|(slot, _)| insert(&mut found, slot)),
            Self::Terms(terms, _) => terms.iter().for_each(|term| term.docs(window, accept, &mut found)),
            Self::Phrase(phrase) => phrase.each(window, accept, |slot, _| insert(&mut found, slot)),
            Self::Near(near) => found = near.docs(window),
            Self::Constant(node, _) | Self::Function(node, ..) => found = node.docs(window, accept),
            Self::Boolean(boolean) => found = boolean.docs(window, accept),
            Self::DisMax(nodes, _) => nodes.iter().for_each(|node| combine(&mut found, &node.docs(window, accept), |a, b| a | b)),
        }
        combine(&mut found, accept, |a, b| a & b);
        found
    }

    /// The matches in a window that may score above `floor`, with their scores, as [`Node::hits`]
    /// gives them, but without all the other matches, which are not counted.
    pub fn best(&mut self, window: usize, accept: &Mask, floor: f64, hits: &mut Hits) {
        match self {
            Self::Boolean(boolean) => boolean.best(window, accept, floor, hits),
            _ => self.hits(window, accept, floor, hits),
        }
    }

    /// Fills `hits` with the matching documents in a window that `accept` has, and the score of
    /// each that may score above `floor`.
    pub fn hits(&mut self, window: usize, accept: &Mask, floor: f64, hits: &mut Hits) {
        match self {
            Self::Phrase(phrase) => {
                hits.docs = EMPTY;
                phrase.each(window, accept, |slot, score| {
                    insert(&mut hits.docs, slot);
                    hits.set(slot, score);
                });
            }
            Self::Boolean(boolean) => return boolean.hits(window, accept, floor, hits),
            // The scores of the query inside are replaced by the values of the function.
            Self::Function(node, ..) => node.hits(window, accept, ANY, hits),
            _ => hits.docs = self.docs(window, accept),
        }
        hits.scored = hits.docs;
        match self {
            Self::Nothing | Self::Phrase(_) | Self::Boolean(_) => {}
            // Only the matching documents are read, and in a clause of a boolean query they are few.
            Self::Same(_, _, score) | Self::Check(_, score) | Self::Constant(_, score) => {
                let docs = hits.docs;
                slots(&docs).for_each(|slot| hits.set(slot, *score));
            }
            Self::Scored(matches) => in_window(matches, window).for_each(|(slot, score)| hits.set(slot, score)),
            Self::Terms(terms, scorer) => match terms.as_slice() {
                [term] => {
                    hits.scored = EMPTY;
                    let (docs, norms) = (hits.docs, term.norms(window));
                    term.each(window, &docs, least_freq(*term, scorer, window, floor), |slot, posting| {
                        let score = scorer.score(float(term.freq(posting)), norm(&norms, slot));
                        if f64::from(score) > floor {
                            insert(&mut hits.scored, slot);
                            hits.set(slot, score);
                        }
                    });
                }
                _ => {
                    // The terms count as one term with the sum of their frequencies.
                    slots(&hits.docs.clone()).for_each(|slot| hits.set(slot, 0.0));
                    for term in terms.iter() {
                        term.each(window, accept, 0, |slot, posting| hits.set(slot, hits.score(slot) + float(term.freq(posting))));
                    }
                    let norms = terms.first().map(|term| term.norms(window)).unwrap_or_default();
                    slots(&hits.docs.clone()).for_each(|slot| hits.set(slot, scorer.score(hits.score(slot), norm(&norms, slot))));
                }
            },
            Self::Near(near) => {
                let docs = std::mem::replace(&mut hits.scored, EMPTY);
                near.each(window, floor, |slot, score| {
                    insert(&mut hits.scored, slot);
                    hits.set(slot, score);
                });
                combine(&mut hits.scored, &docs, |a, b| a & b);
            }
            Self::Function(_, expression, columns, boost) => {
                let number =
                    |path: &str, doc| columns.iter().find(|(own, _)| *own == path).and_then(|(_, column)| column.as_ref()?.number(doc));
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::as_conversions,
                    reason = "the value is computed in double and narrows to float, as in Lucene"
                )]
                for slot in slots(&hits.docs.clone()) {
                    let doc = narrow(window * WINDOW + slot);
                    let value = expression.value(f64::from(hits.score(slot)), &|path: &str| number(path, doc));
                    hits.set(slot, if value >= 0.0 { (value * f64::from(*boost)) as f32 } else { 0.0 });
                }
            }
            Self::DisMax(nodes, tie_breaker) => {
                let (mut scores, mut found) = (vec![(0.0_f32, 0.0_f64); WINDOW], Hits::default());
                for node in nodes {
                    node.hits(window, accept, ANY, &mut found);
                    for slot in slots(&found.docs) {
                        let score = found.score(slot);
                        if let Some((best, others)) = scores.get_mut(slot) {
                            *others += f64::from(score.min(*best));
                            *best = score.max(*best);
                        }
                    }
                }
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::as_conversions,
                    reason = "Lucene adds the other scores in double and narrows to float"
                )]
                for (slot, (best, others)) in scores.into_iter().enumerate() {
                    hits.set(slot, (f64::from(best) + others * f64::from(*tie_breaker)) as f32);
                }
            }
        }
    }

    /// No document in the window scores higher than this.
    pub fn bound(&self, window: usize) -> f64 {
        match self {
            Self::Nothing => ANY,
            Self::Same(_, _, score) | Self::Check(_, score) | Self::Constant(_, score) => f64::from(*score),
            Self::Scored(matches) => in_window(matches, window).map(|(_, score)| f64::from(score)).fold(ANY, f64::max),
            Self::Terms(terms, scorer) => match terms.as_slice() {
                [term] => term_bound(*term, scorer, window),
                _ => f64::from(scorer.weight),
            },
            Self::Phrase(phrase) => f64::from(phrase.scorer.weight),
            Self::Near(near) => f64::from(near.boost),
            Self::Function(..) => f64::INFINITY,
            Self::Boolean(boolean) => boolean.bound(window) * ROUNDING,
            Self::DisMax(nodes, tie_breaker) => {
                let bounds = nodes.iter().map(|node| node.bound(window).max(0.0));
                let (best, others) = bounds.fold((0.0, 0.0), |(best, others), bound| (bound.max(best), others + bound.min(best)));
                (best + others * f64::from(*tie_breaker)) * ROUNDING
            }
        }
    }

    /// The matching documents, if their number is known without looking for them.
    pub fn count(&self) -> Option<usize> {
        match self {
            Self::Nothing => Some(0),
            Self::Same(_, count, _) => *count,
            Self::Check(..) => None,
            Self::Scored(matches) => Some(matches.len()),
            Self::Near(near) => near.count(),
            Self::Terms(terms, _) => match terms.as_slice() {
                [term] => Some(term.doc_freq()),
                _ => None,
            },
            Self::Constant(node, _) | Self::Function(node, ..) => node.count(),
            Self::Boolean(boolean) => {
                let mut restricting = boolean.clauses.iter().filter(|(occur, _)| *occur != Occur::Should);
                match (restricting.next(), restricting.next(), boolean.minimum) {
                    (Some((Occur::Must | Occur::Filter, node)), None, 0) => node.count(),
                    _ => None,
                }
            }
            Self::Phrase(_) | Self::DisMax(..) => None,
        }
    }

    /// How many documents a conjunction led by this node visits, as Lucene's `cost` estimates it.
    pub fn lead_cost(&self) -> usize {
        match self {
            Self::Same(docs, known, _) => known.unwrap_or_else(|| count(docs)),
            node => node.count().unwrap_or_else(|| node.cost()),
        }
    }

    /// Roughly how much work finding the documents is, to do the cheap clauses first.
    fn cost(&self) -> usize {
        match self {
            Self::Nothing | Self::Same(..) | Self::Near(_) => 0,
            Self::Check(checked, _) => checked.cost(),
            Self::Scored(matches) => matches.len(),
            Self::Terms(terms, _) => terms.iter().map(|term| term.doc_freq()).sum(),
            Self::Phrase(phrase) => phrase.cost(),
            Self::Constant(node, _) | Self::Function(node, ..) => node.cost(),
            Self::Boolean(boolean) => boolean.clauses.iter().map(|(_, node)| node.cost()).sum(),
            Self::DisMax(nodes, _) => nodes.iter().map(Node::cost).sum(),
        }
    }

    /// Every match in a segment of `docs` documents, embedded and deleted documents too.
    pub fn all(mut self, docs: usize) -> Matches {
        let (mut matches, mut found) = (Matches::new(), Hits::default());
        for window in (0..docs.div_ceil(WINDOW)).take_while(|_| !crate::stop::requested()) {
            self.hits(window, &FULL, ANY, &mut found);
            matches.extend(slots(&found.docs).map(|slot| (narrow(window * WINDOW + slot), found.score(slot))));
        }
        matches
    }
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

    fn docs(&self, window: usize, accept: &Mask) -> Mask {
        let mut docs = *accept;
        let clauses = || self.order.iter().filter_map(|clause| self.clauses.get(*clause));
        for (occur, node) in clauses() {
            let found = node.docs(window, &docs);
            docs = found_or_not(*occur, &docs, &found);
            if is_empty(&docs) {
                return docs;
            }
        }
        let optional = || self.clauses.iter().filter(|(occur, _)| *occur == Occur::Should).map(|(_, node)| node.docs(window, &docs));
        let required = clauses().any(|(occur, _)| *occur != Occur::MustNot);
        match self.minimum.max(u32::from(!required)) {
            0 => docs,
            1 => {
                let mut any = EMPTY;
                self.rare(window).iter().for_each(|rare| insert(&mut any, rare.slot));
                combine(&mut any, &docs, |a, b| a & b);
                optional().for_each(|found| combine(&mut any, &found, |a, b| a | b));
                any
            }
            minimum => {
                let mut counts = vec![0_u32; WINDOW];
                for rare in self.rare(window).iter().filter(|rare| contains(&docs, rare.slot)) {
                    counts.get_mut(rare.slot).into_iter().for_each(|count| *count += 1);
                }
                for found in optional() {
                    slots(&found).filter_map(|slot| counts.get_mut(slot).map(|count| *count += 1)).for_each(drop);
                }
                let mut enough = EMPTY;
                counts.iter().enumerate().filter(|(_, count)| **count >= minimum).for_each(|(slot, _)| insert(&mut enough, slot));
                enough
            }
        }
    }

    /// The sum of [`Boolean::bounds`], added in the same order.
    fn bound(&self, window: usize) -> f64 {
        let bound = |(clause, (occur, node)): (usize, &(Occur, Node<'_>))| {
            let own = if matches!(occur, Occur::Must | Occur::Should) { node.bound(window).max(0.0) } else { 0.0 };
            self.rare_of(window, clause).iter().fold(own, |bound, rare| bound.max(f64::from(rare.score)))
        };
        self.clauses.iter().enumerate().map(bound).sum()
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

    /// The documents among `docs` that may score above `floor`. A document that does, has in
    /// every clause it matches more than the floor without the most the other clauses can add.
    fn candidates(&self, window: usize, docs: &Mask, floor: f64) -> Mask {
        if floor == ANY || count(docs) < FEW {
            return *docs;
        }
        let bounds = self.bounds(window);
        let total = bounds.iter().sum::<f64>() * ROUNDING;
        let mut candidates = *docs;
        let mut without_optional = 0.0;
        let mut optional = Vec::new();
        for (clause, ((occur, node), bound)) in self.clauses.iter().zip(&bounds).enumerate() {
            match occur {
                Occur::Must => {
                    candidates = node.above(window, &candidates, floor - (total - bound));
                    without_optional += bound;
                }
                Occur::Should => optional.push((clause, node, bound)),
                Occur::Filter | Occur::MustNot => {}
            }
        }
        if without_optional * ROUNDING > floor {
            return candidates;
        }
        // The optional clauses with the lowest bounds do not reach the floor together, so a
        // candidate matches one of the others too.
        optional.sort_by(|a, b| a.2.total_cmp(b.2));
        let mut reach = without_optional;
        let needed = optional.iter().skip_while(|(.., bound)| {
            reach += *bound;
            reach * ROUNDING <= floor
        });
        let mut any = EMPTY;
        for (clause, node, bound) in needed {
            let least = floor - (total - *bound);
            let rare = self.rare_of(window, *clause).iter().filter(|rare| f64::from(rare.score) > least);
            rare.filter(|rare| contains(&candidates, rare.slot)).for_each(|rare| insert(&mut any, rare.slot));
            combine(&mut any, &node.above(window, &candidates, least), |a, b| a | b);
        }
        any
    }

    /// Required clauses are summed in double, optional clauses are summed in double, and the two
    /// sums are added as floats.
    fn hits(&mut self, window: usize, accept: &Mask, floor: f64, hits: &mut Hits) {
        hits.docs = self.docs(window, accept);
        hits.scored = self.candidates(window, &hits.docs, floor);
        self.score(window, hits);
    }

    /// The same scores, of only the matches that may score above `floor`: the candidates are
    /// found first, and only they are matched against every clause.
    fn best(&mut self, window: usize, accept: &Mask, floor: f64, hits: &mut Hits) {
        let candidates = self.candidates(window, accept, floor);
        hits.docs = self.docs(window, &candidates);
        hits.scored = hits.docs;
        self.score(window, hits);
    }

    /// Scores the documents of `hits.scored`.
    fn score(&mut self, window: usize, hits: &mut Hits) {
        if is_empty(&hits.scored) {
            return;
        }
        self.sums.resize(WINDOW, (0.0, 0.0));
        let mut rare = self.rare.get(window).map_or(&[][..], Vec::as_slice).iter().peekable();
        for (clause, (occur, node)) in self.clauses.iter_mut().enumerate() {
            while let Some(rare) = rare.next_if(|rare| rare.clause == clause) {
                if let Some((_, optional)) = self.sums.get_mut(rare.slot).filter(|_| contains(&hits.scored, rare.slot)) {
                    *optional += f64::from(rare.score);
                }
            }
            if matches!(occur, Occur::Must | Occur::Should) && !matches!(node, Node::Nothing) {
                node.hits(window, &hits.scored, ANY, &mut self.found);
                for slot in slots(&self.found.docs) {
                    if let Some((required, optional)) = self.sums.get_mut(slot) {
                        *(if *occur == Occur::Must { required } else { optional }) += f64::from(self.found.score(slot));
                    }
                }
            }
        }
        #[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "the double sums narrow to float, as in Lucene")]
        for slot in slots(&hits.scored.clone()) {
            let (required, optional) = self.sums.get_mut(slot).map(std::mem::take).unwrap_or_default();
            hits.set(slot, required as f32 + optional as f32);
        }
    }
}

impl Node<'_> {
    /// The matching documents among `accept` that may score above `floor`.
    fn above(&self, window: usize, accept: &Mask, floor: f64) -> Mask {
        let Self::Terms(terms, scorer) = self else {
            return self.docs(window, accept);
        };
        let [term] = terms.as_slice() else {
            return self.docs(window, accept);
        };
        if floor <= 0.0 {
            return self.docs(window, accept);
        }
        let (mut found, norms) = (EMPTY, term.norms(window));
        term.each(window, accept, least_freq(*term, scorer, window, floor), |slot, posting| {
            if f64::from(scorer.score(float(term.freq(posting)), norm(&norms, slot))) > floor {
                insert(&mut found, slot);
            }
        });
        found
    }
}

fn found_or_not(occur: Occur, docs: &Mask, found: &Mask) -> Mask {
    let mut kept = *docs;
    combine(&mut kept, found, |docs, found| if occur == Occur::MustNot { docs & !found } else { docs & found });
    kept
}

fn in_window(matches: &Matches, window: usize) -> impl Iterator<Item = (usize, f32)> {
    let from = matches.partition_point(|(doc, _)| at(*doc) / WINDOW < window);
    let own = matches.get(from..).unwrap_or_default().iter().take_while(move |(doc, _)| at(*doc) / WINDOW == window);
    own.map(|(doc, score)| (at(*doc) % WINDOW, *score))
}

#[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "Lucene sums term frequencies as floats")]
pub fn float(freq: u32) -> f32 {
    freq as f32
}

pub fn norm(norms: &[u8], slot: usize) -> u8 {
    norms.get(slot).copied().unwrap_or_default()
}

/// A frequency as `Term::peaks` has it: the highest one stands for every frequency from there on.
fn peak_freq(freq: u8) -> f32 {
    if freq == u8::MAX { f32::INFINITY } else { f32::from(freq) }
}

fn term_bound(term: Term<'_>, scorer: &Scorer, window: usize) -> f64 {
    let mut best = f32::NEG_INFINITY;
    match term.peaks(window) {
        Some(peaks) => peaks.iter().for_each(|(freq, norm)| best = best.max(scorer.score(peak_freq(*freq), *norm))),
        None => {
            let norms = term.norms(window);
            term.each(window, &FULL, 0, |slot, posting| best = best.max(scorer.score(float(term.freq(posting)), norm(&norms, slot))));
        }
    }
    f64::from(best)
}

/// The least frequency with which a document of the window can score above `floor`.
fn least_freq(term: Term<'_>, scorer: &Scorer, window: usize, floor: f64) -> u8 {
    let Some((_, shortest)) = term.peaks(window).filter(|_| floor > 0.0).and_then(<[_]>::last) else {
        return 0;
    };
    (0..u8::MAX).find(|freq| f64::from(scorer.score(f32::from(*freq), *shortest)) > floor).unwrap_or(u8::MAX)
}
