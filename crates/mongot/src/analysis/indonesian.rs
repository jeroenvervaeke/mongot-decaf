//! Lucene's `IndonesianStemmer` (Tala's "A Study of Stemming Effects on Information Retrieval in
//! Bahasa Indonesia"), with derivational stemming as `IndonesianAnalyzer` uses it.

/// The stem of a lowercased word. Every rule needs more than two syllables left.
pub(crate) fn stem(term: &str) -> String {
    let text: Vec<char> = term.chars().collect();
    let syllables = text.iter().filter(|c| is_vowel(**c)).count();
    let mut word = Word { text, syllables, removed: Vec::new() };
    let _particle = word.suffix(&["kah", "lah", "pun"], &[]);
    let _pronoun = word.suffix(&["ku", "mu"], &[]) || word.suffix(&["nya"], &[]);
    if word.first_order_prefix() {
        let _prefix = word.derivational_suffix() && word.second_order_prefix();
    } else {
        word.second_order_prefix();
        word.derivational_suffix();
    }
    word.text.into_iter().collect()
}

/// The first-order prefixes in the order they are tried: the prefix, whether a vowel must
/// follow it, the letter that replaces its last one, how many letters go, and what it counts as.
const FIRST_ORDER: [(&str, bool, Option<char>, usize, &str); 14] = [
    ("meng", false, None, 4, "meng"),
    ("meny", true, Some('s'), 3, "meng"),
    ("men", false, None, 3, "meng"),
    ("mem", false, None, 3, "meng"),
    ("me", false, None, 2, "meng"),
    ("peng", false, None, 4, "peng"),
    ("peny", true, Some('s'), 3, "peng"),
    ("peny", false, None, 4, "peng"),
    ("pen", true, Some('t'), 2, "peng"),
    ("pen", false, None, 3, "peng"),
    ("pem", false, None, 3, "peng"),
    ("di", false, None, 2, "di"),
    ("ter", false, None, 3, "ter"),
    ("ke", false, None, 2, "ke"),
];

struct Word {
    text: Vec<char>,
    syllables: usize,
    /// The prefixes taken off so far, which rule out some suffixes.
    removed: Vec<&'static str>,
}

impl Word {
    fn first_order_prefix(&mut self) -> bool {
        let fits = |word: &Self, prefix: &str, vowel: bool| {
            word.starts_with(prefix) && (!vowel || word.text.get(prefix.len()).is_some_and(|c| is_vowel(*c)))
        };
        let rule = FIRST_ORDER.iter().find(|(prefix, vowel, ..)| fits(self, prefix, *vowel));
        match rule {
            Some(&(_, _, replacement, delete, removed)) if self.syllables > 2 => {
                self.remove_prefix(delete, removed);
                if let (Some(first), Some(replacement)) = (self.text.first_mut(), replacement) {
                    *first = replacement;
                }
                true
            }
            _ => false,
        }
    }

    fn second_order_prefix(&mut self) -> bool {
        let at = |index: usize| self.text.get(index).copied();
        let whole = |word: &str| self.text.len() == 7 && self.starts_with(word);
        let be_er = self.starts_with("be") && at(2).is_some_and(|c| !is_vowel(c)) && at(3) == Some('e') && at(4) == Some('r');
        let (delete, removed) = match () {
            () if self.syllables <= 2 => return false,
            () if self.starts_with("ber") || whole("belajar") => (3, "ber"),
            () if be_er => (2, "ber"),
            () if self.starts_with("per") || whole("pelajar") => (3, ""),
            () if self.starts_with("pe") => (2, "pe"),
            () => return false,
        };
        self.remove_prefix(delete, removed);
        true
    }

    fn derivational_suffix(&mut self) -> bool {
        let si = self.text.ends_with(&['s', 'i']);
        self.suffix(&["kan"], &["ke", "peng", "pe"])
            || self.suffix(&["an"], &["di", "meng", "ter"])
            || (!si && self.suffix(&["i"], &["ber", "ke", "peng"]))
    }

    /// Takes the first of `suffixes` the word ends with off, unless one of `unless` was removed.
    fn suffix(&mut self, suffixes: &[&str], unless: &[&str]) -> bool {
        let ends = |suffix: &&str| self.text.ends_with(&suffix.chars().collect::<Vec<_>>());
        let allowed = self.syllables > 2 && !unless.iter().any(|prefix| self.removed.contains(prefix));
        let Some(suffix) = suffixes.iter().find(|suffix| allowed && ends(suffix)) else { return false };
        self.text.truncate(self.text.len() - suffix.len());
        self.syllables -= 1;
        true
    }

    fn starts_with(&self, prefix: &str) -> bool {
        self.text.starts_with(&prefix.chars().collect::<Vec<_>>())
    }

    fn remove_prefix(&mut self, letters: usize, removed: &'static str) {
        self.text.drain(..letters.min(self.text.len()));
        self.removed.push(removed);
        self.syllables -= 1;
    }
}

fn is_vowel(c: char) -> bool {
    "aeiou".contains(c)
}

#[cfg(test)]
mod tests {
    /// Stems from Lucene's `IndonesianStemmer`.
    #[rstest::rstest]
    #[case("mengukur", "ukur")]
    #[case("menyapu", "sapu")]
    #[case("bukukah", "buku")]
    #[case("perjelas", "jelas")]
    #[case("dan", "dan")]
    fn a_word_gets_the_stem_lucene_gives(#[case] word: &str, #[case] stem: &str) {
        assert_eq!(super::stem(word), stem);
    }
}
