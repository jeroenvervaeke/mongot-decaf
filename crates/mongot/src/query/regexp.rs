//! Lucene's regular expressions (`org.apache.lucene.util.automaton.RegExp`) with all of its syntax:
//! next to the usual one, `&` is both, `#` nothing, `@` any text, `<1-9>` a number and `"a.b"` a text.

use crate::engine::Automaton;

/// How deep groups can be nested. The stack of the reference is full between 400 and 700.
const DEEPEST: usize = 500;
/// The most digits a number in `<1-9>` can have. Lucene has no limit but its stack.
const MOST_DIGITS: usize = 500;

/// The automaton of a pattern, not yet deterministic.
pub fn parse(pattern: &str) -> Result<Automaton, String> {
    let mut parser = Parser { characters: pattern.chars().collect(), at: 0, depth: 0, failure: None };
    if pattern.is_empty() {
        return Ok(Automaton::empty_word());
    }
    let automaton = parser.union()?;
    if parser.at < parser.characters.len() {
        return Err(format!("end-of-string expected at position {}", parser.position()));
    }
    parser.failure.map_or(Ok(automaton), Err)
}

struct Parser {
    characters: Vec<char>,
    at: usize,
    depth: usize,
    /// What went wrong in building the automaton. Lucene builds it after it has read the pattern.
    failure: Option<String>,
}

impl Parser {
    fn union(&mut self) -> Result<Automaton, String> {
        let options = self.list(Self::intersection, |parser| parser.take('|'))?;
        Ok(only(options).unwrap_or_else(|options| Automaton::union(&options)))
    }

    fn intersection(&mut self) -> Result<Automaton, String> {
        let mut parts = self.list(Self::concatenation, |parser| parser.take('&'))?.into_iter();
        let first = parts.next().unwrap_or_default();
        Ok(parts.fold(first, |all, part| self.built(all.intersection(&part))))
    }

    fn concatenation(&mut self) -> Result<Automaton, String> {
        let parts = self.list(Self::repetition, |parser| parser.peek().is_some_and(|next| !")|&".contains(next)))?;
        Ok(only(parts).unwrap_or_else(|parts| self.built(Automaton::concatenation(&parts))))
    }

    fn list(
        &mut self,
        item: impl Fn(&mut Self) -> Result<Automaton, String>,
        goes_on: impl Fn(&mut Self) -> bool,
    ) -> Result<Vec<Automaton>, String> {
        let mut items = vec![item(self)?];
        while goes_on(self) {
            items.push(item(self)?);
        }
        Ok(items)
    }

    fn repetition(&mut self) -> Result<Automaton, String> {
        let mut part = self.class()?;
        loop {
            part = if self.take('?') {
                part.optional()
            } else if self.take('*') {
                part.repeated()
            } else if self.take('+') {
                self.built(part.repeated_at_least(1))
            } else if self.take('{') {
                let least = self.number()?.ok_or_else(|| format!("integer expected at position {}", self.position()))?;
                let most = if self.take(',') { self.number()? } else { Some(least) };
                self.expect('}')?;
                match most {
                    Some(most) if most < least => return Err(format!("invalid repetition range(out of order): {least}..{most}")),
                    Some(most) => self.built(part.repeated_between(least, most)),
                    None => self.built(part.repeated_at_least(least)),
                }
            } else {
                return Ok(part);
            };
        }
    }

    fn number(&mut self) -> Result<Option<usize>, String> {
        let digits = self.take_while(|character| character.is_ascii_digit());
        let number = digits.parse::<i32>().ok().and_then(|number| usize::try_from(number).ok());
        if digits.is_empty() { Ok(None) } else { number.map(Some).ok_or_else(|| format!("For input string: \"{digits}\"")) }
    }

    /// `[a-z\d]`, or a part without brackets.
    fn class(&mut self) -> Result<Automaton, String> {
        if !self.take('[') {
            return self.simple();
        }
        let negated = self.take('^');
        let mut ranges = Vec::new();
        while ranges.is_empty() || self.peek().is_some_and(|next| next != ']') {
            let escaped = self.take('\\');
            if escaped && let Some(class) = self.predefined()? {
                ranges.extend_from_slice(class);
                continue;
            }
            let from = if escaped { self.next()? } else { self.character()? };
            let to = if !escaped && self.take('-') { self.character()? } else { from };
            ranges.push((from.into(), to.into()));
        }
        if let Some((from, to)) = ranges.iter().find(|(from, to)| from > to) {
            return Err(format!("invalid range: from ({from}) cannot be > to ({to})"));
        }
        self.expect(']')?;
        Ok(Automaton::one_of(&if negated { others(ranges) } else { ranges }))
    }

