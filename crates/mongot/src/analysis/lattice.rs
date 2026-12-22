//! What Lucene's Japanese and Korean tokenizers share (`org.apache.lucene.analysis.morph`): the
//! dictionary files, read as Lucene wrote them, and the Viterbi search for the cheapest way to
//! cut a text into dictionary words. Text is UTF-16 here, as the dictionaries are.

pub mod dictionary;

pub(crate) use dictionary::lexicon;
pub use dictionary::{Entries, Input, Lexicon};

/// A language's dictionaries and its choices in the search.
pub trait Language: Sized {
    /// What the search yields for a stretch of text.
    type Token;
    /// Korean starts words after a space and charges some of them for it.
    const SKIPS_SPACE: bool;

    fn lexicon(&self) -> &Lexicon;
    fn entries(&self, kind: Kind) -> &Entries {
        match kind {
            Kind::Known => &self.lexicon().known.entries,
            Kind::Unknown => &self.lexicon().unknown.entries,
        }
    }
    /// The left and right connection ids and the cost of a word.
    fn ids(&self, word: Word) -> (u16, u16, i32);
    /// The cost of `spaces` before a word.
    fn space_penalty(&self, _word: Word, _spaces: usize) -> i32 {
        0
    }
    /// The cost of a long word, where rescoring looks for its parts.
    fn penalty(&self, _text: &[u16], _from: usize, _length: usize) -> i32 {
        0
    }
    /// The character class and the length of the unknown word that starts at `at`.
    fn unknown_run(&self, text: &[u16], at: usize) -> (u8, usize);
    /// The tokens of the cheapest path from the last backtrace to `end`, last token first.
    fn backtrace(&self, lattice: &mut Lattice<Self>, end: usize, index: usize) -> Vec<Self::Token>;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Known,
    Unknown,
}

/// A dictionary entry: the offset of its record in the entries of its dictionary.
#[derive(Clone, Copy, Debug)]
pub struct Word {
    pub kind: Kind,
    pub id: usize,
}

/// A way to arrive at a position: the cheapest path that ends with `word`.
#[derive(Clone, Copy, Debug)]
pub struct Arrival {
    pub cost: i32,
    pub right: u16,
    /// The position the word was added from, and the index of the arrival there it continues.
    pub back: usize,
    pub back_index: usize,
    /// Where the word starts: after `back` when spaces were skipped.
    pub start: usize,
    pub word: Word,
}

/// The arrivals at every position of the text.
pub struct Lattice<'a, L: Language> {
    pub language: &'a L,
    pub text: &'a [u16],
    pub positions: Vec<Vec<Arrival>>,
    /// The position up to which tokens have been produced.
    pub backtraced: usize,
    /// The furthest position a word reaches.
    reached: usize,
}

impl<L: Language> Lattice<'_, L> {
    /// `Viterbi.add`: arrives at `end` with `word`, continuing the cheapest arrival at `from`.
    pub fn add(&mut self, from: usize, start: usize, end: usize, word: Word, penalized: bool) {
        let (left, right, word_cost) = self.language.ids(word);
        let space = self.language.space_penalty(word, start.saturating_sub(from));
        let costs = &self.language.lexicon().costs;
        let arrivals = self.positions.get(from).map(Vec::as_slice).unwrap_or_default();
        let cost = |arrival: &Arrival| arrival.cost.wrapping_add(costs.get(arrival.right, left)).wrapping_add(space);
        // The first of equally cheap arrivals wins, as in Lucene.
        let Some((back_index, least)) = arrivals.iter().map(cost).enumerate().min_by_key(|(_, cost)| *cost) else { return };
        let penalty = if penalized { self.language.penalty(self.text, from, end.saturating_sub(from)) } else { 0 };
        let cost = least.wrapping_add(word_cost).wrapping_add(penalty);
        self.arrive(end, Arrival { cost, right, back: from, back_index, start, word });
    }

    pub fn arrive(&mut self, end: usize, arrival: Arrival) {
        self.reached = self.reached.max(end);
        if let Some(position) = self.positions.get_mut(end) {
            position.push(arrival);
        }
    }

    fn arrivals(&self, at: usize) -> &[Arrival] {
        self.positions.get(at).map(Vec::as_slice).unwrap_or_default()
    }

    /// Keeps one arrival at a position, at no cost once it is the start of what follows.
    fn keep(&mut self, at: usize, index: usize, free: bool) {
        if let Some(position) = self.positions.get_mut(at) {
            let kept = position.get(index).copied().map(|arrival| Arrival { cost: if free { 0 } else { arrival.cost }, ..arrival });
            *position = kept.into_iter().collect();
        }
    }

    /// Backtraces from `end` and makes it the start of what follows.
    fn flush(&mut self, end: usize, index: usize, tokens: &mut Vec<L::Token>) {
        if end != self.backtraced {
            let language = self.language;
            tokens.extend(language.backtrace(self, end, index).into_iter().rev());
            self.backtraced = end;
        }
    }
}

