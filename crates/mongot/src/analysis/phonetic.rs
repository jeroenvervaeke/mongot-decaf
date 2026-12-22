//! Lucene's phonetic filters: `DaitchMokotoffSoundexFilter` and `DoubleMetaphoneFilter`. The
//! Daitch-Mokotoff encoder is the one of commons-codec, on its own rules file; the Double
//! Metaphone encoder is the `rphonetic` crate, which gives the same codes.

use std::collections::HashMap;
use std::sync::LazyLock;

use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory};

use super::filters::Step;

/// `DaitchMokotoffSoundexFilter`: the codes of a token are stacked on it, behind the token
/// itself when it is kept. An empty token passes.
pub(crate) fn daitch_mokotoff(include_original: bool) -> Step {
    Step::terms(move |token| {
        let original = (include_original || token.term.is_empty()).then(|| token.term.clone());
        let codes = if token.term.is_empty() { Vec::new() } else { soundex(&token.term) };
        original.into_iter().chain(codes).collect()
    })
}

/// `DoubleMetaphoneFilter`: the primary code and the alternate one when it differs. A token
/// that is its own primary code, or has no code, stays alone.
pub(crate) fn double_metaphone(include_original: bool, max_code_length: usize) -> Step {
    let encoder = rphonetic::DoubleMetaphone::new(Some(max_code_length));
    Step::terms(move |token| {
        // commons-codec trims what Java calls white space, and has no code for what is left empty.
        let value = token.term.trim_matches(|c: char| c <= ' ');
        let codes = if value.is_empty() { None } else { Some(encoder.double_metaphone(value)) };
        let (primary, alternate) = codes.map(|codes| (codes.primary(), codes.alternate())).unwrap_or_default();
        let own_code = primary == token.term;
        let alternate = Some(alternate).filter(|alternate| !alternate.is_empty() && *alternate != primary && !own_code);
        let primary = Some(primary).filter(|primary| !primary.is_empty() && !own_code);
        let coded = primary.is_some() || alternate.is_some();
        let original = (include_original || !coded).then(|| token.term.clone());
        original.into_iter().chain(primary).chain(alternate).collect()
    })
}

/// The longest code of commons-codec's `DaitchMokotoffSoundex`.
const MAX_LENGTH: usize = 6;

/// One line of the rules file: what a pattern is written as at the start of a word, before a
/// vowel and elsewhere. Each is a list of alternatives.
struct Rule {
    pattern: Vec<char>,
    at_start: Vec<&'static str>,
    before_vowel: Vec<&'static str>,
    default: Vec<&'static str>,
}

#[derive(Default)]
struct Rules {
    /// The rules by the first letter of their pattern, the longest pattern first.
    by_letter: HashMap<char, Vec<Rule>>,
    foldings: HashMap<char, char>,
}

static RULES: LazyLock<Rules> = LazyLock::new(|| {
    let mut rules = Rules::default();
    let mut in_comment = false;
    for line in include_str!("../../resources/phonetic/dmrules.txt").lines() {
        if in_comment {
            in_comment = !line.ends_with("*/");
            continue;
        }
        if line.starts_with("/*") {
            in_comment = true;
            continue;
        }
        let line = line.split("//").next().unwrap_or_default().trim();
        let unquoted = |part: &'static str| {
            let open = part.strip_prefix('"').unwrap_or(part);
            open.strip_suffix('"').unwrap_or(open)
        };
        let alternatives = |part: &'static str| unquoted(part).split('|').collect::<Vec<_>>();
        let mut letters = line.chars();
        match (line.split_once('='), line.split_whitespace().collect::<Vec<_>>().as_slice()) {
            (Some(_), _) => {
                if let (Some(from), Some('='), Some(to)) = (letters.next(), letters.next(), letters.next()) {
                    rules.foldings.insert(from, to);
                }
            }
            (None, [pattern, at_start, before_vowel, default]) => {
                let pattern: Vec<char> = unquoted(pattern).chars().collect();
                let Some(first) = pattern.first().copied() else { continue };
                let rule = Rule {
                    pattern,
                    at_start: alternatives(at_start),
                    before_vowel: alternatives(before_vowel),
                    default: alternatives(default),
                };
                rules.by_letter.entry(first).or_default().push(rule);
            }
            _ => {}
        }
    }
    for of_letter in rules.by_letter.values_mut() {
        of_letter.sort_by_key(|rule| std::cmp::Reverse(rule.pattern.len()));
    }
    rules
});