    fn simple(&mut self) -> Result<Automaton, String> {
        Ok(match self.peek() {
            Some('.') => self.then(Automaton::any_character),
            Some('#') => self.then(Automaton::default),
            Some('@') => self.then(Automaton::any_word),
            Some('"') => {
                self.at += 1;
                let text = self.take_while(|character| character != '"');
                self.expect('"')?;
                Automaton::word(&text)
            }
            Some('(') => {
                self.at += 1;
                if self.take(')') {
                    return Ok(Automaton::empty_word());
                }
                self.depth += 1;
                if self.depth > DEEPEST {
                    return Err(crate::java::NO_MESSAGE.into());
                }
                let group = self.union()?;
                self.depth -= 1;
                self.expect(')')?;
                group
            }
            Some('<') => {
                self.at += 1;
                let text = self.take_while(|character| character != '>');
                self.expect('>')?;
                match text.split_once('-') {
                    Some(bounds) => interval(bounds).ok_or_else(|| format!("interval syntax error at position {}", self.position() - 1))?,
                    None => self.built(Err(format!("'{text}' not found"))),
                }
            }
            _ => {
                if self.take('\\')
                    && let Some(class) = self.predefined()?
                {
                    return Ok(Automaton::one_of(class));
                }
                let character = self.character()?.into();
                Automaton::one_of(&[(character, character)])
            }
        })
    }

    /// The class of characters that a letter after a backslash stands for.
    fn predefined(&mut self) -> Result<Option<&'static [(u32, u32)]>, String> {
        let Some(letter) = self.peek().filter(|next| *next == '\\' || next.is_ascii_alphabetic()) else { return Ok(None) };
        self.at += 1;
        let class = CLASSES.iter().find(|(name, _)| *name == letter).map(|(_, ranges)| *ranges);
        class.map(Some).ok_or_else(|| format!("{BAD_CLASS} \\{}", u32::from(letter)))
    }

    /// One character, which may have a backslash in front.
    fn character(&mut self) -> Result<char, String> {
        self.take('\\');
        self.next()
    }

    fn next(&mut self) -> Result<char, String> {
        let next = self.peek().ok_or("unexpected end-of-string")?;
        self.at += 1;
        Ok(next)
    }

    fn peek(&self) -> Option<char> {
        self.characters.get(self.at).copied()
    }

    fn take(&mut self, wanted: char) -> bool {
        let found = self.peek() == Some(wanted);
        self.at += usize::from(found);
        found
    }

    fn take_while(&mut self, wanted: impl Fn(char) -> bool) -> String {
        let taken: String = self.characters.iter().skip(self.at).copied().take_while(|character| wanted(*character)).collect();
        self.at += taken.chars().count();
        taken
    }

    fn expect(&mut self, wanted: char) -> Result<(), String> {
        if self.take(wanted) {
            return Ok(());
        }
        Err(format!("expected '{wanted}' at position {}", self.position()))
    }

    fn then(&mut self, automaton: fn() -> Automaton) -> Automaton {
        self.at += 1;
        automaton()
    }

    fn built(&mut self, automaton: Result<Automaton, String>) -> Automaton {
        automaton.unwrap_or_else(|failure| {
            self.failure.get_or_insert(failure);
            Automaton::default()
        })
    }

    /// The place in the pattern as Java counts it.
    fn position(&self) -> usize {
        self.characters.iter().take(self.at).map(|character| character.len_utf16()).sum()
    }
}

/// How the message starts about a backslash in front of a letter without a meaning.
pub const BAD_CLASS: &str = "invalid character class";

const LAST: u32 = 0x10_FFFF;

const CLASSES: [(char, &[(u32, u32)]); 7] = [
    ('\\', &[(92, 92)]),
    ('d', &[(48, 57)]),
    ('D', &[(0, 47), (58, LAST)]),
    ('s', &[(9, 10), (13, 13), (32, 32)]),
    ('S', &[(0, 8), (11, 12), (14, 31), (33, LAST)]),
    ('w', &[(48, 57), (65, 90), (95, 95), (97, 122)]),
    ('W', &[(0, 47), (58, 64), (91, 94), (96, 96), (123, LAST)]),
];

/// The item of a list of one, or the list.
fn only(mut items: Vec<Automaton>) -> Result<Automaton, Vec<Automaton>> {
    if items.len() == 1 { items.pop().ok_or(items) } else { Err(items) }
}

/// The characters outside these ranges.
fn others(mut ranges: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    ranges.sort_unstable();
    let (mut others, mut next) = (Vec::new(), 0);
    for (from, to) in ranges {
        if from > next {
            others.push((next, from - 1));
        }
        next = next.max(to + 1);
    }
    others.extend((next <= LAST).then_some((next, LAST)));
    others
}

