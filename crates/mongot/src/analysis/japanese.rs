//! `lucene.kuromoji`: Lucene's `JapaneseAnalyzer` with its defaults, on Lucene's build of the
//! mecab-ipadic dictionary. The tokenizer runs in search mode, which prefers the parts of a
//! long compound over the compound.

use std::collections::HashSet;
use std::sync::LazyLock;

use super::Token;
use super::filters::{Stream, lowercase};
use super::lattice::{self, Arrival, Input, Kind, Language, Lattice, Lexicon, Word, lexicon};

/// The tokens of a text.
pub fn analyze(text: &str) -> Stream {
    let japanese = &*JAPANESE;
    let (units, offsets) = fold_width(text);
    let offset = |unit: usize| offsets.get(unit).copied().unwrap_or(text.len());
    let mut tokens = Vec::new();
    let mut removed = 0;
    for morpheme in lattice::tokenize(japanese, &units) {
        let surface = units.get(morpheme.start..morpheme.end).unwrap_or_default();
        let term = String::from_utf16_lossy(&japanese.base_form(morpheme.word, surface));
        if japanese.stop_tags.contains(japanese.tag(morpheme.word)) || japanese.stop_words.contains(&lowercase(&term)) {
            removed += 1;
            continue;
        }
        let term = lowercase(stem_katakana(&term));
        tokens.push(Token {
            term,
            position_increment: 1 + removed,
            start: offset(morpheme.start),
            end: offset(morpheme.end),
            position_length: 1,
            keyword: false,
        });
        removed = 0;
    }
    Stream { tokens, end_gap: removed, ..Stream::default() }
}

struct Japanese {
    lexicon: Lexicon,
    /// The part of speech of each left id, for known and for unknown entries.
    known_tags: Vec<String>,
    unknown_tags: Vec<String>,
    stop_tags: HashSet<&'static str>,
    stop_words: HashSet<String>,
    punctuation: Vec<bool>,
}

/// A word of the cheapest path, in UTF-16 units of the tokenized text.
struct Morpheme {
    word: Word,
    start: usize,
    end: usize,
}

static JAPANESE: LazyLock<Japanese> = LazyLock::new(|| {
    let lines = |file: &'static str| super::rules::lines(file).map(str::trim).filter(|line| !line.is_empty());
    Japanese {
        lexicon: lexicon!("kuromoji"),
        known_tags: tags(include_bytes!("../../resources/kuromoji/TokenInfoDictionary$posDict.dat")),
        unknown_tags: tags(include_bytes!("../../resources/kuromoji/UnknownDictionary$posDict.dat")),
        stop_tags: lines(include_str!("../../resources/kuromoji/stoptags.txt")).collect(),
        stop_words: lines(include_str!("../../resources/kuromoji/stopwords.txt")).map(lowercase).collect(),
        punctuation: lattice::class(lattice::PUNCTUATION),
    }
});

/// The parts of speech of a `posDict` file. Each comes with an inflection type and form.
fn tags(file: &[u8]) -> Vec<String> {
    let mut input = Input::new(file);
    let count = input.vint();
    let tag = |_| {
        let tag = input.string();
        input.string();
        input.string();
        tag
    };
    (0..count).map(tag).collect()
}

/// `SEARCH_MODE_KANJI_LENGTH` and `SEARCH_MODE_OTHER_LENGTH`: longer words are penalized, by
/// `SEARCH_MODE_KANJI_PENALTY` or `SEARCH_MODE_OTHER_PENALTY` for each character more.
const KANJI: (usize, i32) = (2, 3000);
const OTHER: (usize, i32) = (7, 1700);
/// The character classes `KANJI` and `KANJINUMERIC`.
const KANJI_CLASSES: [u8; 2] = [10, 11];
/// `MAX_UNKNOWN_WORD_LENGTH`.
const LONGEST_UNKNOWN_WORD: usize = 1024;

impl Language for Japanese {
    type Token = Morpheme;
    const SKIPS_SPACE: bool = false;

    fn lexicon(&self) -> &Lexicon {
        &self.lexicon
    }

    fn ids(&self, word: Word) -> (u16, u16, i32) {
        let entries = self.entries(word.kind);
        let id = entries.short(word.id) >> 3;
        (id, id, i32::from(entries.short(word.id + 2).cast_signed()))
    }

    fn penalty(&self, text: &[u16], from: usize, length: usize) -> i32 {
        let word = text.get(from..from + length).unwrap_or_default();
        let over = |(limit, penalty): (usize, i32)| i32::try_from(length.saturating_sub(limit)).unwrap_or(0) * penalty;
        let kanji = word.iter().all(|unit| KANJI_CLASSES.contains(&self.lexicon.unknown.class(*unit)));
        if kanji { over(KANJI) } else { over(OTHER) }
    }

