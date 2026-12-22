//! `lucene.nori`: Lucene's `KoreanAnalyzer` with its defaults, on Lucene's build of the
//! mecab-ko-dic dictionary. Compounds and inflected words are replaced by their parts.

use std::sync::LazyLock;

use super::filters::{Stream, lowercase};
use super::lattice::{self, Input, Kind, Language, Lattice, Lexicon, Word, lexicon};
use super::{Token, Units};

/// The tokens of a text.
pub fn analyze(text: &str) -> Stream {
    let korean = &*KOREAN;
    let units: Vec<u16> = text.encode_utf16().collect();
    let offsets = Units::of(text);
    let mut tokens = Vec::new();
    let mut removed = 0;
    for piece in lattice::tokenize(korean, &units) {
        if piece.tag.is(STOP_TAGS) {
            removed += 1;
            continue;
        }
        let term = lowercase(&String::from_utf16_lossy(piece.reading.as_ref().unwrap_or(&piece.term)));
        tokens.push(Token {
            term,
            position_increment: 1 + removed,
            start: offsets.byte(piece.start),
            end: offsets.byte(piece.end),
            position_length: 1,
            keyword: false,
        });
        removed = 0;
    }
    Stream { tokens, end_gap: removed, ..Stream::default() }
}

/// A part of speech, as its place in Lucene's `POS.Tag`.
#[derive(Clone, Copy)]
struct Tag(u8);

/// `POS.Tag`, in its order.
const TAGS: &[&str] = &[
    "EP", "EF", "EC", "ETN", "ETM", "IC", "JKS", "JKC", "JKG", "JKO", "JKB", "JKV", "JKQ", "JX", "JC", "MAG", "MAJ", "MM", "NNG", "NNP",
    "NNB", "NNBC", "NP", "NR", "SF", "SH", "SL", "SN", "SP", "SSC", "SSO", "SC", "SY", "SE", "VA", "VCN", "VCP", "VV", "VX", "XPN", "XR",
    "XSA", "XSN", "XSV", "UNKNOWN", "UNA", "NA", "VSV",
];
/// `KoreanPartOfSpeechStopFilter.DEFAULT_STOP_TAGS`: endings, particles, adverbs, affixes and
/// some punctuation.
const STOP_TAGS: &[&str] = &[
    "EP", "EF", "EC", "ETN", "ETM", "IC", "JKS", "JKC", "JKG", "JKO", "JKB", "JKV", "JKQ", "JX", "JC", "MAG", "MAJ", "MM", "SP", "SSC",
    "SSO", "SC", "SE", "XPN", "XSA", "XSN", "XSV", "UNA", "NA", "VSV",
];
/// Endings, particles and suffixes attach to the word before them, so a space before one costs
/// `SPACE_PENALTY` (`Viterbi.computeSpacePenalty`).
const ATTACHED_TAGS: &[&str] =
    &["EP", "EF", "EC", "ETN", "ETM", "JKS", "JKC", "JKG", "JKO", "JKB", "JKV", "JKQ", "JX", "JC", "VCP", "XSA", "XSN", "XSV"];
const SPACE_PENALTY: i32 = 3000;
/// `MAX_UNKNOWN_WORD_LENGTH`.
const LONGEST_UNKNOWN_WORD: usize = 1024;
/// The scripts with characters in the basic plane; `Common` and `Inherited` go with any other.
const SCRIPTS: &str = "Common Inherited Latin Greek Cyrillic Armenian Hebrew Arabic Syriac Thaana Nko Samaritan Mandaic Devanagari Bengali \
    Gurmukhi Gujarati Oriya Tamil Telugu Kannada Malayalam Sinhala Thai Lao Tibetan Myanmar Georgian Hangul Ethiopic Cherokee \
    Canadian_Aboriginal Ogham Runic Tagalog Hanunoo Buhid Tagbanwa Khmer Mongolian Limbu Tai_Le New_Tai_Lue Buginese Tai_Tham Balinese \
    Sundanese Batak Lepcha Ol_Chiki Glagolitic Coptic Tifinagh Braille Han Hiragana Katakana Bopomofo Yi Lisu Vai Bamum Syloti_Nagri \
    Phags_Pa Saurashtra Kayah_Li Rejang Javanese Cham Tai_Viet Meetei_Mayek";

impl Tag {
    fn is(self, tags: &[&str]) -> bool {
        TAGS.get(usize::from(self.0)).is_some_and(|name| tags.contains(name))
    }
}

