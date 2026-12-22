//! Lucene's `KStemmer` (Bob Krovetz' KStem): endings are removed only as far as a dictionary of
//! head words allows. `resources/kstem/endings.txt` has the rules for the endings.

use std::collections::HashMap;
use std::sync::LazyLock;

/// `KStemFilter`: the stem of a term of 3 to 49 lowercase ASCII letters, and other terms as
/// they are.
pub(crate) fn stem(term: &str) -> String {
    if !(3..50).contains(&term.len()) {
        return term.to_owned();
    }
    if let Some(entry) = DICTIONARY.get(term) {
        return entry.root.unwrap_or(term).to_owned();
    }
    if !term.bytes().all(|byte| byte.is_ascii_lowercase()) {
        return term.to_owned();
    }
    let mut word = Word { letters: term.to_owned(), entry: None };
    for step in STEPS.iter() {
        word.apply(step);
        if word.entry.is_some() {
            break;
        }
    }
    word.entry.and_then(|entry| entry.root).map_or(word.letters, str::to_owned)
}

/// What the dictionary says of a word: its root when that is another word, and whether it is
/// one of the words whose final `e` is no reason to keep an `e` (`exceptionWords`).
struct Entry {
    root: Option<&'static str>,
    exception: bool,
}

static DICTIONARY: LazyLock<HashMap<&'static str, Entry>> = LazyLock::new(|| {
    let exceptions = include_str!("../../resources/kstem/exceptions.txt").lines();
    let exceptions = exceptions.map(|word| (word, Entry { root: Some(word), exception: true }));
    let conflations = include_str!("../../resources/kstem/conflations.txt").lines().filter_map(|line| line.split_once(' '));
    let conflations = conflations.map(|(word, root)| (word, Entry { root: Some(root), exception: false }));
    let words = include_str!("../../resources/kstem/words.txt").lines().map(|word| (word, Entry { root: None, exception: false }));
    let mut dictionary = HashMap::new();
    for (word, entry) in exceptions.chain(conflations).chain(words) {
        dictionary.entry(word).or_insert(entry);
    }
    dictionary
});

static STEPS: LazyLock<Vec<Vec<Line>>> = LazyLock::new(|| {
    let lines = super::rules::lines(include_str!("../../resources/kstem/endings.txt"));
    lines.collect::<Vec<_>>().split(|line| *line == "--").map(|step| step.iter().map(|line| Line::parse(line)).collect()).collect()
});

/// A line of the rule file.
enum Line {
    Known,
    Ending { shortest: usize, context: &'static str, ending: &'static str, tries: Vec<&'static str> },
}

impl Line {
    fn parse(line: &'static str) -> Self {
        let mut words = line.split(' ');
        let condition = words.next().unwrap_or_default();
        let Some((context, ending)) = condition.split_once('+') else { return Self::Known };
        let (shortest, context) = context.split_once(':').unwrap_or(("0", context));
        Self::Ending { shortest: shortest.parse().unwrap_or(0), context, ending, tries: words.collect() }
    }
}

struct Word {
    letters: String,
    /// What the dictionary has for the letters.
    entry: Option<&'static Entry>,
}

impl Word {
    fn apply(&mut self, step: &[Line]) {
        for line in step {
            let Line::Ending { shortest, context, ending, tries } = line else {
                self.is_head_word(self.letters.clone());
                continue;
            };
            if self.letters.len() < *shortest.max(&(ending.len() + 1)) {
                continue;
            }
            let Some(base) = self.letters.strip_suffix(ending).and_then(|stem| stem.strip_suffix(context)) else { continue };
            let base = base.to_owned();
            let _found = tries.iter().any(|letters| match *letters {
                "verb" => self.verb(&base, ending),
                "-" => self.is_word(base.clone()),
                "%" => undoubled(&base).is_some_and(|base| self.is_word(base.to_owned())),
                letters => self.is_word(base.clone() + letters.trim_start_matches('=')),
            });
            return;
        }
    }

    /// Makes `letters` the word and looks it up.
    fn is_word(&mut self, letters: String) -> bool {
        self.entry = DICTIONARY.get(letters.as_str());
        self.letters = letters;
        self.entry.is_some()
    }

    /// `wordInDict`: as `is_word`, not counting the exception words.
    fn is_head_word(&mut self, letters: String) -> bool {
        self.is_word(letters);
        self.entry = self.entry.filter(|entry| !entry.exception);
        self.entry.is_some()
    }

    /// `-ed` and `-ing`. Without a vowel before them the word is taken for an acronym.
    fn verb(&mut self, stem: &str, ending: &str) -> bool {
        if consonants(stem).all(|consonant| consonant) {
            return false;
        }
        if self.is_head_word(format!("{stem}e")) || self.is_word(stem.to_owned()) {
            return true;
        }
        if let Some(single) = undoubled(stem) {
            // The default is to leave the consonant doubled.
            return self.is_word(single.to_owned()) || self.is_word(stem.to_owned());
        }
        // After two consonants no `e` is added: `footstamping` is `footstamp`.
        let after_two = || consonants(stem).skip(stem.len().saturating_sub(2)).filter(|consonant| *consonant).count() == 2;
        self.letters = match ending {
            "ed" if stem.starts_with("un") => format!("{stem}ed"),
            "ing" if after_two() => stem.to_owned(),
            _ => format!("{stem}e"),
        };
        false
    }
}

/// Which letters are consonants. A `y` is one at the start and after a vowel.
fn consonants(letters: &str) -> impl Iterator<Item = bool> {
    letters.bytes().scan(false, |before, letter| {
        *before = match letter {
            b'a' | b'e' | b'i' | b'o' | b'u' => false,
            b'y' => !*before,
            _ => true,
        };
        Some(*before)
    })
}

/// The letters without the last one when that doubles the consonant before it.
fn undoubled(letters: &str) -> Option<&str> {
    let (single, last) = letters.split_at_checked(letters.len().checked_sub(1)?)?;
    (single.ends_with(last) && consonants(letters).last()?).then_some(single)
}

#[cfg(test)]
mod tests {
    /// Stems from Lucene's `KStemFilter`.
    #[rstest::rstest]
    #[case("calories", "calorie")]
    #[case("ponies", "pony")]
    #[case("crosses", "cross")]
    #[case("italians", "italy")]
    #[case("backfilled", "backfill")]
    #[case("microcoding", "microcode")]
    #[case("senior", "senior")]
    #[case("heuristically", "heuristic")]
    #[case("Running", "Running")]
    #[case("naïve", "naïve")]
    #[case("is", "is")]
    fn a_term_gets_the_stem_lucene_gives(#[case] term: &str, #[case] stem: &str) {
        assert_eq!(super::stem(term), stem);
    }

    /// A development aid: stems the words of the file `KSTEM_IN`, one a line, into `KSTEM_OUT`.
    #[test]
    #[ignore = "needs files named by the environment"]
    fn stem_a_word_list() {
        use std::fmt::Write as _;
        let (Ok(input), Ok(output)) = (std::env::var("KSTEM_IN"), std::env::var("KSTEM_OUT")) else { return };
        let mut stems = String::new();
        for word in std::fs::read_to_string(input).unwrap().lines() {
            writeln!(stems, "{}", super::stem(word)).unwrap();
        }
        std::fs::write(output, stems).unwrap();
    }
}
