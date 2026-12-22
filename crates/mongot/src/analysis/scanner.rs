//! Lucene's `StandardTokenizer` and `UAX29URLEmailTokenizer`: the state machines that JFlex made
//! of their grammars (UAX #29 word breaks of Unicode 9, URLs, e-mail addresses), run as JFlex's
//! generated `getNextToken` runs them. `resources/tokenizer/Dump.java` wrote the tables from Lucene's classes.

use std::sync::LazyLock;

/// A grammar of Lucene with its own state machine.
#[derive(Clone, Copy)]
pub(crate) enum Grammar {
    Standard,
    UrlEmail,
}

/// The byte ranges of the tokens of `text`. A token holds at most `max` UTF-16 units: that is
/// the size Lucene gives the scanner's buffer, and the scanner sees no further than its buffer.
pub(crate) fn tokens(grammar: Grammar, text: &str, max: usize) -> Vec<(usize, usize)> {
    typed_tokens(grammar, text, max).into_iter().map(|(start, end, _)| (start, end)).collect()
}

/// The tokens with the number of the grammar rule that made each, which is its type in Lucene.
pub(crate) fn typed_tokens(grammar: Grammar, text: &str, max: usize) -> Vec<(usize, usize, i32)> {
    let tables = match grammar {
        Grammar::Standard => &*STANDARD,
        Grammar::UrlEmail => &*URL_EMAIL,
    };
    let characters: Vec<(usize, char)> = text.char_indices().collect();
    let byte = |index: usize| characters.get(index).map_or(text.len(), |(at, _)| *at);
    let (mut spans, mut start, mut lexical_state) = (Vec::new(), 0, INITIAL);
    while let Some((action, mut end)) = tables.scan(&characters, start, lexical_state, max) {
        // The actions of the grammars' rules, by their numbers in the generated code.
        match action {
            // No word: the scanner goes on behind it.
            1 => {}
            // A URL that goes on to the end of the input keeps the state for what follows.
            11 => spans.push((byte(start), byte(end), action)),
            // A URL without the character that only showed where it ends.
            12 => {
                end -= 1;
                spans.push((byte(start), byte(end), action));
            }
            // What looked like a URL is read again as words.
            14 => {
                lexical_state = AVOID_BAD_URL;
                continue;
            }
            // A word in front of what would be a bad URL: the six characters the rule fixes.
            15 => {
                end = start + 6;
                spans.push((byte(start), byte(end), action));
            }
            _ => spans.push((byte(start), byte(end), action)),
        }
        if action != 11 && action != 1 {
            lexical_state = INITIAL;
        }
        start = end;
    }
    spans
}

/// The lexical states of the URL grammar, as indexes of the start state table.
const INITIAL: usize = 0;
const AVOID_BAD_URL: usize = 2;

static STANDARD: LazyLock<Tables> = LazyLock::new(|| Tables::read(include_bytes!("../../resources/tokenizer/standard.tables")));
static URL_EMAIL: LazyLock<Tables> = LazyLock::new(|| Tables::read(include_bytes!("../../resources/tokenizer/url_email.tables")));

/// JFlex's tables: `ZZ_LEXSTATE`, `ZZ_CMAP_TOP`, `ZZ_CMAP_BLOCKS`, `ZZ_ACTION`, `ZZ_ROWMAP`,
/// `ZZ_TRANS` and `ZZ_ATTRIBUTE`.
#[derive(Default)]
pub(super) struct Tables {
    start_states: Vec<i32>,
    class_blocks: Vec<i32>,
    classes: Vec<i32>,
    actions: Vec<i32>,
    rows: Vec<i32>,
    transitions: Vec<i32>,
    attributes: Vec<i32>,
}