struct Korean {
    lexicon: Lexicon,
    /// The part of speech of each left id, for known and for unknown entries.
    known_tags: Vec<u8>,
    unknown_tags: Vec<u8>,
    punctuation: Vec<bool>,
    digits: Vec<bool>,
    nonspacing_marks: Vec<bool>,
    /// The place in `SCRIPTS` of the script of each UTF-16 unit, from 1; 0 without a script.
    scripts: Vec<u8>,
}

/// A token of the cheapest path, in UTF-16.
struct Piece {
    term: Vec<u16>,
    start: usize,
    end: usize,
    tag: Tag,
    /// The Hangul reading of a word in Chinese characters.
    reading: Option<Vec<u16>>,
}

/// `POS.Type`: what kind of word a dictionary entry is, in the two lowest bits of its record.
const MORPHEME: u16 = 0;
const COMPOUND: u16 = 1;
const INFLECT: u16 = 2;

static KOREAN: LazyLock<Korean> = LazyLock::new(|| {
    let tags = |file: &'static [u8]| {
        let mut input = Input::new(file);
        let count = input.vint();
        input.bytes.get(..count).unwrap_or_default().to_vec()
    };
    let mut scripts = vec![0; 0x1_0000];
    for (id, name) in (1..).zip(SCRIPTS.split_whitespace()) {
        let members = lattice::class(&format!(r"\p{{{name}}}"));
        scripts.iter_mut().zip(members).filter(|(_, member)| *member).for_each(|(script, _)| *script = id);
    }
    let mut punctuation = lattice::class(lattice::PUNCTUATION);
    // The Hangul letter araea, which the dictionary uses as a middle dot.
    punctuation.get_mut(0x318D).into_iter().for_each(|araea| *araea = true);
    Korean {
        lexicon: lexicon!("nori"),
        known_tags: tags(include_bytes!("../../resources/nori/TokenInfoDictionary$posDict.dat")),
        unknown_tags: tags(include_bytes!("../../resources/nori/UnknownDictionary$posDict.dat")),
        punctuation,
        digits: lattice::class(r"\p{Nd}"),
        nonspacing_marks: lattice::class(r"\p{Mn}"),
        scripts,
    }
});

impl Language for Korean {
    type Token = Piece;
    const SKIPS_SPACE: bool = true;

    fn lexicon(&self) -> &Lexicon {
        &self.lexicon
    }

    fn ids(&self, word: Word) -> (u16, u16, i32) {
        let entries = self.entries(word.kind);
        (entries.short(word.id) >> 2, entries.short(word.id + 2) >> 2, i32::from(entries.short(word.id + 4).cast_signed()))
    }

    fn space_penalty(&self, word: Word, spaces: usize) -> i32 {
        if spaces > 0 && self.tag(word).is(ATTACHED_TAGS) { SPACE_PENALTY } else { 0 }
    }

    /// `Viterbi.processUnknownWord`: a run of one script with its marks, of digits or of
    /// punctuation. A run that starts in no script of its own takes the class of its first
    /// character that has one.
    fn unknown_run(&self, text: &[u16], at: usize) -> (u8, usize) {
        let flag = |flags: &[bool], unit: u16| flags.get(usize::from(unit)).copied().unwrap_or(false);
        let script_of = |unit: u16| self.scripts.get(usize::from(unit)).copied().unwrap_or(0);
        let shared = |script: u8| matches!(script, 1 | 2);
        let mut units = text.get(at..).unwrap_or_default().iter().copied();
        let Some(first) = units.next().filter(|first| self.lexicon.unknown.groups(*first)) else {
            return (text.get(at).map_or(0, |first| self.lexicon.unknown.class(*first)), 1);
        };
        let (mut class, mut script, mut length) = (self.lexicon.unknown.class(first), script_of(first), 1);
        for unit in units.take(LONGEST_UNKNOWN_WORD - 1) {
            let next = script_of(unit);
            let same_script = script == next || shared(script) || shared(next) || flag(&self.nonspacing_marks, unit);
            let same_kind = self.punctuation(unit) == self.punctuation(first) && flag(&self.digits, unit) == flag(&self.digits, first);
            if !(same_script && same_kind && self.lexicon.unknown.groups(unit)) {
                break;
            }
            length += 1;
            if shared(script) && !shared(next) {
                (script, class) = (next, self.lexicon.unknown.class(unit));
            }
        }
        (class, length)
    }

