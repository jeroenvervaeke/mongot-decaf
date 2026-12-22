//! Lucene's `CJKAnalyzer`: the standard tokenizer, width folding, lowercasing, and the Han, kana
//! and Hangul tokens as overlapping pairs of characters.

use std::collections::HashSet;
use std::sync::LazyLock;

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::compose;

use super::Token;
use super::filters::{Stream, lowercase};
use super::scanner::{self, Grammar};
use super::stock::stop_words;

/// The tokens of `CJKAnalyzer`.
pub(crate) fn analyze(text: &str) -> Stream {
    let mut pairs = Pairs::default();
    for (start, end, kind) in scanner::typed_tokens(Grammar::Standard, text, 255) {
        let source = text.get(start..end).unwrap_or_default();
        let term = lowercase(&width(source));
        if !CJK_KINDS.contains(&kind) {
            pairs.flush_lone();
            pairs.tokens.push(Token { term, position_increment: 1, position_length: 1, start, end, keyword: false });
            continue;
        }
        if pairs.last_end != start {
            pairs.flush_lone();
            pairs.characters.clear();
            pairs.next = 0;
        }
        // A token that width folding made shorter has no offset for each character.
        let aligned = term.chars().count() == source.chars().count();
        let ends = source.char_indices().map(|(at, c)| (start + at, start + at + c.len_utf8()));
        pairs.characters.extend(term.chars().zip(ends).map(|(c, span)| if aligned { (c, span) } else { (c, (start, end)) }));
        pairs.last_end = end;
        while let Some([(first, (start, _)), (second, (_, end))]) = pairs.characters.get(pairs.next..pairs.next + 2) {
            pairs.tokens.push(Token {
                term: [*first, *second].iter().collect(),
                position_increment: 1,
                start: *start,
                end: *end,
                position_length: 1,
                keyword: false,
            });
            pairs.next += 1;
        }
    }
    pairs.flush_lone();
    let mut gap = 0;
    pairs.tokens.retain_mut(|token| {
        let kept = !STOP_WORDS.contains(&token.term);
        token.position_increment += gap;
        gap = if kept { 0 } else { token.position_increment };
        kept
    });
    Stream { tokens: pairs.tokens, end_gap: gap, ..Stream::default() }
}

/// `CJKWidthFilter`: full-width ASCII becomes ASCII and half-width katakana full width, where a
/// half-width sound mark joins the kana before it when Unicode has that kana.
pub(crate) fn width(term: &str) -> String {
    let mut folded: Vec<char> = Vec::with_capacity(term.len());
    for c in term.chars() {
        let voiced = match (c, folded.last_mut()) {
            ('\u{ff9e}' | '\u{ff9f}', Some(kana @ '\u{30a6}'..='\u{30fd}')) => {
                let mark = if c == '\u{ff9e}' { '\u{3099}' } else { '\u{309a}' };
                compose(*kana, mark).map(|joined| *kana = joined)
            }
            _ => None,
        };
        match c {
            _ if voiced.is_some() => {}
            '\u{ff01}'..='\u{ff5e}' => folded.extend(char::from_u32(u32::from(c) - 0xFEE0)),
            '\u{ff65}'..='\u{ff9f}' => folded.extend(c.nfkc()),
            _ => folded.push(c),
        }
    }
    folded.into_iter().collect()
}

/// The token types that `CJKBigramFilter` pairs up, by the number of their rule in the standard
/// grammar: Hangul, Han, Katakana and Hiragana.
const CJK_KINDS: [i32; 4] = [6, 7, 8, 9];

static STOP_WORDS: LazyLock<HashSet<String>> = LazyLock::new(|| stop_words("cjk").into_iter().collect());

/// The state of `CJKBigramFilter`: the characters of adjacent CJK tokens, each with the bytes
/// it comes from, and how many of them are paired up already.
#[derive(Default)]
struct Pairs {
    characters: Vec<(char, (usize, usize))>,
    next: usize,
    last_end: usize,
    tokens: Vec<Token>,
}

impl Pairs {
    /// A character without a neighbour is a token on its own.
    fn flush_lone(&mut self) {
        if let ([(c, (start, end))], 0) = (self.characters.as_slice(), self.next) {
            self.tokens.push(Token {
                term: c.to_string(),
                position_increment: 1,
                position_length: 1,
                start: *start,
                end: *end,
                keyword: false,
            });
            self.next = 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terms(text: &str) -> Vec<(String, u32)> {
        analyze(text).tokens.into_iter().map(|token| (token.term, token.position_increment)).collect()
    }

    /// Outputs of Lucene's `CJKAnalyzer`.
    #[rstest::rstest]
    #[case("東京都 ＡＢＣ", &[("東京", 1), ("京都", 1), ("abc", 1)])]
    #[case("猫 and 犬", &[("猫", 1), ("犬", 2)])]
    #[case("ｶﾞｰﾄﾞ", &[("ガー", 1), ("ード", 1)])]
    fn cjk_runs_become_pairs(#[case] text: &str, #[case] expected: &[(&str, u32)]) {
        let expected: Vec<_> = expected.iter().map(|(term, increment)| ((*term).to_owned(), *increment)).collect();
        assert_eq!(terms(text), expected);
    }
}