/// `<1-9>`: the numbers between two. With bounds of the same length, the numbers have that length too.
fn interval((from, to): (&str, &str)) -> Option<Automaton> {
    let [low, high] = [from, to].map(|bound| bound.parse::<i32>().ok().filter(|_| bound.len() <= MOST_DIGITS && !bound.contains('-')));
    let (low, high) = (low?, high?);
    Some(Automaton::numbers(low.min(high), low.max(high), if from.len() == to.len() { from.len() } else { 0 }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::TermPattern;

    #[rstest::rstest]
    #[case::any_text("a@", &["a", "abc"], &["ba"])]
    #[case::both("a.*&.*b", &["ab", "a.b"], &["a", "b"])]
    #[case::a_number("<5-12>", &["5", "12", "007"], &["4", "13", "a"])]
    #[case::a_number_of_two_digits("<01-10>", &["01", "10"], &["1", "001"])]
    #[case::a_text_in_quotes("\"a.b\"c", &["a.bc"], &["axbc"])]
    #[case::nothing("a#", &[], &["a", ""])]
    #[case::anchors_and_tilde_are_plain("^~a$", &["^~a$"], &["a"])]
    #[case::a_negated_class(r"[^\da]+", &["b", "é😀"], &["1", "ba", ""])]
    #[case::repetition("(ab){2,3}", &["abab", "ababab"], &["ab", "abababab"])]
    #[case::an_operator_at_the_start_is_plain("*a|+", &["*a", "+"], &["a"])]
    fn a_pattern_has_the_words_lucene_gives_it(#[case] pattern: &str, #[case] with: &[&str], #[case] without: &[&str]) {
        let terms = parse(pattern).and_then(TermPattern::new).unwrap();
        let found = |words: &[&str]| words.iter().filter(|word| terms.matches(word)).count();
        assert_eq!((found(with), found(without)), (with.len(), 0));
    }

    #[rstest::rstest]
    #[case("a|", "unexpected end-of-string")]
    #[case("😀a)", "end-of-string expected at position 3")]
    #[case("a{3", "expected '}' at position 3")]
    #[case("a{,2}", "integer expected at position 2")]
    #[case("a{2,1}", "invalid repetition range(out of order): 2..1")]
    #[case("a{99999999999}", "For input string: \"99999999999\"")]
    #[case("[c-a]", "invalid range: from (99) cannot be > to (97)")]
    #[case(r"\p", "invalid character class \\112")]
    #[case("<1-2-3>", "interval syntax error at position 6")]
    #[case("<name>", "'name' not found")]
    fn an_invalid_pattern_has_the_error_of_lucene(#[case] pattern: &str, #[case] expected: &str) {
        assert_eq!(parse(pattern), Err(expected.to_owned()));
    }

    #[rstest::rstest]
    #[case("a{2147483647}")]
    #[case("((a{1000}){1000}){1000}")]
    fn a_pattern_that_would_fill_the_memory_is_refused(#[case] pattern: &str) {
        assert!(parse(pattern).is_err());
    }

    /// Takes minutes when the empty strings are joined one by one; Lucene answers at once.
    #[test]
    fn a_pattern_of_many_empty_strings_is_read_at_once() {
        let started = std::time::Instant::now();
        let terms = parse(&"\"".repeat(400_000)).and_then(TermPattern::new).unwrap();
        assert!(terms.matches("") && !terms.matches("a"));
        assert!(started.elapsed() < std::time::Duration::from_secs(10), "{:?}", started.elapsed());
    }

    /// The reference answers with the counts of Lucene's automaton up to 4750 times, and runs out of
    /// memory at 5000; here that is refused as too large.
    #[rstest::rstest]
    #[case(
        1000,
        "Determinizing the automaton would require too much work: Determinizing automaton with 1001 states and 500500 transitions would require more than 10000 effort."
    )]
    #[case(5000, "pattern needs too many states")]
    fn many_optional_characters_are_too_much_work(#[case] count: usize, #[case] message: &str) {
        assert_eq!(parse(&"a?".repeat(count)).and_then(TermPattern::new).err().as_deref(), Some(message));
    }

    #[test]
    fn deep_groups_are_refused() {
        let parsed = |depth: usize| crate::on_command_stack(move || parse(&("(".repeat(depth) + "a" + &")".repeat(depth))).map(drop));
        assert_eq!(parsed(DEEPEST), Ok(()));
        assert_eq!(parsed(DEEPEST + 1), Err("unknown error".to_owned()));
    }
}