/// `DaitchMokotoffSoundex.soundex` with branching: every code of a word, in the order
/// commons-codec gives them.
fn soundex(source: &str) -> Vec<String> {
    let rules = &*RULES;
    // Java looks at UTF-16 units, so a character outside the basic plane is no letter.
    let letters = source.chars().filter(|c| c.len_utf16() == 1 && c.general_category_group() == GeneralCategoryGroup::Letter);
    let input: Vec<char> = letters.filter_map(|c| c.to_lowercase().next()).map(|c| rules.foldings.get(&c).copied().unwrap_or(c)).collect();
    // A branch is the code so far and the last replacement written or skipped.
    let mut branches: Vec<(String, Option<&str>)> = vec![(String::new(), None)];
    let mut last: Option<char> = None;
    let mut index = 0;
    while let Some(letter) = input.get(index).copied() {
        let context = input.get(index..).unwrap_or_default();
        let Some(of_letter) = rules.by_letter.get(&letter) else {
            index += 1;
            continue;
        };
        if let Some(rule) = of_letter.iter().find(|rule| context.starts_with(&rule.pattern)) {
            let vowel = context.get(rule.pattern.len()).is_some_and(|next| "aeiou".contains(*next));
            let replacements = match (last, vowel) {
                (None, _) => &rule.at_start,
                (_, true) => &rule.before_vowel,
                (_, false) => &rule.default,
            };
            let force = matches!((last, letter), (Some('m'), 'n') | (Some('n'), 'm'));
            let mut next: Vec<(String, Option<&str>)> = Vec::new();
            for (code, last_replacement) in &branches {
                for replacement in replacements {
                    let mut code = code.clone();
                    if (last_replacement.is_none_or(|last| !last.ends_with(replacement)) || force) && code.len() < MAX_LENGTH {
                        code.push_str(replacement);
                        code.truncate(MAX_LENGTH);
                    }
                    // Branches with the same code are one, the first of them.
                    if !next.iter().any(|(other, _)| *other == code) {
                        next.push((code, Some(*replacement)));
                    }
                }
            }
            branches = next;
            index += rule.pattern.len() - 1;
        }
        last = Some(letter);
        index += 1;
    }
    branches.into_iter().map(|(code, _)| format!("{code:0<MAX_LENGTH$}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::Token;

    fn codes(step: &Step, term: &str) -> Vec<(String, u32)> {
        let token = Token { term: term.to_owned(), position_increment: 1, ..Token::default() };
        step.apply(vec![token].into()).tokens.into_iter().map(|token| (token.term, token.position_increment)).collect()
    }

    /// Outputs of Lucene's filters.
    #[rstest::rstest]
    #[case(daitch_mokotoff(true), "absey--act", &[("absey--act", 1), ("074143", 0), ("074153", 0)])]
    #[case(daitch_mokotoff(true), "aĄb", &[("aĄb", 1), ("070000", 0), ("067000", 0)])]
    #[case(daitch_mokotoff(false), "absey--act", &[("074143", 1), ("074153", 0)])]
    #[case(daitch_mokotoff(false), "123", &[("000000", 1)])]
    #[case(double_metaphone(true, 4), "Smith", &[("Smith", 1), ("SM0", 0), ("XMT", 0)])]
    #[case(double_metaphone(false, 4), "Smith", &[("SM0", 1), ("XMT", 0)])]
    #[case(double_metaphone(false, 4), "Jose", &[("HS", 1)])]
    #[case(double_metaphone(true, 4), "J", &[("J", 1)])]
    #[case(double_metaphone(false, 4), "123", &[("123", 1)])]
    fn a_token_gets_the_codes_lucene_gives(#[case] step: Step, #[case] term: &str, #[case] expected: &[(&str, u32)]) {
        let expected: Vec<_> = expected.iter().map(|(code, increment)| ((*code).to_owned(), *increment)).collect();
        assert_eq!(codes(&step, term), expected);
    }

    /// A development aid: applies the filter named in the `filter<TAB>tokenizer<TAB>text` lines of
    /// the file `PHONETIC_IN` and writes `term|increment|start|end` to `PHONETIC_OUT`.
    #[test]
    #[ignore = "needs a corpus"]
    fn encode_a_corpus_phonetically() {
        use crate::analysis::tokenize;

        let input = std::fs::read_to_string(std::env::var("PHONETIC_IN").unwrap()).unwrap();
        let steps = [
            ("dm+", daitch_mokotoff(true)),
            ("dm", daitch_mokotoff(false)),
            ("m+", double_metaphone(true, 4)),
            ("m6", double_metaphone(false, 6)),
        ];
        let mut out = String::new();
        for line in input.lines() {
            let mut fields = line.splitn(3, '\t');
            let (filter, tokenizer, text) = (fields.next().unwrap(), fields.next().unwrap(), fields.next().unwrap());
            let step = &steps.iter().find(|(name, _)| *name == filter).unwrap().1;
            let units = |byte: usize| text.get(..byte).map_or(0, |before| before.encode_utf16().count());
            let tokens = step.apply(tokenize::tokenize(&tokenize::stock(tokenizer), None, text).into()).tokens;
            let rendered: Vec<String> =
                tokens.iter().map(|t| format!("{}|{}|{}|{}", t.term, t.position_increment, units(t.start), units(t.end))).collect();
            out.push_str(&rendered.join("\t"));
            out.push('\n');
        }
        std::fs::write(std::env::var("PHONETIC_OUT").unwrap(), out).unwrap();
    }
}
