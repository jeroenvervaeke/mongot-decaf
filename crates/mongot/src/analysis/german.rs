//! Lucene's Snowball stemmer for German. It is the current `german.sbl`, which reads `ae`, `oe`
//! and `ue` as umlauts and keeps `system`; the generated stemmers of `tantivy-stemmers` have an
//! older one.

/// The stem of a word, as `GermanStemmer` gives it.
pub(crate) fn stem(term: &str) -> String {
    let mut word = prelude(term);
    let (r1, r2) = regions(&word, is_vowel);
    step_1(&mut word, r1);
    step_2(&mut word, r1);
    step_3(&mut word, r1, r2);
    // The postlude: the marks of the prelude go, and so do the umlauts.
    let plain = |c: char| match c {
        'Y' => 'y',
        'U' | 'ü' => 'u',
        'ä' => 'a',
        'ö' => 'o',
        other => other,
    };
    word.into_iter().map(plain).collect()
}

fn is_vowel(c: char) -> bool {
    "aeiouyäöü".contains(c)
}

/// A `u` or `y` between vowels is marked as a consonant, then `ß` becomes `ss` and a written-out
/// umlaut the umlaut, but not the `ue` of `qu`.
fn prelude(term: &str) -> Vec<char> {
    let mut letters: Vec<char> = term.chars().collect();
    for at in 1..letters.len().saturating_sub(1) {
        if let Some([before, letter @ ('u' | 'y'), after]) = letters.get_mut(at - 1..=at + 1)
            && is_vowel(*before)
            && is_vowel(*after)
        {
            *letter = letter.to_ascii_uppercase();
        }
    }
    let mut word = Vec::with_capacity(letters.len());
    let mut rest = letters.as_slice();
    while let Some((first, tail)) = rest.split_first() {
        let (written, taken) = match (first, tail.first()) {
            ('ß', _) => (vec!['s', 's'], 1),
            ('a', Some('e')) => (vec!['ä'], 2),
            ('o', Some('e')) => (vec!['ö'], 2),
            ('u', Some('e')) => (vec!['ü'], 2),
            ('q', Some('u')) => (vec!['q', 'u'], 2),
            _ => (vec![*first], 1),
        };
        word.extend(written);
        rest = rest.get(taken..).unwrap_or_default();
    }
    word
}

/// Where the Snowball regions R1 and R2 start: behind the first consonant after a vowel, and the
/// same again from there. R1 leaves at least three letters in front of it.
pub(super) fn regions(word: &[char], is_vowel: fn(char) -> bool) -> (usize, usize) {
    let behind = |from: usize| {
        let vowel = from + word.get(from..)?.iter().position(|c| is_vowel(*c))?;
        Some(vowel + word.get(vowel..)?.iter().position(|c| !is_vowel(*c))? + 1)
    };
    let r1 = behind(0).filter(|_| word.len() >= 3);
    (r1.map_or(word.len(), |r1| r1.max(3)), r1.and_then(behind).unwrap_or(word.len()))
}

/// The longest of `endings` that the word ends with, when it starts in the region.
fn ending<'a>(word: &[char], region: usize, endings: &[&'a str]) -> Option<&'a str> {
    let found = endings.iter().filter(|ending| ends(word, ending)).max_by_key(|ending| ending.len())?;
    (word.len() - found.chars().count() >= region).then_some(*found)
}

pub(super) fn ends(word: &[char], ending: &str) -> bool {
    word.ends_with(&ending.chars().collect::<Vec<_>>())
}

pub(super) fn cut(word: &mut Vec<char>, letters: usize) {
    word.truncate(word.len().saturating_sub(letters));
}

fn step_1(word: &mut Vec<char>, r1: usize) {
    let before = |word: &[char], back: usize| word.len().checked_sub(back + 1).and_then(|at| word.get(at)).copied();
    match ending(word, r1, &["e", "em", "en", "ern", "er", "s", "es"]) {
        Some("em") if !word.get(..word.len() - 2).is_some_and(|stem| ends(stem, "syst")) => cut(word, 2),
        Some(found @ ("ern" | "er")) => cut(word, found.len()),
        Some(found @ ("e" | "en" | "es")) => {
            cut(word, found.len());
            if ends(word, "niss") {
                cut(word, 1);
            }
        }
        Some("s") if before(word, 1).is_some_and(|c| "bdfghklmnrt".contains(c)) => cut(word, 1),
        _ => {}
    }
}

fn step_2(word: &mut Vec<char>, r1: usize) {
    match ending(word, r1, &["en", "er", "st", "est"]) {
        Some(found @ ("en" | "er" | "est")) => cut(word, found.len()),
        // `st` goes behind one of these letters with at least three letters in front of it.
        Some("st") if word.len() >= 6 && word.get(word.len() - 3).is_some_and(|c| "bdfghklmnt".contains(*c)) => cut(word, 2),
        _ => {}
    }
}

fn step_3(word: &mut Vec<char>, r1: usize, r2: usize) {
    match ending(word, r2, &["end", "ig", "ung", "lich", "isch", "ik", "heit", "keit"]) {
        Some(found @ ("end" | "ung")) => {
            cut(word, found.len());
            if ending(word, r2, &["ig"]).is_some() && !ends(word, "eig") {
                cut(word, 2);
            }
        }
        Some(found @ ("ig" | "isch" | "ik")) if !word.get(..word.len() - found.len()).is_some_and(|stem| ends(stem, "e")) => {
            cut(word, found.len());
        }
        Some(found @ ("lich" | "heit")) => {
            cut(word, found.len());
            if ending(word, r1, &["er", "en"]).is_some() {
                cut(word, 2);
            }
        }
        Some("keit") => {
            cut(word, 4);
            if let Some(found) = ending(word, r2, &["ig", "lich"]) {
                cut(word, found.len());
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    /// Stems from Lucene's `GermanStemmer`.
    #[rstest::rstest]
    #[case("Rechtssystem", "Rechtssystem")]
    #[case("System", "Syst")]
    #[case("Betriebssystemen", "Betriebssystem")]
    #[case("häuser", "haus")]
    #[case("haeuser", "haus")]
    #[case("quelle", "quell")]
    #[case("verständlichkeit", "verstand")]
    fn a_word_gets_the_stem_lucene_gives(#[case] word: &str, #[case] stem: &str) {
        assert_eq!(super::stem(word), stem);
    }
}
