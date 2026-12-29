//! Lucene's `BrazilianStemmer`, with its suffix lists in `resources/brazilian_stemmer.txt`.

use std::sync::LazyLock;

use super::filters::is_letter;

/// `BrazilianStemFilter`: the stem of a term. The stemmer lowercases, replaces accented letters
/// and drops one punctuation mark at each end first; a term it finds too short or too long stays
/// as it is, and one with anything but letters is returned after those changes only.
pub(crate) fn stem(term: &str) -> String {
    let word = changed(term);
    if !(3..30).contains(&word.iter().map(|c| c.len_utf16()).sum::<usize>()) {
        return term.to_owned();
    }
    // Java tests UTF-16 units, so a character outside the basic plane is no letter.
    if !word.iter().all(|c| is_letter(*c) && c.len_utf16() == 1) {
        return word.into_iter().collect();
    }
    let regions = Regions::of(&word);
    let (step_1, step_2) = &*STEPS;
    let mut stem = word.clone();
    let altered = suffix_step(step_1, &word, &regions, &mut stem) || suffix_step(step_2, &word, &regions, &mut stem);
    // The regions stay those of the whole word: only the stem gets shorter.
    let in_rv = |suffix: &str| regions.rv.is_some_and(|start| ends(word.get(start..).unwrap_or_default(), suffix));
    if altered {
        if in_rv("ci") {
            remove(&mut stem, 'i');
        }
    } else if in_rv("os") {
        stem.truncate(stem.len().saturating_sub(2));
    } else if let Some(vowel) = ['a', 'i', 'o'].into_iter().find(|vowel| in_rv(vowel.encode_utf8(&mut [0; 4]))) {
        remove(&mut stem, vowel);
    }
    if in_rv("e") {
        remove(&mut stem, 'e');
        match () {
            () if in_rv("gue") => remove(&mut stem, 'u'),
            () if in_rv("cie") => remove(&mut stem, 'i'),
            () => {}
        }
    }
    stem.into_iter().collect()
}

static STEPS: LazyLock<(Vec<Suffix>, Vec<Suffix>)> = LazyLock::new(|| {
    let lines = super::rules::lines(include_str!("../../resources/brazilian_stemmer.txt"));
    let mut steps = lines
        .collect::<Vec<_>>()
        .split(|line| *line == "---")
        .map(|step| step.iter().filter_map(|line| Suffix::parse(line)).collect())
        .collect::<Vec<_>>();
    let step_2 = steps.pop().unwrap_or_default();
    (steps.pop().unwrap_or_default(), step_2)
});

/// A line of the suffix lists.
struct Suffix {
    region: Region,
    /// What must precede the suffix, and the suffix.
    preceded: &'static str,
    suffix: &'static str,
    /// `None` leaves the word as it is.
    replacement: Option<&'static str>,
}

#[derive(Clone, Copy)]
enum Region {
    R1,
    R2,
    Rv,
}

/// Where the regions of a word start, for those it has.
struct Regions {
    r1: Option<usize>,
    r2: Option<usize>,
    rv: Option<usize>,
}

impl Suffix {
    fn parse(line: &'static str) -> Option<Self> {
        let mut fields = line.split(' ');
        let region = match fields.next()? {
            "R1" => Region::R1,
            "R2" => Region::R2,
            _ => Region::Rv,
        };
        let suffix = fields.next()?;
        let (preceded, suffix) = suffix.split_once('|').unwrap_or(("", suffix));
        let replacement = fields.next().unwrap_or_default();
        Some(Self { region, preceded, suffix, replacement: (replacement != "=").then_some(replacement) })
    }
}

impl Regions {
    fn of(word: &[char]) -> Self {
        let r1 = r1(word);
        let r2 = r1.and_then(|start| Some(start + self::r1(word.get(start..)?)?));
        Self { r1, r2, rv: rv(word) }
    }
}

/// `changeTerm` and `createCT`.
fn changed(term: &str) -> Vec<char> {
    let plain = |c: char| match c {
        'á' | 'â' | 'ã' => 'a',
        'é' | 'ê' => 'e',
        'í' => 'i',
        'ó' | 'ô' | 'õ' => 'o',
        'ú' | 'ü' => 'u',
        'ç' => 'c',
        'ñ' => 'n',
        other => other,
    };
    let mut word: Vec<char> = term.to_lowercase().chars().map(plain).collect();
    if word.len() >= 2 && word.first().is_some_and(|c| "\"'-,;.?!".contains(*c)) {
        word.remove(0);
    }
    if word.len() >= 2 && word.last().is_some_and(|c| "\"'-,;.?!".contains(*c)) {
        word.pop();
    }
    word
}

/// The first suffix of the list that the word ends with inside its region changes the stem.
fn suffix_step(suffixes: &[Suffix], word: &[char], regions: &Regions, stem: &mut Vec<char>) -> bool {
    let fits = |suffix: &&Suffix| {
        let region = match suffix.region {
            Region::R1 => regions.r1,
            Region::R2 => regions.r2,
            Region::Rv => regions.rv,
        };
        let length = suffix.suffix.chars().count();
        let before = word.len().checked_sub(length).and_then(|start| word.get(..start));
        region.is_some_and(|start| start + length <= word.len())
            && ends(word, suffix.suffix)
            && before.is_some_and(|before| ends(before, suffix.preceded))
    };
    let Some(suffix) = suffixes.iter().find(fits) else { return false };
    if let Some(replacement) = suffix.replacement {
        stem.truncate(stem.len().saturating_sub(suffix.suffix.chars().count()));
        stem.extend(replacement.chars());
    }
    true
}

fn ends(word: &[char], suffix: &str) -> bool {
    word.iter().rev().take(suffix.chars().count()).rev().copied().eq(suffix.chars())
}

fn remove(stem: &mut Vec<char>, last: char) {
    stem.pop_if(|c| *c == last);
}

fn is_vowel(c: &char) -> bool {
    "aeiou".contains(*c)
}

/// `getR1`: what follows the first consonant after a vowel, when that is before the last letter.
fn r1(word: &[char]) -> Option<usize> {
    let last = word.len().checked_sub(1)?;
    let vowel = word.iter().position(is_vowel).filter(|at| *at < last)?;
    let consonant = vowel + word.get(vowel..)?.iter().position(|c| !is_vowel(c))?;
    (consonant < last).then_some(consonant + 1)
}

/// `getRV`.
fn rv(word: &[char]) -> Option<usize> {
    let last = word.len().checked_sub(1)?;
    let after = |wanted: bool| word.iter().skip(2).position(|c| is_vowel(c) == wanted).map(|at| at + 2).filter(|at| *at < last);
    let vowels: Vec<bool> = word.iter().take(2).map(is_vowel).collect();
    let found = match vowels.as_slice() {
        [_, false] if last > 0 => after(true),
        _ => None,
    };
    let found = found.or_else(|| match vowels.as_slice() {
        [true, true] if last > 1 => after(false),
        _ => None,
    });
    found.map(|at| at + 1).or((last > 2).then_some(3))
}

#[cfg(test)]
mod tests {
    /// Stems from Lucene's `BrazilianStemFilter`.
    #[rstest::rstest]
    #[case("boa", "boa")]
    #[case("quilométricas", "quilometr")]
    #[case("são1", "sao1")]
    #[case("eu", "eu")]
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
