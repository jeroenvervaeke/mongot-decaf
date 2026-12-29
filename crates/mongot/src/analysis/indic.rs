//! Lucene's normalizers for the scripts of India: `IndicNormalizer` and `BengaliNormalizer`.
//! Both work on UTF-16 units in place, and the Bengali one looks at positions it already
//! changed, so they are ported step by step.

use std::sync::LazyLock;

/// `IndicNormalizationFilter`: one spelling for the letters that Unicode lets a script write
/// as one sign or as a sign with a vowel sign or nukta after it.
pub(crate) fn normalize(term: &str) -> String {
    let mut text: Vec<u16> = term.encode_utf16().collect();
    let mut at = 0;
    while let Some(script) = text.get(at).map(|unit| script(*unit)) {
        let offset = |index: usize| text.get(index).and_then(|unit| unit.checked_sub(script?.1));
        let same = |index: usize| text.get(index).map(|unit| self::script(*unit)) == Some(script);
        let (first, second) = (offset(at), offset(at + 1).filter(|_| same(at + 1)));
        let third = if text.get(at + 2) == Some(&ZERO_WIDTH_JOINER) { Some(0xFF) } else { offset(at + 2).filter(|_| same(at + 2)) };
        let fits = |rule: &&Decomposition| {
            script.is_some_and(|(name, _)| rule.scripts.contains(&name))
                && Some(rule.first) == first
                && Some(rule.second) == second
                && rule.third.is_none_or(|unit| Some(unit) == third)
        };
        if let (Some(rule), Some((_, base))) = (DECOMPOSITIONS.iter().find(fits), script) {
            text.splice(at..at + 2 + usize::from(rule.third.is_some()), [base + rule.composed]);
        }
        at += 1;
    }
    String::from_utf16_lossy(&text)
}

/// `BengaliNormalizationFilter`: the spelling rules of "A Double Metaphone encoding for Bangla
/// and its application in spelling checker" (Naushad UzZaman and Mumit Khan).
pub(crate) fn bengali_normalize(term: &str) -> String {
    const VIRAMA: u16 = 0x09CD;
    let mut s: Vec<u16> = term.encode_utf16().collect();
    let mut i: isize = 0;
    // Java's `s[i + by]`: `None` outside the term. The rules never read there.
    let at = |s: &[u16], i: isize, by: isize| usize::try_from(i + by).ok().and_then(|index| s.get(index).copied());
    let set = |s: &mut [u16], i: isize, unit: Option<u16>| {
        if let (Some(place), Some(unit)) = (usize::try_from(i).ok().and_then(|index| s.get_mut(index)), unit) {
            *place = unit;
        }
    };
    let delete = |s: &mut Vec<u16>, i: isize| {
        if let Some(index) = usize::try_from(i).ok().filter(|index| *index < s.len()) {
            s.remove(index);
        }
    };
    while let Some(unit) = at(&s, i, 0) {
        let last = isize::try_from(s.len()).is_ok_and(|length| i == length - 1);
        match unit {
            // Chandrabindu goes.
            0x0981 => {
                delete(&mut s, i);
                i -= 1;
            }
            0x09C0 => set(&mut s, i, Some(0x09BF)),
            0x09C2 => set(&mut s, i, Some(0x09C1)),
            // Khio: ka, hasanta and the sign Lucene checks for.
            0x0995 if at(&s, i, 1) == Some(VIRAMA) && at(&s, i, 2) == Some(0x09BF) => {
                if i == 0 {
                    set(&mut s, i, Some(0x0996));
                    delete(&mut s, i + 2);
                    delete(&mut s, i + 1);
                } else {
                    set(&mut s, i + 1, Some(0x0996));
                    delete(&mut s, i + 2);
                }
            }
            0x0999 => set(&mut s, i, Some(0x0982)),
            // Ja phala.
            0x09AF if i == 2 && at(&s, i, -1) == Some(VIRAMA) => {
                set(&mut s, i - 1, Some(0x09C7));
                if at(&s, i, 1) == Some(0x09BE) {
                    delete(&mut s, i + 1);
                }
                delete(&mut s, i);
                i -= 1;
            }
            0x09AF if at(&s, i, -1) == Some(VIRAMA) => {
                delete(&mut s, i);
                delete(&mut s, i - 1);
                i -= 2;
            }
            // Ba phala.
            0x09AC if at(&s, i, -1) == Some(VIRAMA) => {
                if i == 2 || (i >= 5 && at(&s, i, -3) == Some(VIRAMA)) {
                    delete(&mut s, i);
                    delete(&mut s, i - 1);
                    i -= 2;
                } else if i >= 2 {
                    let before = at(&s, i, -2);
                    set(&mut s, i - 1, before);
                    delete(&mut s, i);
                    i -= 1;
                }
            }
            // Visarga.
            0x0983 if last && s.len() <= 3 => set(&mut s, i, Some(0x09B9)),
            0x0983 if last => delete(&mut s, i),
            0x0983 => {
                let next = at(&s, i, 1);
                set(&mut s, i, next);
            }
            0x09B6 | 0x09B7 => set(&mut s, i, Some(0x09B8)),
            0x09A3 => set(&mut s, i, Some(0x09A8)),
            0x09DC | 0x09DD => set(&mut s, i, Some(0x09B0)),
            0x09CE => set(&mut s, i, Some(0x09A4)),
            _ => {}
        }
        i += 1;
    }
    String::from_utf16_lossy(&s)
}

const ZERO_WIDTH_JOINER: u16 = 0x200D;

/// The Unicode blocks the normalizer knows, by the name the table uses, with their first unit.
const SCRIPTS: [(&str, u16); 9] = [
    ("devanagari", 0x0900),
    ("bengali", 0x0980),
    ("gurmukhi", 0x0A00),
    ("gujarati", 0x0A80),
    ("oriya", 0x0B00),
    ("tamil", 0x0B80),
    ("telugu", 0x0C00),
    ("kannada", 0x0C80),
    ("malayalam", 0x0D00),
];

struct Decomposition {
    first: u16,
    second: u16,
    third: Option<u16>,
    composed: u16,
    scripts: Vec<&'static str>,
}

static DECOMPOSITIONS: LazyLock<Vec<Decomposition>> = LazyLock::new(|| {
    let lines = super::rules::lines(include_str!("../../resources/indic_normalization.txt"));
    let rule = |line: &'static str| {
        let mut fields = line.split(' ');
        let mut unit = || u16::from_str_radix(fields.next()?, 16).ok();
        let (first, second, third, composed) = (unit()?, unit()?, unit(), unit()?);
        Some(Decomposition { first, second, third, composed, scripts: fields.collect() })
    };
    lines.filter_map(rule).collect()
});

fn script(unit: u16) -> Option<(&'static str, u16)> {
    SCRIPTS.into_iter().find(|(_, base)| (*base..base + 0x80).contains(&unit))
}

#[cfg(test)]
mod tests {
    /// Outputs of Lucene's filters.
    #[rstest::rstest]
    #[case("अाॅ", "ऑ")]
    #[case("ऩ", "ऩ")]
    #[case("नऺ", "नऺ")]
    fn indic_letters_get_one_spelling(#[case] term: &str, #[case] normalized: &str) {
        assert_eq!(super::normalize(term), normalized);
    }

    #[rstest::rstest]
    #[case("বাড়ী", "বাড়ি")]
    #[case("চাঁদ", "চাদ")]
    #[case("দুঃখ", "দুখখ")]
    fn bengali_spellings_are_made_one(#[case] term: &str, #[case] normalized: &str) {
        assert_eq!(super::bengali_normalize(term), normalized);
    }
}
