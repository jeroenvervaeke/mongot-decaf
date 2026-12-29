//! Phrase matching and its frequency, as Lucene's `ExactPhraseMatcher` and
//! `SloppyPhraseMatcher` compute it.

use std::sync::Arc;

use rayon::prelude::*;

use super::Matches;
use super::bm25::Scorer;
use super::field::{Field, Term};
use super::node::{float, norm};
use super::positions::Positions;
use super::sloppy::{Repeats, Room};
use super::window::{EMPTY, FULL, Mask, WINDOW, at, combine, is_empty, narrow, slots};

/// The documents of a segment where terms occur at their relative positions, within `slop`
/// moves. A position that accepts several terms takes the occurrences of any of them.
pub struct Phrase<'a> {
    /// The offset of each position, and the terms it accepts.
    positions: Vec<(i64, Vec<Term<'a>>)>,
    slop: i64,
    repeats: Repeats,
    pub scorer: Arc<Scorer>,
}

impl<'a> Phrase<'a> {
    /// `None` when the segment has no term for one of the positions.
    pub fn new(field: &'a Field, positions: &[(u32, Vec<String>)], slop: u32, scorer: Arc<Scorer>) -> Option<Self> {
        let found = |(offset, terms): &(u32, Vec<String>)| {
            let terms: Vec<Term<'a>> = terms.iter().filter_map(|term| field.find(term)).collect();
            (!terms.is_empty()).then_some((i64::from(*offset), terms))
        };
        let found: Vec<_> = positions.iter().map(found).collect::<Option<_>>()?;
        let repeats = if slop > 0 { Repeats::of(positions) } else { Repeats::default() };
        (!found.is_empty()).then_some(Self { positions: found, slop: i64::from(slop), repeats, scorer })
    }

    pub fn cost(&self) -> usize {
        let rarest = self.positions.iter().map(|(_, terms)| terms.iter().map(|term| term.doc_freq()).sum::<usize>()).min();
        rarest.unwrap_or_default().saturating_mul(4)
    }

    /// Every match in a segment of `docs` documents, looked for on several threads.
    pub fn all(&self, docs: usize) -> Matches {
        let found = (0..docs.div_ceil(WINDOW)).into_par_iter().map(|window| {
            let mut matches = Matches::new();
            self.each(window, &FULL, |slot, score| matches.push((narrow(window * WINDOW + slot), score)));
            matches
        });
        found.collect::<Vec<_>>().concat()
    }

    /// Visits the documents in a window that `accept` has and that match, with their scores.
    pub fn each(&self, window: usize, accept: &Mask, mut visit: impl FnMut(usize, f32)) {
        let mut docs = *accept;
        for (_, terms) in &self.positions {
            let mut any = EMPTY;
            terms.iter().for_each(|term| term.docs(window, &docs, &mut any));
            combine(&mut docs, &any, |a, b| a & b);
            // Most windows have none of a rare term, and need nothing more.
            if is_empty(&docs) {
                return;
            }
        }
        let norms = self.positions.iter().flat_map(|(_, terms)| terms).map(|term| term.norms(window)).next().unwrap_or_default();
        // Per term: the offset it is expected at, where it is among the documents, and a reader
        // of its positions there.
        let mut terms: Vec<_> = Vec::new();
        for (index, (offset, accepted)) in self.positions.iter().enumerate() {
            for term in accepted {
                let mut postings = Vec::new();
                term.each(window, &docs, 0, |slot, posting| postings.push((slot, posting)));
                terms.push((index, *offset, postings.into_iter().peekable(), Positions::new(*term)));
            }
        }
        let exact = self.slop == 0 && terms.len() == self.positions.len();
        // For an exact phrase: per position of its last term, up to which term the phrase is
        // there in the current document, as a stamp that no other document uses.
        let mut reached: Vec<u32> = Vec::new();
        let mut stamp = 0;
        let last = self.positions.iter().map(|(offset, _)| *offset).max().unwrap_or_default();
        let mut lists: Vec<(i64, Vec<i64>)> = self.positions.iter().map(|(offset, _)| (*offset, Vec::new())).collect();
        let mut room = Room::default();
        for slot in slots(&docs) {
            let mut own = terms.iter_mut().filter_map(|(index, offset, postings, positions)| {
                postings.next_if(|(own, _)| *own == slot).map(|(_, posting)| (*index, *offset, posting, positions))
            });
            let freq = if exact {
                // `ExactPhraseMatcher`: the number of positions that all terms have.
                let mut common = 0_u32;
                for (index, offset, posting, positions) in own {
                    let shift = usize::try_from(last - offset).unwrap_or_default();
                    if index == 0 {
                        positions.read(posting, |position| {
                            let position = at(position) + shift;
                            if position >= reached.len() {
                                reached.resize(position + 1, 0);
                            }
                            reached.get_mut(position).into_iter().for_each(|reached| *reached = stamp + 1);
                        });
                        common = 1;
                        continue;
                    }
                    if std::mem::take(&mut common) == 0 {
                        continue;
                    }
                    let wanted = stamp + narrow(index);
                    positions.read(posting, |position| {
                        if let Some(reached) = reached.get_mut(at(position) + shift) {
                            let next = u32::from(*reached == wanted);
                            *reached += next;
                            common += next;
                        }
                    });
                }
                stamp += narrow(self.positions.len());
                float(common)
            } else {
                lists.iter_mut().for_each(|(_, list)| list.clear());
                for (index, offset, posting, positions) in own.by_ref() {
                    if let Some((_, list)) = lists.get_mut(index) {
                        positions.read(posting, |position| list.push(i64::from(position) - offset));
                    }
                }
                lists.iter_mut().for_each(|(_, list)| list.sort_unstable());
                room.freq(&lists, &self.repeats, self.slop)
            };
            if freq > 0.0 {
                visit(slot, self.scorer.score(freq, norm(&norms, slot)));
            }
        }
    }
}
