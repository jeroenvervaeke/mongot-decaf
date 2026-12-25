//! The links of the rows of a graph.

use std::sync::atomic::{AtomicU32, Ordering};

use serde::{Deserialize, Serialize};

use super::nearest::{Near, Row, index};
use crate::engine::vector::blocks::BLOCK;

/// The links of `BLOCK` rows. A list of links is its length and as many rows.
#[derive(Debug, Serialize, Deserialize)]
pub struct Block {
    pub bottom: Vec<AtomicU32>,
    /// The lists of the layers above the bottom one, and where those of each row start.
    upper: Vec<AtomicU32>,
    starts: Vec<u32>,
}

impl Block {
    /// The lists of the rows from `first` on, without links. A row's layers follow from its number.
    pub fn new(first: usize, links: usize) -> Self {
        let empty = |len: usize| (0..len).map(|_| AtomicU32::new(0)).collect();
        let mut starts = vec![0];
        for row in first..first + BLOCK {
            let start = starts.last().copied().unwrap_or_default() + top_layer(row, links) * (links + 1);
            starts.push(start);
        }
        let upper = empty(starts.last().copied().unwrap_or_default());
        Self {
            bottom: empty(BLOCK * bottom_width(links)),
            upper,
            starts: starts.into_iter().filter_map(|start| u32::try_from(start).ok()).collect(),
        }
    }

    /// A copy of the links, without those to rows from `below` on, which the copy does not have.
    /// Nothing may change the links meanwhile.
    pub fn copied(&self, links: usize, below: usize) -> Self {
        let kept = |list: &[AtomicU32], bridge: bool| {
            let mut kept: Vec<Row> = read(list).filter(|row| index(*row) < below).collect();
            let width = list.len() - 1 - usize::from(bridge);
            // Without the selection, which is not saved.
            let len = u32::try_from(kept.len()).unwrap_or_default();
            kept.resize(width, 0);
            // A bridge is a row plus one, or 0 for none.
            let bridge =
                bridge.then(|| list.last().map(|bridge| bridge.load(Ordering::Relaxed)).filter(|row| index(*row) <= below).unwrap_or(0));
            std::iter::once(len).chain(kept).chain(bridge).map(AtomicU32::new).collect::<Vec<_>>()
        };
        let bottom = self.bottom.chunks(bottom_width(links)).flat_map(|list| kept(list, true)).collect();
        let upper = self.upper.chunks(links + 1).flat_map(|list| kept(list, false)).collect();
        Self { bottom, upper, starts: self.starts.clone() }
    }

    pub fn upper_of(&self, row: usize) -> &[AtomicU32] {
        match (self.starts.get(row), self.starts.get(row + 1)) {
            (Some(start), Some(end)) => self.upper.get(index(*start)..index(*end)).unwrap_or_default(),
            _ => &[],
        }
    }
}

/// A list on the bottom layer: its length, twice `links` rows, and the bridge of `Graph::connect`:
/// a row plus one, or 0.
pub fn bottom_width(links: usize) -> usize {
    2 * links + 2
}

/// The first word of a list has its length in the low 16 bits. Above them are the counts of a
/// [`Selection`], 8 bits each, in memory only: a copy leaves them out, so a saved list is as
/// before.
const LENGTH_BITS: u32 = 16;
const COUNT_BITS: u32 = 8;
const COUNT_MASK: u32 = (1 << COUNT_BITS) - 1;

/// What [`diverse`] made of the first links of a list: they are the `chosen` ones, nearest first,
/// then until `checked` the others it kept, nearest first. Links after those were added later.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Selection {
    pub chosen: usize,
    pub checked: usize,
}

impl Selection {
    /// What the selection knows of the link at `at`: whether it was chosen.
    pub fn of(self, at: usize) -> Option<bool> {
        (at < self.checked).then_some(at < self.chosen)
    }
}

/// The links in a list. A list that changes meanwhile gives some old and some new links.
#[inline]
pub fn read(list: &[AtomicU32]) -> impl Iterator<Item = Row> {
    let len = list.first().map_or(0, |len| index(len.load(Ordering::Acquire) & ((1 << LENGTH_BITS) - 1)));
    list.iter().skip(1).take(len).map(|link| link.load(Ordering::Relaxed))
}