impl Tables {
    /// Each table is a count, the width of a value in bytes and the values, little-endian.
    pub(super) fn read(mut bytes: &[u8]) -> Self {
        let mut table = || {
            let (count, rest) = bytes.split_first_chunk::<4>()?;
            let (width, rest) = rest.split_first()?;
            let (values, rest) = rest.split_at_checked(usize::try_from(u32::from_le_bytes(*count)).ok()? * usize::from(*width))?;
            bytes = rest;
            let narrow = values.chunks_exact(2).filter_map(|value| Some(i32::from(i16::from_le_bytes(*value.first_chunk()?))));
            let wide = values.chunks_exact(4).filter_map(|value| Some(i32::from_le_bytes(*value.first_chunk()?)));
            Some(if *width == 2 { narrow.collect() } else { wide.collect::<Vec<i32>>() })
        };
        let mut read = || {
            Some(Self {
                start_states: table()?,
                class_blocks: table()?,
                classes: table()?,
                actions: table()?,
                rows: table()?,
                transitions: table()?,
                attributes: table()?,
            })
        };
        read().unwrap_or_default()
    }

    /// One call of `getNextToken`: the action of the longest match from `start` and where the
    /// match ends, or `None` at the end of the input.
    pub(super) fn scan(&self, characters: &[(usize, char)], start: usize, lexical_state: usize, max: usize) -> Option<(i32, usize)> {
        let mut state = *self.start_states.get(lexical_state)?;
        let mut accepted = self.accepting(state).then_some((state, start));
        let (mut current, mut units) = (start, 0);
        // A character that does not fit the buffer any more ends the match as the end of the input does.
        while let Some((_, character)) = characters.get(current).filter(|(_, character)| units + character.len_utf16() <= max) {
            current += 1;
            units += character.len_utf16();
            state = self.get(&self.transitions, self.get(&self.rows, state)? + self.class(*character)?)?;
            if state < 0 {
                break;
            }
            if self.accepting(state) {
                accepted = Some((state, current));
                // The state has no way on.
                if self.get(&self.attributes, state)? & 8 == 8 {
                    break;
                }
            }
        }
        let (state, end) = accepted.filter(|_| current > start)?;
        Some((self.get(&self.actions, state)?, end))
    }

    fn accepting(&self, state: i32) -> bool {
        self.get(&self.attributes, state).is_some_and(|attributes| attributes & 1 == 1)
    }

    /// `zzCMap`: the character class of a code point.
    fn class(&self, character: char) -> Option<i32> {
        let (code, low) = (u32::from(character), u32::from(character) & 255);
        let block = if code == low { 0 } else { self.get(&self.class_blocks, i32::try_from(code >> 8).ok()?)? };
        self.get(&self.classes, block | i32::try_from(low).ok()?)
    }

    fn get(&self, table: &[i32], index: i32) -> Option<i32> {
        table.get(usize::try_from(index).ok()?).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(grammar: Grammar, text: &str, max: usize) -> Vec<&str> {
        tokens(grammar, text, max).into_iter().filter_map(|(start, end)| text.get(start..end)).collect()
    }

    #[rstest::rstest]
    #[case("The quick-brown fox's 3.5 e-mails", &["The", "quick", "brown", "fox's", "3.5", "e", "mails"])]
    #[case("ภาษาไทย 東京 カタカナ 한국어", &["ภาษาไทย", "東", "京", "カタカナ", "한국어"])]
    #[case("Հարավ֊արևելք", &["Հարավ", "արևելք"])]
    fn the_standard_grammar_cuts_at_word_breaks(#[case] text: &str, #[case] expected: &[&str]) {
        assert_eq!(words(Grammar::Standard, text, 255), expected);
    }

    #[rstest::rstest]
    #[case("mail joe@example.com or see https://example.com/a?b=1.", &["mail", "joe@example.com", "or", "see", "https://example.com/a?b=1."])]
    #[case("see https://example.com/a?b=1. Then", &["see", "https://example.com/a?b=1.", "Then"])]
    #[case("example.com is up", &["example.com", "is", "up"])]
    fn the_url_grammar_keeps_urls_and_addresses_whole(#[case] text: &str, #[case] expected: &[&str]) {
        assert_eq!(words(Grammar::UrlEmail, text, 255), expected);
    }

    #[test]
    fn a_word_longer_than_the_buffer_is_cut_into_buffers() {
        assert_eq!(words(Grammar::Standard, "abcdefgh ij", 3), ["abc", "def", "gh", "ij"]);
    }
}
