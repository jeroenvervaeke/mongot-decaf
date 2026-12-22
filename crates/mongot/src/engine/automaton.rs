//! Lucene's automata over characters (`Automaton`, `Operations`). They have the states that Lucene's
//! have, so a pattern that is too much work to make deterministic there is refused here too.

use std::collections::{BTreeSet, HashMap, VecDeque};

/// `Operations.DEFAULT_DETERMINIZE_WORK_LIMIT`.
const WORK_LIMIT: usize = 10_000;
/// The most states and transitions an automaton can have. Lucene goes on until memory runs out: with
/// the 1 GiB heap of the reference image, `a?` 4750 times (11,288,376 states and transitions) is
/// still refused as too much work, and 5000 times (12,507,501) ends the process.
const SIZE_LIMIT: usize = 12_000_000;
const TOO_LARGE: &str = "pattern needs too many states";
/// Nobody waits for the automaton any more; the reply says why.
const STOPPED: &str = "stopped";

/// From one character to another, and the state they lead to.
pub(super) type Move = (u32, u32, usize);

/// What words are in a language. It starts in the first state; without states it has no words.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Automaton {
    pub(super) states: Vec<State>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct State {
    pub(super) accepts: bool,
    pub(super) moves: Vec<Move>,
}

impl Automaton {
    /// Only the empty word.
    pub fn empty_word() -> Self {
        Self { states: vec![State { accepts: true, moves: Vec::new() }] }
    }

    /// One character of any of these ranges.
    pub fn one_of(ranges: &[(u32, u32)]) -> Self {
        let moves = ranges.iter().map(|(from, to)| (*from, *to, 1)).collect();
        Self { states: vec![State { accepts: false, moves }, State { accepts: true, moves: Vec::new() }] }.finished()
    }

    pub fn any_character() -> Self {
        Self::one_of(&[(0, char::MAX.into())])
    }

    pub fn any_word() -> Self {
        Self { states: vec![State { accepts: true, moves: vec![(0, char::MAX.into(), 0)] }] }
    }

    pub fn word(text: &str) -> Self {
        let letter = |(at, character): (usize, char)| State { accepts: false, moves: vec![(character.into(), character.into(), at + 1)] };
        Self { states: text.chars().enumerate().map(letter).chain(Self::empty_word().states).collect() }
    }

