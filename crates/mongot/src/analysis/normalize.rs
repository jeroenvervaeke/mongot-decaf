//! ICU normalizers with their own data: NFKC_Casefold (`ICUNormalizer2CharFilter`) and Lucene's
//! `utr30` foldings (`ICUFoldingFilter`). `resources/normalization/Dump.java` wrote the data
//! from ICU and Lucene; the algorithm is the one of the Unicode standard, as ICU runs it.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use unicode_normalization::char::{canonical_combining_class, compose};

/// A normalizer that ICU composes text with.
#[derive(Clone, Copy)]
pub(crate) enum Form {
    /// Compatibility composition, case folding and removal of characters that do not show.
    NfkcCasefold,
    /// The foldings of Unicode's withdrawn technical report 30: NFKC_Casefold plus accents,
    /// native digits, dingbats and more.
    Utr30,
}

impl Form {
    fn data(self) -> &'static Data {
        match self {
            Self::NfkcCasefold => &NFKC_CASEFOLD,
            Self::Utr30 => &UTR30,
        }
    }
}

/// `Normalizer2.normalize`: every character becomes what the data maps it to, marks are put in
/// canonical order, and pairs the data composes become one character.
pub(crate) fn normalize(form: Form, text: &str) -> String {
    let data = form.data();
    let mut mapped: Vec<char> = Vec::with_capacity(text.len());
    for character in text.chars() {
        match data.mappings.get(&character) {
            Some(mapping) => mapped.extend(mapping),
            None => mapped.push(character),
        }
    }
    // Canonical ordering: marks behind a base are sorted by class, and equal classes keep their order.
    for marks in mapped.chunk_by_mut(|_, next| canonical_combining_class(*next) != 0) {
        marks.sort_by_key(|mark| canonical_combining_class(*mark));
    }
    let mut composed: Vec<char> = Vec::with_capacity(mapped.len());
    let (mut starter, mut last_class) = (None, 0);
    for character in mapped {
        let class = canonical_combining_class(character);
        // A character composes with the base before it unless a mark of its class or higher stands between.
        let reachable = starter.filter(|at: &usize| at + 1 == composed.len() || (last_class != 0 && last_class < class));
        let base = reachable.and_then(|at| composed.get_mut(at));
        if let Some((base, composite)) =
            base.and_then(|base| Some((data.compose(*base, character)?, base))).map(|(composite, base)| (base, composite))
        {
            *base = composite;
            continue;
        }
        if class == 0 {
            starter = Some(composed.len());
        }
        last_class = class;
        composed.push(character);
    }
    composed.into_iter().collect()
}

/// `ICUNormalizer2CharFilter`: the text normalized, cut into the pieces that Lucene's offset
/// corrections tell apart. Each piece comes with the byte of `text` it stands for.
///
/// The filter copies what is normalized already and normalizes what follows up to the next
/// normalization boundary, in turns. Lucene reads 128 units at a time, which can move where a
/// turn starts; that is not followed here.
pub(crate) fn pieces(form: Form, text: &str) -> Vec<(usize, String)> {
    let data = form.data();
    let characters: Vec<(usize, char)> = text.char_indices().collect();
    let byte = |index: usize| characters.get(index).map_or(text.len(), |(at, _)| *at);
    let mut pieces = Vec::new();
    let mut at = 0;
    while at < characters.len() {
        let copied = data.normalized_span(characters.get(at..).unwrap_or_default());
        pieces.extend(characters.iter().skip(at).take(copied).map(|(at, c)| (*at, c.to_string())));
        at += copied;
        let rest = characters.get(at + 1..).unwrap_or_default();
        let end = rest.iter().position(|(_, c)| !data.unbounded_before.contains(c)).map_or(characters.len(), |next| at + 1 + next);
        let segment = text.get(byte(at)..byte(end)).unwrap_or_default();
        let normalized = normalize(form, segment);
        // Lucene corrects offsets behind a segment that changed length, and counts on inside it:
        // a longer result stays on the start of the segment for as long as it is longer.
        let bytes: Vec<usize> = segment.char_indices().flat_map(|(at, c)| std::iter::repeat_n(at, c.len_utf16())).collect();
        let grown = normalized.encode_utf16().count().saturating_sub(bytes.len());
        let mut unit: usize = 0;
        for character in normalized.chars() {
            let source = bytes.get(unit.saturating_sub(grown)).copied().unwrap_or(segment.len());
            pieces.push((byte(at) + source, character.to_string()));
            unit += character.len_utf16();
        }
        at = end;
    }
    pieces
}