    fn unknown_run(&self, text: &[u16], at: usize) -> (u8, usize) {
        let mut units = text.get(at..).unwrap_or_default().iter().copied();
        let Some(first) = units.next() else { return (0, 1) };
        let class = self.lexicon.unknown.class(first);
        let same = |unit: &u16| self.lexicon.unknown.class(*unit) == class && self.punctuation(*unit) == self.punctuation(first);
        let more = if self.lexicon.unknown.groups(first) { units.take(LONGEST_UNKNOWN_WORD - 1).take_while(same).count() } else { 0 };
        (class, 1 + more)
    }

    /// `ViterbiNBest.backtrace` in search mode without compound tokens: a penalized word is
    /// replaced by the cheapest other way through its stretch, if that costs no more than the
    /// penalty.
    fn backtrace(&self, lattice: &mut Lattice<Self>, end: usize, index: usize) -> Vec<Morpheme> {
        let mut morphemes = Vec::new();
        let (mut at, mut index) = (end, index);
        // The start of the word being replaced by its parts, and the left id of the word after.
        let mut replaced: Option<usize> = None;
        let mut next_left: Option<u16> = None;
        while at > lattice.backtraced {
            let Some(mut arrival) = lattice.positions.get(at).and_then(|position| position.get(index)).copied() else { break };
            let penalty = self.penalty(lattice.text, arrival.back, at - arrival.back);
            if replaced.is_none() && penalty > 0 {
                let to_next = |arrival: &Arrival| next_left.map_or(0, |left| self.lexicon.costs.get(self.ids(arrival.word).1, left));
                let limit = arrival.cost + penalty + to_next(&arrival);
                rescore(self, lattice, arrival.back, at, arrival.back_index);
                let others = lattice.positions.get(at).map(Vec::as_slice).unwrap_or_default();
                let cheapest = others.iter().min_by_key(|other| other.cost + to_next(other));
                if let Some(other) = cheapest.filter(|other| other.cost + to_next(other) <= limit && other.back != arrival.back) {
                    replaced = Some(arrival.back);
                    arrival = *other;
                }
            }
            if replaced.is_some_and(|start| start >= arrival.back) {
                replaced = None;
            }
            if !lattice.text.get(arrival.back).is_some_and(|first| self.punctuation(*first)) {
                morphemes.push(Morpheme { word: arrival.word, start: arrival.back, end: at });
            }
            next_left = Some(self.ids(arrival.word).0);
            (at, index) = (arrival.back, arrival.back_index);
        }
        morphemes
    }
}

/// `pruneAndRescore`: arrives at the positions after `start` up to `end` again, by the words
/// that lie within the stretch only, continuing one arrival at `start` and with the penalties.
fn rescore(japanese: &Japanese, lattice: &mut Lattice<Japanese>, start: usize, end: usize, start_index: usize) {
    let mut words: Vec<Vec<(usize, Word)>> = vec![Vec::new(); end - start];
    for at in (start + 1..=end).rev() {
        let arrivals = lattice.positions.get_mut(at).map(std::mem::take).unwrap_or_default();
        for arrival in arrivals.iter().filter(|arrival| arrival.back >= start) {
            words.get_mut(arrival.back - start).into_iter().for_each(|from| from.push((at, arrival.word)));
        }
    }
    let Some(first) = lattice.positions.get(start).and_then(|position| position.get(start_index)).copied() else { return };
    let right = if start == 0 { 0 } else { japanese.ids(first.word).1 };
    for (at, words) in (start..end).zip(words) {
        for (to, word) in words {
            if at == start {
                let (left, word_right, word_cost) = japanese.ids(word);
                let cost = first.cost + word_cost + japanese.lexicon.costs.get(right, left) + japanese.penalty(lattice.text, at, to - at);
                lattice.arrive(to, Arrival { cost, right: word_right, back: at, back_index: start_index, start: at, word });
            } else if lattice.positions.get(at).is_some_and(|position| !position.is_empty()) {
                lattice.add(at, at, to, word, true);
            }
        }
    }
}

impl Japanese {
    fn punctuation(&self, unit: u16) -> bool {
        self.punctuation.get(usize::from(unit)).copied().unwrap_or(false)
    }

    /// The part of speech of a word.
    fn tag(&self, word: Word) -> &str {
        let tags = match word.kind {
            Kind::Known => &self.known_tags,
            Kind::Unknown => &self.unknown_tags,
        };
        tags.get(usize::from(self.ids(word).0)).map_or("", String::as_str)
    }

    /// The dictionary form of an inflected word (`getBaseForm`): a prefix of the surface and
    /// a stored suffix. Other words stay as they are.
    fn base_form(&self, word: Word, surface: &[u16]) -> Vec<u16> {
        /// `HAS_BASEFORM`.
        const INFLECTED: u16 = 1;
        let entries = self.entries(word.kind);
        if entries.short(word.id) & INFLECTED == 0 {
            return surface.to_vec();
        }
        let lengths = entries.byte(word.id + 4);
        let prefix = surface.get(..usize::from(lengths >> 4)).unwrap_or(surface);
        [prefix, &entries.string(word.id + 5, usize::from(lengths & 0xF))].concat()
    }
}