    /// One part after the other.
    pub fn concatenation<'a>(parts: impl IntoIterator<Item = &'a Self>) -> Result<Self, String> {
        // The empty word changes nothing, and each part that can be empty is joined with every part
        // after it: so many of them would take long, as `""` repeated in a pattern does.
        let parts: Vec<&Self> = parts.into_iter().filter(|part| **part != Self::empty_word()).collect();
        if parts.iter().any(|part| part.states.is_empty()) {
            return Ok(Self::default());
        }
        if parts.is_empty() {
            return Ok(Self::empty_word());
        }
        let (mut joined, mut size) = (Self::default(), 0);
        for (index, part) in parts.iter().enumerate() {
            if crate::stop::requested() {
                return Err(STOPPED.into());
            }
            let start = joined.states.len();
            joined.append(part);
            // The start of a later part is left behind unless the part leads back to it: the parts
            // before go on to where it leads. Lucene has no such state to count.
            let unreached = index > 0 && !part.states.iter().any(|state| state.moves.iter().any(|(_, _, next)| *next == 0));
            for state in joined.states.iter_mut().skip(start + usize::from(unreached)) {
                // From its end a part goes on in the next one, and past the parts that can be empty.
                let mut next = start + part.states.len();
                for (follower, first) in parts.iter().skip(index + 1).filter_map(|part| Some((part, part.states.first()?))) {
                    if !state.accepts {
                        break;
                    }
                    state.moves.extend(shifted(&first.moves, next));
                    state.accepts = first.accepts;
                    next += follower.states.len();
                }
                size += 1 + state.moves.len();
                if size > SIZE_LIMIT {
                    return Err(TOO_LARGE.into());
                }
            }
        }
        Ok(joined.finished())
    }

    pub fn union(options: &[Self]) -> Self {
        let mut union = Self { states: vec![State::default()] };
        for option in options {
            union.or(0, option);
            union.append(option);
        }
        let mut union = union.finished();
        // All ends without a way on become the first of them.
        let is_end = |state: &State| state.accepts && state.moves.is_empty();
        if let Some(end) = union.states.iter().position(is_end) {
            let ends: Vec<bool> = union.states.iter().map(is_end).collect();
            for (_, _, to) in union.states.iter_mut().flat_map(|state| &mut state.moves) {
                if ends.get(*to) == Some(&true) {
                    *to = end;
                }
            }
        }
        union.finished()
    }

    pub fn optional(self) -> Self {
        if self.accepts_empty() {
            return self;
        }
        if self.states.iter().flat_map(|state| &state.moves).all(|(_, _, to)| *to != 0) {
            let mut states = self.states;
            states.resize(states.len().max(1), State::default());
            states.first_mut().into_iter().for_each(|first| first.accepts = true);
            return Self { states };
        }
        let mut optional = Self::empty_word();
        optional.or(0, &self);
        optional.append(&self);
        optional.finished()
    }

    /// Any number of times.
    pub fn repeated(self) -> Self {
        if self.states.is_empty() || (self.accepts_empty() && self.states.iter().filter(|state| state.accepts).count() == 1) {
            return self;
        }
        // An end without a way on is the new start, which is the state 0. The others follow it.
        let mut count = 0;
        let mut number = |state: &State| {
            let own = !(state.accepts && state.moves.is_empty());
            count += usize::from(own);
            if own { count } else { 0 }
        };
        let numbers: Vec<usize> = self.states.iter().map(&mut number).collect();
        let renumbered = |moves: &[Move]| -> Vec<Move> {
            moves.iter().filter_map(|(from, to, next)| Some((*from, *to, *numbers.get(*next)?))).collect()
        };
        let first = self.states.first().map(|first| renumbered(&first.moves)).unwrap_or_default();
        let mut repeated = Self::empty_word();
        for (state, _) in self.states.iter().zip(&numbers).filter(|(_, number)| **number > 0) {
            repeated.states.push(State { accepts: state.accepts, moves: renumbered(&state.moves) });
        }
        repeated.states.iter_mut().filter(|state| state.accepts).for_each(|end| end.moves.extend_from_slice(&first));
        repeated.finished()
    }

    pub fn repeated_at_least(self, least: usize) -> Result<Self, String> {
        self.check_copies(least)?;
        let rest = self.clone().repeated();
        Self::concatenation(std::iter::repeat_n(&self, least).chain([&rest]))
    }

    pub fn repeated_between(self, least: usize, most: usize) -> Result<Self, String> {
        self.check_copies(most)?;
        let mut repeated = match least {
            0 => Self::empty_word(),
            1 => self.clone(),
            _ => Self::concatenation(std::iter::repeat_n(&self, least))?,
        };
        let ends = |of: &Self, start: usize| -> Vec<usize> {
            of.states.iter().enumerate().filter(|(_, state)| state.accepts).map(|(at, _)| start + at).collect()
        };
        let (mut before, mut size) = (ends(&repeated, 0), 0);
        for _ in least..most {
            let start = repeated.states.len();
            for end in &before {
                repeated.or(*end, &self);
            }
            size += before.len() * self.states.first().map_or(0, |first| first.moves.len());
            if size > SIZE_LIMIT {
                return Err(TOO_LARGE.into());
            }
            repeated.append(&self);
            before = ends(&self, start);
        }
        Ok(repeated.finished())
    }

    /// The words that both have.
    pub fn intersection(&self, other: &Self) -> Result<Self, String> {
        let mut numbers = HashMap::from([((0, 0), 0)]);
        let (mut pending, mut states, mut size) = (VecDeque::from([(0, 0)]), Vec::new(), 0);
        while let Some((own, others)) = pending.pop_front() {
            let (Some(a), Some(b)) = (self.states.get(own), other.states.get(others)) else { return Ok(Self::default()) };
            let mut moves = Vec::new();
            for (from, to, next) in &a.moves {
                for (other_from, other_to, other_next) in b.moves.iter().filter(|(low, high, _)| low <= to && from <= high) {
                    let (count, pair) = (numbers.len(), (*next, *other_next));
                    let number = *numbers.entry(pair).or_insert_with(|| {
                        pending.push_back(pair);
                        count
                    });
                    moves.push((*from.max(other_from), *to.min(other_to), number));
                }
            }
            size += 1 + moves.len();
            if size > SIZE_LIMIT {
                return Err(TOO_LARGE.into());
            }
            states.push(State { accepts: a.accepts && b.accepts, moves });
        }
        Ok(Self { states }.finished())
    }

    /// The same language with at most one way on for every character (`Operations.determinize`). Every
    /// new state costs the number of states it stands for, and ten times the limit is too much.
    pub fn determinized(self) -> Result<Self, String> {
        let overlap = |moves: &[Move]| moves.windows(2).any(|pair| matches!(pair, [(_, to, _), (from, _, _)] if from <= to));
        if self.states.len() <= 1 || !self.states.iter().any(|state| overlap(&state.moves)) {
            return Ok(self);
        }
        let mut numbers = HashMap::from([(vec![0], 0)]);
        let (mut pending, mut states, mut effort) = (VecDeque::from([vec![0]]), Vec::new(), 0);
        // How many moves of the current subset lead to each state; all zero between subsets.
        let mut uses = vec![0_usize; self.states.len()];
        while let Some(subset) = pending.pop_front() {
            if crate::stop::requested() {
                return Err(STOPPED.into());
            }
            effort += subset.len();
            if effort >= WORK_LIMIT * 10 {
                let transitions: usize = self.states.iter().map(|state| state.moves.len()).sum();
                return Err(format!(
                    "Determinizing the automaton would require too much work: Determinizing automaton with {} states and \
                     {transitions} transitions would require more than {WORK_LIMIT} effort.",
                    self.states.len()
                ));
            }
            let members = || subset.iter().filter_map(|state| self.states.get(*state));
            let mut moves = Vec::new();
            for (from, to, reached) in Turns::new(members().flat_map(|state| &state.moves)).sweep(&mut uses) {
                let count = numbers.len();
                let number = *numbers.entry(reached).or_insert_with_key(|reached| {
                    pending.push_back(reached.clone());
                    count
                });
                moves.push((from, to, number));
            }
            states.push(State { accepts: members().any(|state| state.accepts), moves });
        }
        Ok(Self { states }.finished())
    }

    /// The state that a character leads to in a deterministic automaton.
    pub fn after(&self, state: usize, code: u32) -> Option<usize> {
        let moves = &self.states.get(state)?.moves;
        let (from, _, next) = moves.get(moves.partition_point(|(_, to, _)| *to < code))?;
        (*from <= code).then_some(*next)
    }

    pub fn accepts(&self, state: usize) -> bool {
        self.states.get(state).is_some_and(|state| state.accepts)
    }

    fn accepts_empty(&self) -> bool {
        self.states.first().is_some_and(|first| first.accepts)
    }

    fn check_copies(&self, count: usize) -> Result<(), String> {
        let size = self.states.iter().map(|state| 1 + state.moves.len()).sum::<usize>().max(1);
        if size.saturating_mul(count) > SIZE_LIMIT { Err(TOO_LARGE.into()) } else { Ok(()) }
    }

    /// Adds the states of another automaton, which nothing leads to yet.
    fn append(&mut self, other: &Self) {
        let start = self.states.len();
        self.states
            .extend(other.states.iter().map(|state| State { accepts: state.accepts, moves: shifted(&state.moves, start).collect() }));
    }

    /// Lets a state go on as the start of `other`, whose states are the next to be added.
    fn or(&mut self, state: usize, other: &Self) {
        let next = self.states.len();
        if let (Some(state), Some(first)) = (self.states.get_mut(state), other.states.first()) {
            state.moves.extend(shifted(&first.moves, next));
            state.accepts |= first.accepts;
        }
    }

    /// Joins ranges that touch and lead to the same state, and drops the states that no word uses
    /// (`finishState`, `removeDeadStates`).
    pub(super) fn finished(mut self) -> Self {
        for state in &mut self.states {
            state.moves.sort_unstable_by_key(|(from, to, next)| (*next, *from, *to));
            state.moves.dedup_by(|(from, to, next), (_, last, before)| {
                let touches = next == before && *from <= *last + 1;
                if touches {
                    *last = (*last).max(*to);
                }
                touches
            });
            state.moves.sort_unstable();
        }
        let mut back: Vec<Vec<usize>> = vec![Vec::new(); self.states.len()];
        for (at, state) in self.states.iter().enumerate() {
            state.moves.iter().for_each(|(_, _, next)| back.get_mut(*next).into_iter().for_each(|back| back.push(at)));
        }
        let ends = self.states.iter().enumerate().filter(|(_, state)| state.accepts).map(|(at, _)| at).collect();
        let useful = reached(ends, self.states.len(), |at| back.get(at).into_iter().flatten().copied().collect());
        let forward = |at| self.states.get(at).into_iter().flat_map(|state: &State| &state.moves).map(|(_, _, next)| *next).collect();
        let live: Vec<bool> = reached(vec![0], self.states.len(), forward).into_iter().zip(useful).map(|(a, b)| a && b).collect();
        if live.contains(&false) {
            let mut count = 0;
            let mut number = |live: &bool| live.then(|| (count, count += 1).0);
            let numbers: Vec<Option<usize>> = live.iter().map(&mut number).collect();
            let keep = |(from, to, next): &Move| Some((*from, *to, (*numbers.get(*next)?)?));
            let kept = self.states.iter().zip(&live).filter(|(_, live)| **live).map(|(state, _)| state);
            self.states =
                kept.map(|state| State { accepts: state.accepts, moves: state.moves.iter().filter_map(keep).collect() }).collect();
        }
        self
    }
}

