//! The nodes of a planned query: each gives the matches and the scores of one window.

mod boolean;
mod sum;

use std::sync::Arc;

use super::bm25::Scorer;
use super::field::Term;
use super::phrase::Phrase;
use super::typed::{Checked, Column, Nearest};
use super::window::{EMPTY, FULL, Mask, WINDOW, at, combine, combine_window, count, insert, narrow, retain, slots};
use super::{Expression, Matches, Occur};
pub use boolean::Boolean;
pub use sum::Sums;

#[cfg(test)]
thread_local! {
    /// How many documents single terms, and checks, on this thread were asked about to find those
    /// that may score above a floor.
    pub static TERMS_ASKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub static CHECKS_ASKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// No score is below this.
pub const ANY: f64 = f64::NEG_INFINITY;
/// What a bound is multiplied by, so that rounding cannot make a score exceed it.
const ROUNDING: f64 = 1.000_001;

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

    /// Gives every document of `docs` the same score.
    fn score_docs(&mut self, score: f32) {
        let Self { docs, scores, .. } = self;
        for slot in slots(docs) {
            scores.get_mut(slot).into_iter().for_each(|own| *own = score);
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
    /// The sums of a disjunction, whose number of matches is not known without looking for them.
    Summed(Sums),
    Terms(Vec<Term<'a>>, Arc<Scorer>),
    Phrase(Phrase<'a>),
    Constant(Box<Node<'a>>, f32),
    Near(Nearest<'a>),
    /// The query inside, the function, and the numbers at the paths it reads.
    Function(Box<Node<'a>>, &'a Expression, Vec<(&'a str, Option<&'a Column>)>, f32),
    Boolean(Box<Boolean<'a>>),
    DisMax(Vec<Node<'a>>, f32),
}

impl<'a> Node<'a> {
    /// The matching documents in a window that `accept` has.
    pub fn docs(&self, window: usize, accept: &Mask) -> Mask {
        let mut found = *accept;
        self.keep(window, &mut found);
        found
    }

    /// Keeps of `docs` the matching documents in a window. A mask is 512 bytes, so it is changed
    /// in place rather than copied from clause to clause.
    pub fn keep(&self, window: usize, docs: &mut Mask) {
        let accept = |found: &Mask, docs: &mut Mask| combine(docs, found, |a, b| a & b);
        match self {
            Self::Nothing => *docs = EMPTY,
            Self::Same(bits, ..) => combine_window(docs, bits, window, |a, b| a & b),
            Self::Check(checked, _) => retain(docs, |slot| checked.holds(narrow(window * WINDOW + slot))),
            Self::Summed(sums) => sums.keep(window, docs),
            Self::Scored(matches) => {
                let mut found = EMPTY;
                in_window(matches, window).for_each(|(slot, _)| insert(&mut found, slot));
                accept(&found, docs);
            }
            Self::Terms(terms, _) => {
                let mut found = EMPTY;
                terms.iter().for_each(|term| term.docs(window, docs, &mut found));
                *docs = found;
            }
            Self::Phrase(phrase) => {
                let mut found = EMPTY;
                phrase.each(window, docs, |slot, _| insert(&mut found, slot));
                accept(&found, docs);
            }
            Self::Near(near) => accept(&near.docs(window), docs),
            Self::Constant(node, _) | Self::Function(node, ..) => node.keep(window, docs),
            Self::Boolean(boolean) => boolean.keep(window, docs),
            Self::DisMax(nodes, _) => {
                let mut found = EMPTY;
                nodes.iter().for_each(|node| combine(&mut found, &node.docs(window, docs), |a, b| a | b));
                *docs = found;
            }
        }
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
            _ => {
                hits.docs = *accept;
                self.keep(window, &mut hits.docs);
            }
        }
        hits.scored = hits.docs;
        match self {
            Self::Nothing | Self::Phrase(_) | Self::Boolean(_) => {}
            // Only the matching documents are read, and in a clause of a boolean query they are few.
            Self::Same(_, _, score) | Self::Check(_, score) | Self::Constant(_, score) => hits.score_docs(*score),
            Self::Scored(matches) => in_window(matches, window).for_each(|(slot, score)| hits.set(slot, score)),
            Self::Summed(sums) => sums.score(window, hits),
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

    /// Visits the matching documents in a window that `accept` has, each with its score, as
    /// [`Node::hits`] gives them. The nodes that score each document on its own visit them
    /// without filling `found`, which takes longer than scoring the few documents asked about.
    pub fn each_score(&mut self, window: usize, accept: &Mask, found: &mut Hits, mut visit: impl FnMut(usize, f32)) {
        match self {
            Self::Same(bits, _, score) => {
                let mut docs = *accept;
                combine_window(&mut docs, bits, window, |a, b| a & b);
                slots(&docs).for_each(|slot| visit(slot, *score));
            }
            Self::Check(checked, score) => {
                slots(accept).filter(|slot| checked.holds(narrow(window * WINDOW + slot))).for_each(|slot| visit(slot, *score));
            }
            Self::Terms(terms, scorer) if terms.len() == 1 => {
                for term in terms.iter() {
                    let norms = term.norms(window);
                    term.each(window, accept, 0, |slot, posting| visit(slot, scorer.score(float(term.freq(posting)), norm(&norms, slot))));
                }
            }
            node => {
                node.hits(window, accept, ANY, found);
                slots(&found.docs).for_each(|slot| visit(slot, found.score(slot)));
            }
        }
    }

    /// No document in the window scores higher than this.
    pub fn bound(&self, window: usize) -> f64 {
        match self {
            Self::Nothing => ANY,
            Self::Same(_, _, score) | Self::Check(_, score) | Self::Constant(_, score) => f64::from(*score),
            Self::Scored(matches) => in_window(matches, window).map(|(_, score)| f64::from(score)).fold(ANY, f64::max),
            Self::Summed(sums) => sums.bound(window),
            Self::Terms(terms, scorer) => match terms.as_slice() {
                [term] => term_bound(*term, scorer, window),
                _ => f64::from(scorer.weight),
            },
            Self::Phrase(phrase) => f64::from(phrase.scorer.weight),
            Self::Near(near) => f64::from(near.boost),
            Self::Function(..) => f64::INFINITY,
            Self::Boolean(boolean) => boolean.bound(window),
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
            Self::Check(..) | Self::Summed(_) => None,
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
            Self::Summed(sums) => sums.matches(),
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

impl Node<'_> {
    /// Keeps of `docs` the matching documents that may score above `floor`.
    fn keep_above(&self, window: usize, docs: &mut Mask, floor: f64) {
        #[cfg(test)]
        match self {
            Self::Terms(..) => TERMS_ASKED.with(|asked| asked.set(asked.get() + count(docs))),
            Self::Check(..) => CHECKS_ASKED.with(|asked| asked.set(asked.get() + count(docs))),
            _ => {}
        }
        let Self::Terms(terms, scorer) = self else {
            return self.keep(window, docs);
        };
        let [term] = terms.as_slice() else {
            return self.keep(window, docs);
        };
        if floor <= 0.0 {
            return self.keep(window, docs);
        }
        let (mut found, norms) = (EMPTY, term.norms(window));
        term.each(window, docs, least_freq(*term, scorer, window, floor), |slot, posting| {
            if f64::from(scorer.score(float(term.freq(posting)), norm(&norms, slot))) > floor {
                insert(&mut found, slot);
            }
        });
        *docs = found;
    }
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