    /// `Viterbi.backtrace` with `DecompoundMode.DISCARD`: a compound gives its parts at their
    /// places, an inflected word gives its morphemes, all at the place of the word.
    fn backtrace(&self, lattice: &mut Lattice<Self>, end: usize, index: usize) -> Vec<Piece> {
        let mut pieces = Vec::new();
        let (mut at, mut index) = (end, index);
        while at > lattice.backtraced {
            let Some(arrival) = lattice.positions.get(at).and_then(|position| position.get(index)).copied() else { break };
            let (word, start) = (arrival.word, arrival.start);
            let surface = lattice.text.get(start..at).unwrap_or_default();
            let kind = self.entries(word.kind).short(word.id) & 3;
            let morphemes = if kind == MORPHEME { Vec::new() } else { self.morphemes(word, surface) };
            let mut part_end = at;
            for (tag, form) in morphemes.iter().rev() {
                let part_start = part_end.saturating_sub(form.len());
                let (from, to) = if kind == COMPOUND { (part_start, part_end) } else { (start, at) };
                pieces.push(Piece { term: form.clone(), start: from, end: to, tag: *tag, reading: None });
                part_end = part_start;
            }
            let punctuation = kind == MORPHEME && surface.first().is_some_and(|first| self.punctuation(*first));
            if morphemes.is_empty() && !punctuation {
                pieces.push(Piece { term: surface.to_vec(), start, end: at, tag: self.tag(word), reading: self.reading(word) });
            }
            (at, index) = (arrival.back, arrival.back_index);
        }
        pieces
    }
}

impl Korean {
    fn punctuation(&self, unit: u16) -> bool {
        self.punctuation.get(usize::from(unit)).copied().unwrap_or(false)
    }

    /// The part of speech a word starts with.
    fn tag(&self, word: Word) -> Tag {
        let tags = match word.kind {
            Kind::Known => &self.known_tags,
            Kind::Unknown => &self.unknown_tags,
        };
        Tag(tags.get(usize::from(self.ids(word).0)).copied().unwrap_or(u8::MAX))
    }

    /// `getReading`: the stored reading of a known word.
    fn reading(&self, word: Word) -> Option<Vec<u16>> {
        /// `HAS_READING`.
        const READING: u16 = 2;
        let entries = &self.lexicon.known.entries;
        let stored = word.kind == Kind::Known && entries.short(word.id + 2) & READING != 0;
        stored.then(|| entries.string(word.id + 7, usize::from(entries.byte(word.id + 6))))
    }

    /// `getMorphemes`: the parts of a known word that is not a single morpheme, each with its
    /// part of speech. The parts of a compound are stretches of the surface; other parts are
    /// stored.
    fn morphemes(&self, word: Word, surface: &[u16]) -> Vec<(Tag, Vec<u16>)> {
        /// `HAS_SINGLE_POS`: every part has the part of speech of the word.
        const SINGLE_TAG: u16 = 1;
        if word.kind == Kind::Unknown {
            return Vec::new();
        }
        let entries = &self.lexicon.known.entries;
        let inflected = entries.short(word.id) & 3 == INFLECT;
        let single = entries.short(word.id + 2) & SINGLE_TAG != 0;
        // Without a single part of speech the record has the one the word ends with first.
        let mut at = word.id + 6 + usize::from(!single);
        let mut rest = surface;
        let mut morphemes = Vec::new();
        for _ in 0..entries.byte(at) {
            let tag = if single { self.tag(word) } else { Tag(entries.byte(at + 1)) };
            at += usize::from(!single);
            let length = usize::from(entries.byte(at + 1));
            let (form, after) = rest.split_at_checked(if inflected { 0 } else { length }).unwrap_or((rest, &[]));
            let stored = entries.string(at + 2, if inflected { length } else { 0 });
            rest = after;
            at += 1 + 2 * stored.len();
            morphemes.push((tag, [form, &stored].concat()));
        }
        morphemes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terms(text: &str) -> Vec<(String, u32, usize, usize)> {
        analyze(text).tokens.into_iter().map(|t| (t.term, t.position_increment, t.start, t.end)).collect()
    }

    #[test]
    fn particles_are_removed_and_compounds_split() {
        let expected = [("가거도", 1, 0, 9), ("항", 1, 9, 12), ("가", 2, 16, 19)];
        let expected: Vec<_> = expected.into_iter().map(|(term, increment, start, end)| (term.to_owned(), increment, start, end)).collect();
        assert_eq!(terms("가거도항에 갔다"), expected);
    }

    #[test]
    fn every_letter_of_the_basic_plane_has_a_script() {
        let letters = lattice::class(r"\p{L}");
        let without = letters.iter().zip(&KOREAN.scripts).filter(|(letter, script)| **letter && **script == 0).count();
        assert_eq!(without, 0);
    }
}