pub fn selection(list: &[AtomicU32]) -> Selection {
    let head = list.first().map_or(0, |len| len.load(Ordering::Acquire));
    let count = |shift: u32| index(head >> shift & COUNT_MASK);
    Selection { chosen: count(LENGTH_BITS), checked: count(LENGTH_BITS + COUNT_BITS) }
}

pub fn write(list: &[AtomicU32], links: &[Row], selection: Selection) {
    list.iter().skip(1).zip(links).for_each(|(slot, link)| slot.store(*link, Ordering::Relaxed));
    list.first().into_iter().for_each(|len| len.store(head(links.len(), selection), Ordering::Release));
}

/// The first word of a list. A selection whose counts do not fit is left out.
fn head(len: usize, selection: Selection) -> u32 {
    let count = |count: usize| u32::try_from(count).ok().filter(|count| *count <= COUNT_MASK);
    let counts = match (count(selection.chosen), count(selection.checked.min(len))) {
        (Some(chosen), Some(checked)) => chosen << LENGTH_BITS | checked << (LENGTH_BITS + COUNT_BITS),
        _ => 0,
    };
    u32::try_from(len).unwrap_or_default() | counts
}

/// The neighbour selection heuristic: of the candidates, nearest first, those that are nearer to
/// the base than to any neighbour chosen before them; then, while there is room, the nearest of
/// the others, so that a row keeps as many links as Lucene leaves it.
pub fn diverse(candidates: &[Near], limit: usize, near: &impl Fn(Row, Row) -> f32) -> Vec<Near> {
    diverse_again(candidates, &[], limit, near).0
}

/// What [`diverse`] chooses, with the number of chosen ones first in what it gives. `known` has
/// for some candidates whether a former choice among them chose them: in the same order and
/// with the same distances, with or without other candidates in between. A candidate it chose
/// is chosen again unless one that it did not choose comes before and is too near. One it did
/// not choose stays so until one that it chose is not chosen any more.
pub fn diverse_again(candidates: &[Near], known: &[Option<bool>], limit: usize, near: &impl Fn(Row, Row) -> f32) -> (Vec<Near>, usize) {
    let (mut chosen, mut others): (Vec<Near>, Vec<Near>) = (Vec::with_capacity(limit), Vec::new());
    let (mut newly_chosen, mut is_changed) = (Vec::new(), false);
    for (at, candidate) in candidates.iter().enumerate() {
        if chosen.len() == limit {
            break;
        }
        let is_diverse = |kept: &[Near]| kept.iter().all(|kept| near(candidate.1, kept.1) < candidate.0);
        let was_chosen = known.get(at).copied().flatten();
        let is_chosen = match was_chosen {
            Some(true) => is_diverse(&newly_chosen),
            Some(false) if !is_changed => false,
            _ => is_diverse(&chosen),
        };
        is_changed |= was_chosen == Some(true) && !is_chosen;
        if is_chosen {
            if was_chosen != Some(true) {
                newly_chosen.push(*candidate);
            }
            chosen.push(*candidate);
        } else {
            others.push(*candidate);
        }
    }
    let (count, room) = (chosen.len(), limit - chosen.len());
    chosen.extend(others.into_iter().take(room));
    (chosen, count)
}

/// The layer a row reaches: geometric in the row's hash, so that a layer has one in `links` of
/// the rows of the layer below.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::as_conversions,
    reason = "a small non-negative logarithm"
)]
fn top_layer(row: usize, links: usize) -> usize {
    let uniform = (mix(row as u64) >> 11) as f64 / (1_u64 << 53) as f64;
    (-(uniform.max(f64::MIN_POSITIVE)).ln() / (links.max(2) as f64).ln()) as usize
}

/// A hash of a number (splitmix64).
pub fn mix(number: u64) -> u64 {
    let mut hash = number.wrapping_add(0x9E37_79B9_7F4A_7C15);
    hash = (hash ^ (hash >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    hash = (hash ^ (hash >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    hash ^ (hash >> 31)
}
