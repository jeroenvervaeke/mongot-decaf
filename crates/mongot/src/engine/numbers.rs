//! The automaton of the numbers between two, digit by digit (`Automata.makeDecimalInterval`).

use super::automaton::{Automaton, Move, State};

impl Automaton {
    /// The numbers from `low` to `high`, as that many digits or, with 0, with any zeros in front.
    pub fn numbers(low: i32, high: i32, digits: usize) -> Self {
        let width = if digits > 0 { digits } else { high.to_string().len() };
        let [low, high] = [low, high].map(|number| format!("{number:0width$}").into_bytes());
        let mut numbers = Numbers { low, high, states: Vec::new(), starts: Vec::new() };
        if digits > 0 {
            numbers.add(0, (true, true), false);
        } else {
            numbers.states.push(State { accepts: false, moves: vec![(ZERO, ZERO, 0)] });
            numbers.add(0, (true, true), true);
            let of_starts = numbers.starts.iter().filter_map(|start| numbers.states.get(*start));
            let moves: Vec<Move> = of_starts.flat_map(|state| state.moves.clone()).collect();
            numbers.states.first_mut().into_iter().for_each(|first| first.moves.extend_from_slice(&moves));
        }
        Self { states: numbers.states }.finished()
    }
}

/// The digit 0 as a character.
const ZERO: u32 = 48;

struct Numbers {
    low: Vec<u8>,
    high: Vec<u8>,
    states: Vec<State>,
    /// The states that only zeros lead to.
    starts: Vec<usize>,
}

impl Numbers {
    /// Adds the state in front of the digit `at`. `on` tells whether the digits before it are those
    /// of the lowest and of the highest number.
    fn add(&mut self, at: usize, on: (bool, bool), zeros: bool) -> usize {
        let state = self.states.len();
        self.states.push(State::default());
        let digit = |number: &[u8]| number.get(at).copied().map(u32::from);
        let (Some(low), Some(high)) = (digit(&self.low), digit(&self.high)) else {
            self.states.last_mut().into_iter().for_each(|end| end.accepts = true);
            return state;
        };
        if zeros {
            self.starts.push(state);
        }
        let mut moves = Vec::new();
        let (mut from, mut to) = (ZERO, ZERO + 10);
        if on == (true, true) && low == high {
            moves.push((low, low, self.add(at + 1, on, zeros && low == ZERO)));
            (from, to) = (0, 0);
        } else {
            if on.0 {
                moves.push((low, low, self.add(at + 1, (true, false), zeros && low == ZERO)));
                from = low + 1;
            }
            if on.1 {
                moves.push((high, high, self.add(at + 1, (false, true), false)));
                to = high;
            }
        }
        if from < to {
            moves.push((from, to - 1, self.add(at + 1, (false, false), false)));
        }
        self.states.get_mut(state).into_iter().for_each(|state| state.moves.append(&mut moves));
        state
    }
}