/// `JapaneseKatakanaStemFilter`: a katakana word of four characters or more loses a final
/// prolonged sound mark.
fn stem_katakana(term: &str) -> &str {
    let katakana = term.chars().all(|c| ('\u{30A0}'..='\u{30FF}').contains(&c));
    let stem = term.strip_suffix('\u{30FC}').filter(|_| katakana && term.chars().count() >= 4);
    stem.unwrap_or(term)
}

/// `CJKWidthCharFilter`: full width Latin becomes Latin, half width katakana becomes katakana
/// and takes a voiced sound mark after it into the character. Returns the text in UTF-16 and
/// the byte in the original text where each unit starts.
fn fold_width(text: &str) -> (Vec<u16>, Vec<usize>) {
    /// Katakana for U+FF65 to U+FF9F.
    const KATAKANA: &str = "・ヲァィゥェォャュョッーアイウエオカキクケコサシスセソタチツテトナニヌネノハヒフヘホマミムメモヤユヨラリルレロワン\u{3099}\u{309A}";
    /// What the voiced and the semi-voiced mark add to a katakana from U+30A6 on.
    const VOICED: [u8; 88] = [
        78, 0, 0, 0, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 0, 1, 0, 1, 0, 1, 0, 0, 0, 0, 0, 0, 1, 0,
        0, 1, 0, 0, 1, 0, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 8, 8, 8, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        1,
    ];
    const SEMI_VOICED: [usize; 5] = [41, 44, 47, 50, 53];
    let voiced = |c: char, mark: char| {
        let index = usize::try_from(u32::from(c).wrapping_sub(0x30A6)).unwrap_or(usize::MAX);
        let added = if mark == '\u{FF9F}' { 2 * u8::from(SEMI_VOICED.contains(&index)) } else { VOICED.get(index).copied().unwrap_or(0) };
        char::from_u32(u32::from(c) + u32::from(added)).filter(|_| added > 0)
    };
    let mut folded: Vec<(char, usize)> = Vec::new();
    // A character takes one mark only.
    let mut marked = true;
    for (offset, c) in text.char_indices() {
        let combined = folded.last().filter(|_| !marked && matches!(c, '\u{FF9E}' | '\u{FF9F}')).and_then(|(last, _)| voiced(*last, c));
        marked = combined.is_some();
        match (combined, folded.last_mut()) {
            (Some(combined), Some((last, _))) => *last = combined,
            _ => folded.push((fold(c, KATAKANA), offset)),
        }
    }
    let units = folded.iter().flat_map(|(c, offset)| c.encode_utf16(&mut [0; 2]).iter().map(|unit| (*unit, *offset)).collect::<Vec<_>>());
    let (units, mut offsets): (Vec<u16>, Vec<usize>) = units.unzip();
    offsets.push(text.len());
    (units, offsets)
}

fn fold(c: char, katakana: &str) -> char {
    let code = u32::from(c);
    match c {
        '\u{FF01}'..='\u{FF5E}' => char::from_u32(code - 0xFEE0).unwrap_or(c),
        '\u{FF65}'..='\u{FF9F}' => katakana.chars().nth(usize::try_from(code - 0xFF65).unwrap_or(0)).unwrap_or(c),
        _ => c,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terms(text: &str) -> Vec<(String, u32, usize, usize)> {
        analyze(text).tokens.into_iter().map(|t| (t.term, t.position_increment, t.start, t.end)).collect()
    }

    #[test]
    fn a_sentence_becomes_base_forms_without_particles() {
        let expected = [("関西", 1, 0, 6), ("国際", 1, 6, 12), ("空港", 1, 12, 18), ("行く", 2, 21, 27)];
        let expected: Vec<_> = expected.into_iter().map(|(term, increment, start, end)| (term.to_owned(), increment, start, end)).collect();
        assert_eq!(terms("関西国際空港に行った"), expected);
    }

    #[rstest::rstest]
    #[case("ｶﾞｰﾄﾞ", "ガード")]
    #[case("Ｌｕｃｅｎｅ", "lucene")]
    #[case("コンピューター", "コンピューター")]
    fn widths_are_folded_and_the_mark_is_stemmed(#[case] text: &str, #[case] expected: &str) {
        let tokens = analyze(text).tokens;
        let stemmed = stem_katakana(expected);
        assert_eq!(tokens.iter().map(|t| t.term.as_str()).collect::<Vec<_>>(), [stemmed]);
        assert_eq!(tokens.first().map(|t| (t.start, t.end)), Some((0, text.len())));
    }
}