/// `Viterbi.forward`: the tokens of `text`.
pub fn tokenize<L: Language>(language: &L, text: &[u16]) -> Vec<L::Token> {
    /// `MAX_BACKTRACE_GAP`: after this many characters without a point every path passes, the
    /// cheapest path so far is taken.
    const GAP: usize = 1024;
    let mut positions = vec![Vec::new(); text.len() + 1];
    let origin = Arrival { cost: 0, right: 0, back: 0, back_index: 0, start: 0, word: Word { kind: Kind::Known, id: 0 } };
    positions.first_mut().into_iter().for_each(|first| first.push(origin));
    let mut lattice = Lattice { language, text, positions, backtraced: 0, reached: 0 };
    let lexicon = language.lexicon();
    let mut tokens = Vec::new();
    let mut at = 0;
    while at < text.len() {
        let arrivals = lattice.arrivals(at).len();
        if arrivals == 0 {
            at += 1;
            continue;
        }
        if at > lattice.backtraced && arrivals == 1 && lattice.reached <= at {
            lattice.flush(at, 0, &mut tokens);
            lattice.keep(at, 0, true);
        }
        if at - lattice.backtraced >= GAP {
            let candidates = (at..=lattice.reached)
                .flat_map(|position| lattice.arrivals(position).iter().enumerate().map(move |(i, a)| (position, i, a.cost)));
            if let Some((position, index, _)) = candidates.min_by_key(|(_, _, cost)| *cost) {
                (at..=lattice.reached)
                    .filter(|other| *other != position)
                    .for_each(|other| lattice.positions.get_mut(other).into_iter().for_each(Vec::clear));
                lattice.keep(position, index, false);
                lattice.flush(position, 0, &mut tokens);
                lattice.keep(position, 0, true);
                at = position;
                continue;
            }
        }
        let from = at;
        let mut start = at;
        if L::SKIPS_SPACE && text.get(at).is_some_and(|unit| is_space(*unit)) && at + 1 < text.len() {
            start = at + 1;
        }
        let rest = text.get(start..).unwrap_or_default();
        let mut matched = false;
        // No word of the dictionaries has a character of two units.
        let characters = rest.iter().map_while(|unit| char::from_u32(u32::from(*unit)));
        for (length, source) in lexicon.known.words.prefixes(characters) {
            for id in lexicon.known.entries.ids(source) {
                lattice.add(from, start, start + length, Word { kind: Kind::Known, id: *id }, false);
                matched = true;
            }
        }
        let unknown = &lexicon.unknown;
        if rest.first().is_some_and(|first| !matched || unknown.invokes(*first)) {
            let (class, length) = language.unknown_run(text, start);
            for id in unknown.entries.ids(usize::from(class)) {
                lattice.add(from, start, start + length, Word { kind: Kind::Unknown, id: *id }, false);
            }
        }
        at = start + 1;
    }
    let end = text.len();
    let costs = &lexicon.costs;
    let last = lattice.arrivals(end).iter().map(|arrival| arrival.cost.wrapping_add(costs.get(arrival.right, 0))).enumerate();
    if let Some((index, _)) = last.min_by_key(|(_, cost)| *cost) {
        lattice.flush(end, index, &mut tokens);
    }
    tokens
}

/// Whether each UTF-16 unit is a character of a regular expression class such as `\p{P}`.
/// A unit of a surrogate pair is in no class, as in Java.
pub fn class(class: &str) -> Vec<bool> {
    let mut members = vec![false; 0x1_0000];
    let characters: String = (0..=0xFFFF).filter_map(char::from_u32).collect();
    let runs = regex::Regex::new(&format!("[{class}]+")).ok();
    for run in runs.iter().flat_map(|runs| runs.find_iter(&characters)) {
        let units = run.as_str().chars().filter_map(|c| usize::try_from(u32::from(c)).ok());
        units.for_each(|unit| members.get_mut(unit).into_iter().for_each(|member| *member = true));
    }
    members
}

/// What both tokenizers leave out: Java's separator, control, format, punctuation and symbol
/// categories.
pub const PUNCTUATION: &str = r"\p{Z}\p{Cc}\p{Cf}\p{P}\p{S}";

/// Java's `Character.SPACE_SEPARATOR`.
fn is_space(unit: u16) -> bool {
    matches!(unit, 0x20 | 0xA0 | 0x1680 | 0x2000..=0x200A | 0x202F | 0x205F | 0x3000)
}

#[cfg(test)]
mod tests {
    use super::super::{japanese, korean};

    /// Writes the tokens of the lines `ja<TAB>text` or `ko<TAB>text` of the file `ANALYZE_IN`
    /// to `ANALYZE_OUT` as `term|increment|start|end` with UTF-16 offsets, to compare the
    /// analyzers with Lucene on a corpus.
    #[test]
    #[ignore = "needs a corpus"]
    fn analyze_a_corpus_with_dictionaries() {
        let input = std::fs::read_to_string(std::env::var("ANALYZE_IN").unwrap()).unwrap();
        let mut out = String::new();
        for line in input.lines() {
            let (language, text) = line.split_once('\t').unwrap();
            let tokens = if language == "ja" { japanese::analyze(text).tokens } else { korean::analyze(text).tokens };
            let utf16 = |byte: usize| text.get(..byte).unwrap().encode_utf16().count();
            let rendered = tokens.iter().map(|t| format!("{}|{}|{}|{}", t.term, t.position_increment, utf16(t.start), utf16(t.end)));
            out.push_str(&rendered.collect::<Vec<_>>().join("\t"));
            out.push('\n');
        }
        std::fs::write(std::env::var("ANALYZE_OUT").unwrap(), out).unwrap();
    }
}