static NFKC_CASEFOLD: LazyLock<Data> = LazyLock::new(|| Data::read(include_str!("../../resources/normalization/nfkc_cf.txt")));
static UTR30: LazyLock<Data> = LazyLock::new(|| Data::read(include_str!("../../resources/normalization/utr30.txt")));

#[derive(Default)]
struct Data {
    mappings: HashMap<char, Vec<char>>,
    pairs: HashMap<(char, char), char>,
    /// The characters that some pair has as its second.
    seconds: HashSet<char>,
    /// The characters without a normalization boundary before them: they can change with what
    /// stands in front of them. And those without one after them.
    unbounded_before: HashSet<char>,
    unbounded_after: HashSet<char>,
}

impl Data {
    /// A line is a code point, a tab and what it becomes, or `+`, a tab, two code points and
    /// the one they compose to, or `-` or `~`, a tab and a code point without a boundary before
    /// or after it.
    fn read(file: &str) -> Self {
        let mut data = Self::default();
        for (key, values) in file.lines().filter_map(|line| line.split_once('\t')) {
            let character = |code: &str| u32::from_str_radix(code, 16).ok().and_then(char::from_u32);
            let values: Vec<char> = values.split(' ').filter_map(character).collect();
            match (character(key), values.as_slice()) {
                (Some(from), _) => drop(data.mappings.insert(from, values)),
                (None, [first, second, composite]) => {
                    data.pairs.insert((*first, *second), *composite);
                    data.seconds.insert(*second);
                }
                (None, [unbounded]) if key == "-" => drop(data.unbounded_before.insert(*unbounded)),
                (None, [unbounded]) => drop(data.unbounded_after.insert(*unbounded)),
                _ => {}
            }
        }
        data
    }

    /// `spanQuickCheckYes`: how many of the characters are normalized as they stand, up to a
    /// boundary before the first one that is not or may not be.
    fn normalized_span(&self, characters: &[(usize, char)]) -> usize {
        // Whether a character composes with one before it, and whether it is plain: it stays and
        // nothing joins it from behind.
        let joins = |c: char| matches!(c, '\u{1161}'..='\u{1175}' | '\u{11a8}'..='\u{11c2}') || self.seconds.contains(&c);
        let plain = |c: char| canonical_combining_class(c) == 0 && !self.mappings.contains_key(&c) && !joins(c);
        let after = |c: char| {
            let syllable_without_tail = matches!(c, '\u{ac00}'..='\u{d7a3}') && (u32::from(c) - 0xAC00).is_multiple_of(28);
            !(syllable_without_tail || matches!(c, '\u{1100}'..='\u{1112}') || self.unbounded_after.contains(&c))
        };
        let mut boundary = 0;
        let mut at = 0;
        while let Some((_, c)) = characters.get(at).copied() {
            at += 1;
            if plain(c) {
                continue;
            }
            // The span ends in front of this character, or of the one before when the two can join.
            let before = at.checked_sub(2).and_then(|index| characters.get(index)).map(|(_, before)| *before);
            let joined = self.unbounded_before.contains(&c) && before.is_some_and(|before| !after(before));
            boundary = if at - 1 == boundary { boundary } else { at - 1 - usize::from(joined) };
            // Marks in canonical order that join nothing are normalized; anything else is not.
            let mut mark = c;
            loop {
                if self.mappings.contains_key(&mark) || joins(mark) {
                    return boundary;
                }
                let Some((_, next)) = characters.get(at).copied() else { return characters.len() };
                let (class, next_class) = (canonical_combining_class(mark), canonical_combining_class(next));
                if plain(next) {
                    break;
                }
                if next_class != 0 && class > next_class {
                    return boundary;
                }
                mark = next;
                at += 1;
            }
        }
        characters.len()
    }

    fn compose(&self, first: char, second: char) -> Option<char> {
        // Hangul syllables are not in the data: they compose by the standard's arithmetic.
        let hangul = matches!(first, '\u{1100}'..='\u{1112}' | '\u{ac00}'..='\u{d7a3}');
        self.pairs.get(&(first, second)).copied().or_else(|| compose(first, second).filter(|_| hangul))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Outputs of ICU with the same data.
    #[rstest::rstest]
    #[case(Form::NfkcCasefold, "Ⅷ ﬁ Straße soft\u{ad}hyphen", "viii fi strasse softhyphen")]
    #[case(Form::NfkcCasefold, "e\u{301} 한", "é 한")]
    #[case(Form::Utr30, "Résumé a^b ①", "resume ab 1")]
    fn text_is_normalized_as_icu_does(#[case] form: Form, #[case] text: &str, #[case] normalized: &str) {
        assert_eq!(normalize(form, text), normalized);
    }
}
