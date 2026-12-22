//! Lucene's `GreekStemmer`, with its rules in `resources/greek_stemmer.txt`.

use std::sync::LazyLock;

/// `GreekStemFilter`: the stem of a lowercased term without accents. A term of fewer than four
/// UTF-16 units stays as it is.
pub(crate) fn stem(term: &str) -> String {
    // The word keeps its length, as Lucene's buffer does: what a rule takes off stays behind the
    // end, and `keep` moves the end back over it.
    let mut word: Vec<u16> = term.encode_utf16().collect();
    let whole = word.len();
    if whole < 4 {
        return term.to_owned();
    }
    let mut end = whole;
    for rule in RULES.iter() {
        if !rule.unchanged || end == whole {
            end = rule.apply(&mut word, end);
        }
    }
    String::from_utf16_lossy(word.get(..end).unwrap_or_default())
}

static RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    let lines = super::rules::lines(include_str!("../../resources/greek_stemmer.txt"));
    let mut rules: Vec<Rule> = Vec::new();
    for line in lines {
        let (kind, rest) = line.split_once(' ').unwrap_or((line, ""));
        let step = match kind {
            "rule" => {
                rules.push(Rule { unchanged: rest == "unchanged", steps: Vec::new() });
                continue;
            }
            "keep" => Step::keep(rest),
            _ => Some(Step::Cut { endings: rest.split(' ').map(Ending::parse).collect(), only: kind == "only" }),
        };
        if let (Some(rule), Some(step)) = (rules.last_mut(), step) {
            rule.steps.push(step);
        }
    }
    rules
});

struct Rule {
    /// The rule is for words that no rule before it shortened.
    unchanged: bool,
    steps: Vec<Step>,
}

enum Step {
    Cut { endings: Vec<Ending>, only: bool },
    Keep { count: usize, written: Vec<u16>, when: Vec<Condition>, unless: Vec<Condition> },
}

struct Ending {
    text: Vec<u16>,
    /// How much of the end of the text is taken off.
    taken: usize,
    /// What the length of the word is compared with: more than the text, all of it, or any.
    length: std::cmp::Ordering,
}

enum Condition {
    Is(Vec<u16>),
    Ends(Vec<u16>),
    /// Ends with a vowel, which upsilon is or is not.
    Vowel {
        upsilon: bool,
    },
}

impl Rule {
    /// The end of the word after the rule.
    fn apply(&self, word: &mut [u16], mut end: usize) -> usize {
        let mut cut = false;
        for step in &self.steps {
            let left = word.get(..end).unwrap_or_default();
            match step {
                Step::Cut { endings, only } => {
                    let taken = endings.iter().find(|ending| ending.fits(left)).map(|ending| ending.taken);
                    end = end.saturating_sub(taken.unwrap_or(0));
                    cut = taken.is_some();
                    if cut && *only {
                        return end;
                    }
                }
                Step::Keep { count, written, when, unless } => {
                    let holds = |conditions: &[Condition]| conditions.iter().any(|condition| condition.holds(left));
                    if cut && (when.is_empty() || holds(when)) && !holds(unless) {
                        word.iter_mut().skip(end).zip(written).for_each(|(unit, written)| *unit = *written);
                        end = (end + count).min(word.len());
                    }
                }
            }
        }
        end
    }
}

impl Step {
    fn keep(line: &str) -> Option<Self> {
        let mut words = line.split(' ');
        let count = words.next()?.parse().ok()?;
        let (mut written, mut when, mut unless) = (Vec::new(), Vec::new(), Vec::new());
        let mut negated = false;
        let mut kind = "";
        for word in words {
            let conditions = if negated { &mut unless } else { &mut when };
            match (word, kind) {
                ("unless", _) => negated = true,
                ("vowel", _) => conditions.push(Condition::Vowel { upsilon: true }),
                ("vowel-no-y", _) => conditions.push(Condition::Vowel { upsilon: false }),
                ("as" | "if" | "is" | "ends", _) => kind = word,
                (letters, "as") => written = letters.encode_utf16().collect(),
                (list, "is") => conditions.extend(list.split(',').map(|word| Condition::Is(word.encode_utf16().collect()))),
                (list, _) => conditions.extend(list.split(',').map(|word| Condition::Ends(word.encode_utf16().collect()))),
            }
        }
        Some(Self::Keep { count, written, when, unless })
    }
}

impl Ending {
    fn parse(ending: &str) -> Self {
        let (length, ending) = match (ending.strip_prefix('+'), ending.strip_prefix('=')) {
            (Some(ending), _) => (std::cmp::Ordering::Greater, ending),
            (_, Some(ending)) => (std::cmp::Ordering::Equal, ending),
            _ => (std::cmp::Ordering::Less, ending),
        };
        let taken = ending.split_once('|').map_or(ending, |(_, taken)| taken).encode_utf16().count();
        Self { text: ending.replace('|', "").encode_utf16().collect(), taken, length }
    }

    fn fits(&self, word: &[u16]) -> bool {
        let length = word.len().cmp(&self.text.len());
        word.ends_with(&self.text) && (self.length == std::cmp::Ordering::Less || self.length == length)
    }
}

impl Condition {
    fn holds(&self, word: &[u16]) -> bool {
        match self {
            Self::Is(text) => word == text.as_slice(),
            Self::Ends(text) => word.ends_with(text),
            Self::Vowel { upsilon } => {
                let vowels = if *upsilon { "αεηιουω" } else { "αεηιοω" };
                word.last().is_some_and(|last| vowels.encode_utf16().any(|vowel| vowel == *last))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// Stems from Lucene's `GreekStemFilter`.
    #[rstest::rstest]
    #[case("ανθρωποσ", "ανθρωπ")]
    #[case("καθεστωτοσ", "καθεστ")]
    #[case("αρχοντασ", "αρχοντ")]
    #[case("και", "και")]
    fn a_term_gets_the_stem_lucene_gives(#[case] term: &str, #[case] stem: &str) {
        assert_eq!(super::stem(term), stem);
    }

    /// Writes the stem of each line of the file `STEM_IN` to the file `STEM_OUT`, to compare with Lucene.
    #[test]
    #[ignore = "a development aid that needs input files"]
    fn stem_a_word_list() {
        let words = std::fs::read_to_string(std::env::var("STEM_IN").unwrap()).unwrap();
        let stems: Vec<String> = words.lines().map(super::stem).collect();
        std::fs::write(std::env::var("STEM_OUT").unwrap(), stems.join("\n") + "\n").unwrap();
    }
}
