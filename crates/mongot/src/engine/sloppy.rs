//! How often a phrase is in a text with words moved (`SloppyPhraseMatcher`).

use std::collections::BTreeSet;

use super::node::float;
use super::queue::Queue;
use super::window::narrow;

/// The positions of a phrase that can be the same word of a text, in groups.
#[derive(Debug, Default)]
pub struct Repeats {
    groups: Vec<Vec<usize>>,
    /// Whether any of them accepts several terms.
    several: bool,
}

impl Repeats {
    pub fn of(positions: &[(u32, Vec<String>)]) -> Self {
        let mut repeats = Self::default();
        for (index, (_, terms)) in positions.iter().enumerate() {
            let shares = |other: &usize| {
                let others = positions.get(*other).filter(|_| *other != index).map_or(&[][..], |(_, others)| others);
                terms.iter().any(|term| others.contains(term))
            };
            // To Lucene a term that one position accepts twice repeats too.
            repeats.several |= terms.iter().enumerate().any(|(at, term)| terms.iter().take(at).any(|other| other == term));
            if !(0..positions.len()).any(|other| shares(&other)) {
                continue;
            }
            repeats.several |= terms.len() > 1;
            let (joined, rest): (Vec<_>, Vec<_>) = repeats.groups.into_iter().partition(|group: &Vec<usize>| group.iter().any(shares));
            let group = joined.into_iter().flatten().chain([index]).collect();
            repeats.groups = rest.into_iter().chain([group]).collect();
        }
        repeats.groups.iter_mut().for_each(|group| group.sort_unstable());
        repeats
    }
}

/// Room for the phrase frequencies of many documents, so that each one does not allocate its own.
#[derive(Debug, Default)]
pub struct Room {
    at: Vec<usize>,
    queue: Queue<usize>,
}

impl Room {
    /// The phrase frequency of one document. `lists` holds, per query position, its offset and the
    /// document positions of its terms minus that offset, so an exact match is a value all lists
    /// share. Every match within `slop` adds `1 / (1 + its length)`. The term furthest behind is
    /// advanced until it passes the next one; the shortest span seen on the way is the match.
    pub fn freq<L: AsRef<[i64]>>(&mut self, lists: &[(i64, L)], repeats: &Repeats, slop: i64) -> f32 {
        if slop == 0 {
            // `ExactPhraseMatcher` follows the first position, which can have the same term twice.
            let Some(((_, first), others)) = lists.split_first() else { return 0.0 };
            let matches = first.as_ref().iter().filter(|start| others.iter().all(|(_, list)| list.as_ref().binary_search(start).is_ok()));
            return float(narrow(matches.count()));
        }
        if let ([(first, own), (second, other)], []) = (lists, repeats.groups.as_slice()) {
            return pair([(*first, own.as_ref()), (*second, other.as_ref())], slop);
        }
        self.at.clear();
        self.at.resize(lists.len(), 0);
        self.queue.clear();
        Cursors { lists, at: &mut self.at, end: i64::MIN, queue: &mut self.queue }.freq(repeats, slop)
    }
}

/// The walk of [`Cursors::freq`] for two positions without repeats. The one behind always moves
/// past the other, so they take turns, and no queue is needed.
fn pair(lists: [(i64, &[i64]); 2], slop: i64) -> f32 {
    let [(first, own), (second, other)] = lists;
    let (Some(&a), Some(&b)) = (own.first(), other.first()) else { return 0.0 };
    let (mut behind, mut ahead) = if (a, first) <= (b, second) { (own, other) } else { (other, own) };
    let (mut end, mut freq) = (a.max(b), 0.0);
    while let (Some((&start, mut rest)), Some(&next)) = (behind.split_first(), ahead.first()) {
        let mut length = end - start;
        while let Some(&position) = rest.first() {
            end = end.max(position);
            if position > next {
                break;
            }
            length = length.min(end - position);
            rest = rest.get(1..).unwrap_or_default();
        }
        if rest.is_empty() {
            return freq + weight(length, slop);
        }
        freq += weight(length, slop);
        (behind, ahead) = (ahead, rest);
    }
    freq
}

/// What a match of a length adds to the frequency.
#[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "Lucene divides by the match length as a float")]
fn weight(length: i64, slop: i64) -> f32 {
    if length <= slop { 1.0 / (1.0 + length as f32) } else { 0.0 }
}

