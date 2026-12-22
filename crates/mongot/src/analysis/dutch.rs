//! Lucene's Snowball stemmer for Dutch. The generated one of `tantivy-stemmers` places the
//! first region by bytes, so it differs on words with a letter outside ASCII near their start.

use super::german::{cut, ends, regions};

/// The stem of a word, as `DutchStemmer` gives it.
pub(crate) fn stem(term: &str) -> String {
    let mut word = Word { letters: prelude(term), r1: 0, r2: 0, e_found: false };
    (word.r1, word.r2) = regions(&word.letters, is_vowel);
    word.standard_suffix();
    // The postlude takes the marks of the prelude away.
    let plain = |c: char| match c {
        'Y' => 'y',
        'I' => 'i',
        other => other,
    };
    word.letters.into_iter().map(plain).collect()
}

fn is_vowel(c: char) -> bool {
    "aeiouyè".contains(c)
}

/// Accents go, and a `y` at the start or behind a vowel and an `i` between vowels are marked
/// as consonants.
fn prelude(term: &str) -> Vec<char> {
    let plain = |c: char| match c {
        'á' | 'ä' => 'a',
        'é' | 'ë' => 'e',
        'í' | 'ï' => 'i',
        'ó' | 'ö' => 'o',
        'ú' | 'ü' => 'u',
        other => other,
    };
    let mut letters: Vec<char> = term.chars().map(plain).collect();
    if let Some(first @ 'y') = letters.first_mut() {
        *first = 'Y';
    }
    for at in 0..letters.len() {
        let vowel = |index: usize| letters.get(index).is_some_and(|c| is_vowel(*c));
        let marked = match letters.get(at + 1) {
            Some('i') if vowel(at) && vowel(at + 2) => 'I',
            Some('y') if vowel(at) => 'Y',
            _ => continue,
        };
        letters.splice(at + 1..at + 2, [marked]);
    }
    letters
}

struct Word {
    letters: Vec<char>,
    r1: usize,
    r2: usize,
    /// Whether an `e` was taken off the end, which lets `bar` go too.
    e_found: bool,
}

impl Word {
    fn standard_suffix(&mut self) {
        match self.ending(&["heden", "ene", "en", "se", "s"]) {
            Some("heden") if self.within(self.r1, 5) => {
                cut(&mut self.letters, 5);
                self.letters.extend("heid".chars());
            }
            Some(found @ ("ene" | "en")) => self.en_ending(found.len()),
            Some(found @ ("se" | "s"))
                if self.within(self.r1, found.len()) && self.before(found.len()).is_some_and(|c| !is_vowel(c) && c != 'j') =>
            {
                cut(&mut self.letters, found.len());
            }
            _ => {}
        }
        self.e_ending();
        if ends(&self.letters, "heid") && self.within(self.r2, 4) && self.before(4) != Some('c') {
            cut(&mut self.letters, 4);
            if ends(&self.letters, "en") {
                self.en_ending(2);
            }
        }
        match self.ending(&["end", "ing", "ig", "lijk", "baar", "bar"]) {
            Some("end" | "ing") if self.within(self.r2, 3) => {
                cut(&mut self.letters, 3);
                if ends(&self.letters, "ig") && self.within(self.r2, 2) && self.before(2) != Some('e') {
                    cut(&mut self.letters, 2);
                } else {
                    self.undouble();
                }
            }
            Some("ig") if self.within(self.r2, 2) && self.before(2) != Some('e') => cut(&mut self.letters, 2),
            Some("lijk") if self.within(self.r2, 4) => {
                cut(&mut self.letters, 4);
                self.e_ending();
            }
            Some("baar") if self.within(self.r2, 4) => cut(&mut self.letters, 4),
            Some("bar") if self.within(self.r2, 3) && self.e_found => cut(&mut self.letters, 3),
            _ => {}
        }
        // A doubled vowel between consonants becomes one: `maan` is `man`.
        if let [.., before, first, second, last] = self.letters.as_slice()
            && !is_vowel(*last)
            && *last != 'I'
            && first == second
            && "aeou".contains(*first)
            && !is_vowel(*before)
        {
            let at = self.letters.len() - 2;
            self.letters.remove(at);
        }
    }

    /// The longest of `endings` that the word ends with.
    fn ending<'a>(&self, endings: &[&'a str]) -> Option<&'a str> {
        endings.iter().filter(|ending| ends(&self.letters, ending)).max_by_key(|ending| ending.len()).copied()
    }

    /// Whether the last `letters` letters lie in the region.
    fn within(&self, region: usize, letters: usize) -> bool {
        self.letters.len().checked_sub(letters).is_some_and(|start| start >= region)
    }

    /// The letter in front of the last `letters` letters.
    fn before(&self, letters: usize) -> Option<char> {
        self.letters.get(self.letters.len().checked_sub(letters + 1)?).copied()
    }

    fn e_ending(&mut self) {
        self.e_found = false;
        if ends(&self.letters, "e") && self.within(self.r1, 1) && self.before(1).is_some_and(|c| !is_vowel(c)) {
            cut(&mut self.letters, 1);
            self.e_found = true;
            self.undouble();
        }
    }

    fn en_ending(&mut self, letters: usize) {
        let stem = self.letters.get(..self.letters.len() - letters).unwrap_or_default();
        if self.within(self.r1, letters) && self.before(letters).is_some_and(|c| !is_vowel(c)) && !ends(stem, "gem") {
            cut(&mut self.letters, letters);
            self.undouble();
        }
    }

    fn undouble(&mut self) {
        if ["dd", "kk", "tt"].iter().any(|double| ends(&self.letters, double)) {
            cut(&mut self.letters, 1);
        }
    }
}

#[cfg(test)]
mod tests {
    /// Stems from Lucene's `DutchStemmer`.
    #[rstest::rstest]
    #[case("lichamelijkheden", "licham")]
    #[case("opglimpen", "opglimp")]
    #[case("maan", "man")]
    #[case("işe", "işe")]
    #[case("yoghurt", "yoghurt")]
    fn a_word_gets_the_stem_lucene_gives(#[case] word: &str, #[case] stem: &str) {
        assert_eq!(super::stem(word), stem);
    }
}
