//! Which terms of a field an automaton has.

use std::sync::Arc;

use super::Automaton;
use super::automaton::State;
use super::field::Field;
use super::window::at;

/// A deterministic automaton, ready to run on terms. A copy shares it.
#[derive(Debug, Clone)]
pub struct TermPattern {
    /// What all its terms start with.
    pub prefix: String,
    /// Whether it has no terms at all, or only its prefix.
    pub size: Size,
    automaton: Arc<Automaton>,
    /// The next state for every state and ASCII character, or `NONE`. Empty when there are many states.
    ascii: Arc<[u32]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Size {
    None,
    One,
    Many,
}

const NONE: u32 = u32::MAX;
const ASCII: usize = 128;
/// The most states that get a table, which takes half a kilobyte for each.
const TABLED: usize = 2048;

impl PartialEq for TermPattern {
    fn eq(&self, other: &Self) -> bool {
        self.automaton == other.automaton
    }
}

impl TermPattern {
    pub fn new(automaton: Automaton) -> Result<Self, String> {
        let automaton = automaton.determinized()?;
        let (prefix, only) = prefix(&automaton);
        let size = if automaton.states.is_empty() {
            Size::None
        } else if only {
            Size::One
        } else {
            Size::Many
        };
        let mut ascii = vec![NONE; if automaton.states.len() <= TABLED { automaton.states.len() * ASCII } else { 0 }];
        for (row, state) in ascii.chunks_mut(ASCII).zip(&automaton.states) {
            for (from, to, next) in &state.moves {
                let next = u32::try_from(*next).unwrap_or(NONE);
                row.iter_mut().take(at(to + 1)).skip(at(*from)).for_each(|cell| *cell = next);
            }
        }
        Ok(Self { prefix, size, automaton: Arc::new(automaton), ascii: ascii.into() })
    }

    pub fn matches(&self, term: &str) -> bool {
        self.run(term) == Ok(true)
    }

    /// The numbers of the terms of a field that it has. Terms with a start it has not are skipped.
    pub(super) fn terms(&self, field: &Field) -> impl Iterator<Item = usize> {
        let mut next = field.seek(&self.prefix);
        std::iter::from_fn(move || {
            loop {
                let (term, name) = (next, field.name(next).filter(|name| name.starts_with(&self.prefix) && !crate::stop::requested())?);
                let found = self.run(name);
                next = match found {
                    // Most terms go wrong at their end, where there is nothing to skip.
                    Err(end) if end < name.len() => field.seek_past(term, name.get(..end).unwrap_or(name)),
                    _ => term + 1,
                };
                if found == Ok(true) {
                    return Some(term);
                }
            }
        })
    }

    /// Whether it has the term, or after how many bytes nothing it has can follow.
    fn run(&self, term: &str) -> Result<bool, usize> {
        let mut state = 0;
        for (start, character) in term.char_indices() {
            let code = u32::from(character);
            let next = match self.ascii.get(state * ASCII + at(code)).filter(|_| character.is_ascii()) {
                Some(next) => Some(at(*next)).filter(|_| *next != NONE),
                None => self.automaton.after(state, code),
            };
            state = next.ok_or(start + character.len_utf8())?;
        }
        if self.size == Size::None { Err(0) } else { Ok(self.automaton.accepts(state)) }
    }
}

/// What all words of a deterministic automaton start with, and whether there is no more to them.
fn prefix(automaton: &Automaton) -> (String, bool) {
    let (mut prefix, mut at) = (String::new(), 0);
    while let Some(State { accepts, moves }) = automaton.states.get(at) {
        match (moves.as_slice(), accepts) {
            ([], accepts) => return (prefix, *accepts),
            ([(from, to, next)], false) if from == to => {
                prefix.extend(char::from_u32(*from));
                at = *next;
            }
            _ => break,
        }
    }
    (prefix, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_is_followed_until_nothing_can_match() {
        let parts = [Automaton::word("ab"), Automaton::one_of(&[(99, 99), (233, 233)]), Automaton::any_word()];
        let pattern = TermPattern::new(Automaton::concatenation(&parts).unwrap()).unwrap();
        assert_eq!(["abéx", "ab", "abxy", "x"].map(|word| pattern.run(word)), [Ok(true), Ok(false), Err(3), Err(1)]);
        assert_eq!((pattern.prefix.as_str(), pattern.size), ("ab", Size::Many));
    }

    #[rstest::rstest]
    #[case(Automaton::default(), "", Size::None)]
    #[case(Automaton::word("é"), "é", Size::One)]
    fn a_pattern_without_a_choice_shows_its_term(#[case] automaton: Automaton, #[case] prefix: &str, #[case] size: Size) {
        let pattern = TermPattern::new(automaton).unwrap();
        assert_eq!((pattern.prefix.as_str(), pattern.size), (prefix, size));
        assert_eq!(pattern.matches("é"), size == Size::One);
    }
}