fn shifted(moves: &[Move], by: usize) -> impl Iterator<Item = Move> {
    moves.iter().map(move |(from, to, next)| (*from, *to, next + by))
}

/// The states, of `count`, that can be reached from some of them.
fn reached(mut pending: Vec<usize>, count: usize, next: impl Fn(usize) -> Vec<usize>) -> Vec<bool> {
    let mut reached = vec![false; count];
    while let Some(at) = pending.pop() {
        if let Some(seen) = reached.get_mut(at).filter(|seen| !**seen) {
            *seen = true;
            pending.extend(next(at));
        }
    }
    reached
}

/// The moves of the states of one subset, by the character where each begins and where it ends.
/// Lucene's `PointTransitionSet`: bucketed by character, so that sorting is over the characters
/// alone and not over every move, of which a pattern like `a?a?a?…` has millions.
struct Turns {
    points: Vec<u32>,
    /// The states that the moves beginning at each point lead to.
    begins: Vec<Vec<usize>>,
    /// The states that the moves ending just before each point lead to.
    ends: Vec<Vec<usize>>,
}

impl Turns {
    fn new<'a>(moves: impl Iterator<Item = &'a Move> + Clone) -> Self {
        // Inserted one by one: collecting would sort every point first, and most are the same.
        let mut points = BTreeSet::new();
        moves.clone().flat_map(|(from, to, _)| [*from, to + 1]).for_each(|point| _ = points.insert(point));
        let points: Vec<u32> = points.into_iter().collect();
        let (mut begins, mut ends) = (vec![Vec::new(); points.len()], vec![Vec::new(); points.len()]);
        for (from, to, next) in moves {
            begins.get_mut(points.partition_point(|point| point < from)).into_iter().for_each(|at| at.push(*next));
            ends.get_mut(points.partition_point(|point| *point <= *to)).into_iter().for_each(|at| at.push(*next));
        }
        Self { points, begins, ends }
    }

    /// Every range of characters with the states it reaches, in order, for the ranges that reach any.
    /// `uses` counts the moves to each state and is all zero before and after.
    fn sweep(self, uses: &mut [usize]) -> Vec<(u32, u32, Vec<usize>)> {
        let (mut active, mut ranges) = (BTreeSet::new(), Vec::new());
        let starts = self.points.iter().zip(self.points.iter().skip(1).map(Some).chain([None]));
        for ((start, end), (begins, ends)) in starts.zip(self.begins.iter().zip(&self.ends)) {
            for next in ends {
                if let Some(count) = uses.get_mut(*next) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        active.remove(next);
                    }
                }
            }
            for next in begins {
                if let Some(count) = uses.get_mut(*next) {
                    if *count == 0 {
                        active.insert(*next);
                    }
                    *count += 1;
                }
            }
            if let Some(end) = end.filter(|_| !active.is_empty()) {
                ranges.push((*start, end - 1, active.iter().copied().collect()));
            }
        }
        ranges
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn any_of(letters: &str) -> Automaton {
        Automaton::one_of(&letters.chars().map(|letter| (letter.into(), letter.into())).collect::<Vec<_>>())
    }

    /// Letters with an `a` this many places before the end.
    fn with_a_before(places: usize) -> Automaton {
        let tail = any_of("ab").repeated_between(places, places).unwrap();
        Automaton::concatenation([&any_of("ab").repeated(), &any_of("a"), &tail]).unwrap()
    }

    #[rstest::rstest]
    #[case(12, true)]
    #[case(13, false)]
    fn an_automaton_that_is_too_much_work_to_make_deterministic_is_refused(#[case] places: usize, #[case] accepted: bool) {
        let determinized = with_a_before(places).determinized();
        assert_eq!(determinized.is_ok(), accepted, "{:?}", determinized.err());
    }

    /// `a?` repeated has the states and transitions of Lucene's automaton, up to the size the
    /// reference still answers for.
    #[rstest::rstest]
    #[case(3001, Ok((3002, 4_504_501)))]
    #[case(5000, Err(TOO_LARGE.to_owned()))]
    fn optional_characters_in_a_row_have_the_size_they_have_in_lucene(#[case] count: usize, #[case] size: Result<(usize, usize), String>) {
        let optional = any_of("a").optional();
        let joined = Automaton::concatenation(std::iter::repeat_n(&optional, count));
        let moves = |joined: &Automaton| joined.states.iter().map(|state| state.moves.len()).sum();
        assert_eq!(joined.map(|joined| (joined.states.len(), moves(&joined))), size);
    }
}
