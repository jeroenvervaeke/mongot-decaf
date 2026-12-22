//! Light stemmers and normalizers as rule tables: `resources/stemmers.txt` describes the format.

use std::collections::HashMap;

use super::filters::is_letter;

enum Line {
    Min(usize),
    Vowels(String),
    Label,
    Map(HashMap<char, String>),
    Sub(Vec<(String, String)>),
    /// Words, in lower case, that lose so many letters.
    Words(usize, Vec<String>),
    Dedupe,
    Undouble,
    Rules(String, Vec<Rule>),
}

struct Rule {
    /// The pattern is the whole word.
    exact: bool,
    prefix: bool,
    min: usize,
    vowels: Option<usize>,
    pattern: Vec<char>,
    replacement: Vec<char>,
    /// Endings, or whole words when the flag is set, that the rule leaves alone.
    exceptions: Vec<(bool, Vec<char>)>,
}

/// The table `name` as a function on words. An unknown name changes nothing.
pub(crate) fn table(name: &str) -> impl Fn(&str) -> String + Send + Sync + 'static {
    let lines: Vec<Line> = section(include_str!("../../resources/stemmers.txt"), name).map(parse).collect();
    move |word| run(&lines, word.chars().collect()).into_iter().collect()
}

/// The lines of a resource file after the line `== name`, up to the next such line. Lines that
/// start with `#` are comments.
pub(crate) fn section(file: &'static str, name: &str) -> impl Iterator<Item = &'static str> {
    let own = file.lines().skip_while(move |line| line.strip_prefix("== ") != Some(name)).skip(1);
    own.take_while(|line| !line.starts_with("== ")).filter(|line| !line.starts_with('#'))
}

/// The lines of a resource file that are no comments.
pub(crate) fn lines(file: &'static str) -> impl Iterator<Item = &'static str> {
    file.lines().filter(|line| !line.starts_with('#'))
}

fn parse(line: &str) -> Line {
    let (kind, rest) = line.split_once(' ').unwrap_or((line, ""));
    let pairs = || rest.split(' ').filter_map(|pair| pair.split_once('>'));
    match kind {
        "min" => Line::Min(rest.parse().unwrap_or(0)),
        "vowels" => Line::Vowels(rest.to_owned()),
        "---" => Line::Label,
        "words" => {
            let (cut, words) = rest.split_once(' ').unwrap_or((rest, ""));
            Line::Words(cut.parse().unwrap_or(0), words.split(' ').map(str::to_owned).collect())
        }
        "dedupe" => Line::Dedupe,
        "undouble" => Line::Undouble,
        "map" => Line::Map(pairs().flat_map(|(from, to)| from.chars().map(move |c| (c, to.to_owned()))).collect()),
        "sub" => Line::Sub(pairs().map(|(from, to)| (from.to_owned(), to.to_owned())).collect()),
        _ => Line::Rules(kind.to_owned(), pairs().map(|(condition, replacement)| rule(condition, replacement)).collect()),
    }
}

fn rule(condition: &str, replacement: &str) -> Rule {
    let (replacement, exceptions) = replacement.split_once('!').unwrap_or((replacement, ""));
    let exception = |word: &str| (word.starts_with('='), word.trim_start_matches('=').chars().collect());
    let (limits, pattern) = condition.rsplit_once(':').unwrap_or(("", condition));
    let (min, vowels) = limits.split_once('/').unwrap_or((limits, ""));
    Rule {
        exact: condition.starts_with('='),
        prefix: condition.starts_with('^'),
        min: min.trim_start_matches('^').parse().unwrap_or(0),
        vowels: vowels.parse().ok(),
        pattern: pattern.trim_start_matches(['^', '=']).chars().collect(),
        replacement: replacement.chars().collect(),
        exceptions: exceptions.split(',').filter(|word| !word.is_empty()).map(exception).collect(),
    }
}

fn run(lines: &[Line], mut word: Vec<char>) -> Vec<char> {
    let (mut vowels, mut skipping) = ("", false);
    for line in lines {
        match line {
            Line::Label => skipping = false,
            _ if skipping => {}
            Line::Min(min) if units(&word) < *min => return word,
            Line::Min(_) => {}
            Line::Vowels(set) => vowels = set,
            Line::Map(map) => word = word.iter().flat_map(|c| map.get(c).map_or_else(|| vec![*c], |to| to.chars().collect())).collect(),
            Line::Sub(pairs) => {
                let text = pairs.iter().fold(word.iter().collect::<String>(), |text, (from, to)| text.replace(from, to));
                word = text.chars().collect();
            }
            Line::Words(cut, words) => {
                skipping = words.contains(&word.iter().collect::<String>().to_lowercase());
                word.truncate(word.len() - if skipping { *cut } else { 0 });
            }
            Line::Dedupe => word.dedup_by(|next, previous| next == previous && is_letter(*next)),
            Line::Undouble if matches!(word.as_slice(), [.., before, last] if before == last && is_letter(*last)) => {
                word.pop();
            }
            Line::Undouble => {}
            Line::Rules(kind, rules) => loop {
                let (count, before) = (word.iter().filter(|c| vowels.contains(**c)).count(), word.len());
                for rule in rules {
                    if units(&word) >= rule.min && rule.vowels.is_none_or(|more_than| count > more_than) && apply(rule, &mut word) {
                        skipping = kind == "stop";
                        if kind != "each" {
                            break;
                        }
                    }
                }
                if kind != "repeat" || word.len() == before {
                    break;
                }
            },
        }
    }
    word
}

/// The length of a word as Lucene's stemmers count it: in UTF-16 units.
fn units(word: &[char]) -> usize {
    word.iter().map(|c| c.len_utf16()).sum()
}

/// Replaces the end (or the start) of the word when it matches the rule's pattern.
fn apply(rule: &Rule, word: &mut Vec<char>) -> bool {
    let Some(rest) = word.len().checked_sub(rule.pattern.len()).filter(|rest| *rest == 0 || !rule.exact) else { return false };
    let range = if rule.prefix { 0..rule.pattern.len() } else { rest..word.len() };
    let Some(matched) = word.get(range.clone()) else { return false };
    let excepted = |(whole, exception): &(bool, Vec<char>)| if *whole { word == exception } else { word.ends_with(exception) };
    if !matched.iter().zip(&rule.pattern).all(|(c, pattern)| *pattern == '.' || c == pattern) || rule.exceptions.iter().any(excepted) {
        return false;
    }
    let mut copied = matched.iter().zip(&rule.pattern).filter(|(_, pattern)| **pattern == '.').map(|(c, _)| *c);
    let replacement: Vec<char> = rule.replacement.iter().map(|c| if *c == '.' { copied.next().unwrap_or('.') } else { *c }).collect();
    word.splice(range, replacement);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case("spanish", "luces", "luz")]
    #[case("spanish", "gato", "gato")]
    #[case("spanish_plural", "Paris", "Paris")]
    #[case("spanish_plural", "CLUBES", "CLUB")]
    #[case("spanish_plural", "casas", "casa")]
    #[case("bulgarian", "котките", "котк")]
    #[case("arabic", "والكتاب", "كتاب")]
    #[case("latvian", "mājās", "māj")]
    #[case("french", "chevaux", "cheval")]
    #[case("french", "nationalisation", "national")]
    #[case("czech", "hradů", "hrad")]
    #[case("no such table", "word", "word")]
    fn a_table_stems_as_the_lucene_class_it_stands_for(#[case] name: &str, #[case] word: &str, #[case] stem: &str) {
        assert_eq!(table(name)(word), stem);
    }
}