/// Where each term of a phrase is in a text.
struct Cursors<'a, L> {
    lists: &'a [(i64, L)],
    at: &'a mut Vec<usize>,
    end: i64,
    /// The terms but for the one that moves, with the one furthest behind on top.
    queue: &'a mut Queue<usize>,
}

impl<L: AsRef<[i64]>> Cursors<'_, L> {
    fn freq(&mut self, repeats: &Repeats, slop: i64) -> f32 {
        let weight = |length| weight(length, slop);
        if self.spread(repeats).is_none() {
            return 0.0;
        }
        (0..self.lists.len()).for_each(|term| self.push(term));
        self.end = (0..self.lists.len()).filter_map(|term| self.position(term)).max().unwrap_or(i64::MIN);
        let mut freq = 0.0_f32;
        while let Some(term) = self.pop()
            && let (Some(start), Some(next)) = (self.position(term), self.queue.top().and_then(|next| self.position(*next)))
        {
            let mut length = self.end - start;
            loop {
                let Some(position) = self.advance(term).and_then(|()| self.part(term, repeats)) else {
                    return freq + weight(length);
                };
                if position > next {
                    break;
                }
                length = length.min(self.end - position);
            }
            self.push(term);
            freq += weight(length);
        }
        freq
    }

    fn position(&self, term: usize) -> Option<i64> {
        self.lists.get(term)?.1.as_ref().get(*self.at.get(term)?).copied()
    }

    /// Its position and its offset in the query, which decides between terms at the same position.
    fn place(&self, term: usize) -> Option<(i64, i64, usize)> {
        Some((self.position(term)?, self.lists.get(term)?.0, term))
    }

    fn push(&mut self, term: usize) {
        let mut queue = std::mem::take(self.queue);
        queue.push(term, |a, b| self.place(*a) < self.place(*b));
        *self.queue = queue;
    }

    fn pop(&mut self) -> Option<usize> {
        let mut queue = std::mem::take(self.queue);
        let first = queue.pop(|a, b| self.place(*a) < self.place(*b));
        *self.queue = queue;
        first
    }

    /// Moves a term to its next occurrence, if there is one.
    fn advance(&mut self, term: usize) -> Option<()> {
        *self.at.get_mut(term)? += 1;
        self.end = self.end.max(self.position(term)?);
        Some(())
    }

    /// The other term of the group that is at the same word of the text.
    fn rival(&self, term: usize, group: &[usize]) -> Option<usize> {
        let word = |term| self.place(term).map(|(position, offset, _)| position + offset);
        group.iter().copied().find(|other| *other != term && word(*other) == word(term))
    }

    /// Starts with every term at a word of its own (`advanceRepeatGroups`).
    fn spread(&mut self, repeats: &Repeats) -> Option<()> {
        for group in &repeats.groups {
            if !repeats.several {
                for (index, term) in group.iter().enumerate() {
                    *self.at.get_mut(*term)? = index;
                    self.position(*term)?;
                }
                continue;
            }
            let mut index = 0;
            while let Some(term) = group.get(index) {
                match self.rival(*term, group) {
                    Some(rival) => self.advance(self.place(*term).min(self.place(rival))?.2)?,
                    None => index += 1,
                }
            }
        }
        Some(())
    }

    /// Advances terms until none is at the word of another one, after `term` has moved
    /// (`advanceRpts`). Gives the position of `term`.
    fn part(&mut self, term: usize, repeats: &Repeats) -> Option<i64> {
        let Some(group) = repeats.groups.iter().find(|group| group.contains(&term)) else { return self.position(term) };
        let mut moved = term;
        let mut queued = BTreeSet::new();
        while let Some(rival) = self.rival(moved, group) {
            moved = self.place(moved).min(self.place(rival))?.2;
            self.advance(moved)?;
            queued.extend(Some(rival).filter(|rival| *rival != term));
        }
        // The terms that may have moved go through the queue again. Like Lucene this knows a term by
        // its number in its group only, so one of another group can be taken for it.
        let number = |term: usize| repeats.groups.iter().find_map(|group| group.iter().position(|own| *own == term));
        let mut numbers: BTreeSet<Option<usize>> = queued.into_iter().map(number).collect();
        let mut taken = Vec::new();
        while !numbers.is_empty() {
            let next = self.pop()?;
            numbers.remove(&number(next));
            taken.push(next);
        }
        taken.into_iter().rev().for_each(|term| self.push(term));
        self.position(term)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    // "the knight" in "the dark knight" with slop 1: one match of length 1.
    #[case(&[(0, &[0][..]), (1, &[1][..])], 1, 0.5)]
    // "godfather the" in "the godfather" with slop 2: one match of length 2.
    #[case(&[(0, &[1][..]), (1, &[-1][..])], 2, 1.0 / 3.0)]
    // The same with slop 1: too far apart.
    #[case(&[(0, &[1][..]), (1, &[-1][..])], 1, 0.0)]
    // "a b" in "a b a b" without slop: two matches; in "b a": none.
    #[case(&[(0, &[0, 2][..]), (1, &[0, 2][..])], 0, 2.0)]
    #[case(&[(0, &[1][..]), (1, &[-1][..])], 0, 0.0)]
    // "a b c" twice, without slop.
    #[case(&[(0, &[0, 3][..]), (1, &[0, 3][..]), (2, &[0, 3][..])], 0, 2.0)]
    // "a b" in "a b x a b" with slop 1: two exact matches.
    #[case(&[(0, &[0, 3][..]), (1, &[0, 3][..])], 1, 2.0)]
    fn sloppy_phrases_weigh_each_match_by_its_length(#[case] lists: &[(i64, &[i64])], #[case] slop: i64, #[case] freq: f32) {
        assert_eq!(Room::default().freq(lists, &Repeats::default(), slop), freq);
    }

    /// Two positions without repeats take the turns that the queue would give them.
    #[test]
    fn two_positions_walk_as_the_queue_does() {
        let mut seed = 7_u64;
        let mut below = |n: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            i64::try_from((seed >> 33) % n).unwrap()
        };
        for _ in 0..5000 {
            let offsets = [below(3), 3 + below(3)];
            let offsets = if below(2) == 0 { offsets } else { [offsets[1], offsets[0]] };
            let lists: Vec<(i64, Vec<i64>)> = offsets
                .iter()
                .map(|offset| {
                    let mut list: Vec<i64> = (0..1 + below(5)).map(|_| below(12) - offset).collect();
                    list.sort_unstable();
                    list.dedup();
                    (*offset, list)
                })
                .collect();
            let slop = 1 + below(4);
            let (mut at, mut queue) = (vec![0; 2], Queue::default());
            let walked = Cursors { lists: &lists, at: &mut at, end: i64::MIN, queue: &mut queue }.freq(&Repeats::default(), slop);
            assert_eq!(Room::default().freq(&lists, &Repeats::default(), slop), walked, "{lists:?} slop {slop}");
        }
    }

    /// The frequencies are those of Lucene. Each letter is a term, and a blank separates positions.
    #[rstest::rstest]
    #[case::one_word_is_not_there_twice("x x", "a x b", 4, 0.0)]
    #[case::two_words_apart("x x", "x a x", 4, 0.5)]
    #[case::three_words("x x x", "x x x x", 4, 2.0)]
    #[case::a_word_between("x y x", "y x x", 4, 1.0 / 3.0)]
    #[case::several_terms_for_a_position("cd ab cd", "badccad", 2, 1.0 / 3.0 + 1.0 / 3.0 + 1.0)]
    fn a_word_of_a_text_is_one_word_of_the_phrase(#[case] phrase: &str, #[case] text: &str, #[case] slop: i64, #[case] freq: f32) {
        let positions: Vec<(u32, Vec<String>)> =
            (0..).zip(phrase.split(' ').map(|terms| terms.chars().map(String::from).collect())).collect();
        let text: Vec<char> = text.chars().filter(|word| *word != ' ').collect();
        let list = |(offset, terms): &(u32, Vec<String>)| {
            let found = (0..).zip(&text).filter(|(_, word)| terms.contains(&word.to_string()));
            (i64::from(*offset), found.map(|(at, _)| at - i64::from(*offset)).collect::<Vec<i64>>())
        };
        let lists: Vec<_> = positions.iter().map(list).collect();
        let lists: Vec<(i64, &[i64])> = lists.iter().map(|(offset, list)| (*offset, list.as_slice())).collect();
        assert_eq!(Room::default().freq(&lists, &Repeats::of(&positions), slop), freq);
    }
}
