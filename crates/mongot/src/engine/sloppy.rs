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

/// The phrase frequency of one document. `lists` holds, per query position, its offset and the
/// document positions of its terms minus that offset, so an exact match is a value all lists
/// share. Every match within `slop` adds `1 / (1 + its length)`. The term furthest behind is
/// advanced until it passes the next one; the shortest span seen on the way is the match.
pub fn sloppy_freq(lists: &[(i64, &[i64])], repeats: &Repeats, slop: i64) -> f32 {
    #[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "Lucene divides by the match length as a float")]
    let weight = |length: i64| {
        if length <= slop { 1.0 / (1.0 + length as f32) } else { 0.0 }
    };
    if slop == 0 {
        // `ExactPhraseMatcher` follows the first position, which can have the same term twice.
        let Some(((_, first), others)) = lists.split_first() else { return 0.0 };
        let matches = first.iter().filter(|start| others.iter().all(|(_, list)| list.binary_search(start).is_ok()));
        return float(narrow(matches.count()));
    }
    let mut cursors = Cursors { lists, at: vec![0; lists.len()], end: i64::MIN, queue: Queue::new() };
    if cursors.spread(repeats).is_none() {
        return 0.0;
    }
    (0..lists.len()).for_each(|term| cursors.push(term));
    cursors.end = (0..lists.len()).filter_map(|term| cursors.position(term)).max().unwrap_or(i64::MIN);
    let mut freq = 0.0_f32;
    while let Some(term) = cursors.pop()
        && let (Some(start), Some(next)) = (cursors.position(term), cursors.queue.top().and_then(|next| cursors.position(*next)))
    {
        let mut length = cursors.end - start;
        loop {
            let Some(position) = cursors.advance(term).and_then(|()| cursors.part(term, repeats)) else {
                return freq + weight(length);
            };
            if position > next {
                break;
            }
            length = length.min(cursors.end - position);
        }
        cursors.push(term);
        freq += weight(length);
    }
    freq
}

/// Where each term of a phrase is in a text.
struct Cursors<'a> {
    lists: &'a [(i64, &'a [i64])],
    at: Vec<usize>,
    end: i64,
    /// The terms but for the one that moves, with the one furthest behind on top.
    queue: Queue<usize>,
}

impl Cursors<'_> {
    fn position(&self, term: usize) -> Option<i64> {
        self.lists.get(term)?.1.get(*self.at.get(term)?).copied()
    }

    /// Its position and its offset in the query, which decides between terms at the same position.
    fn place(&self, term: usize) -> Option<(i64, i64, usize)> {
        Some((self.position(term)?, self.lists.get(term)?.0, term))
    }

    fn push(&mut self, term: usize) {
        let mut queue = std::mem::replace(&mut self.queue, Queue::new());
        queue.push(term, |a, b| self.place(*a) < self.place(*b));
        self.queue = queue;
    }

    fn pop(&mut self) -> Option<usize> {
        let mut queue = std::mem::replace(&mut self.queue, Queue::new());
        let first = queue.pop(|a, b| self.place(*a) < self.place(*b));
        self.queue = queue;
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
        assert_eq!(sloppy_freq(lists, &Repeats::default(), slop), freq);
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
        assert_eq!(sloppy_freq(&lists, &Repeats::of(&positions), slop), freq);
    }
}
