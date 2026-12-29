//! Lucene's `ThaiTokenizer`: text is cut into words by rules, and each run of Thai letters into
//! the words of a dictionary. The rules are our own: the word breaks of UAX #29, adapted to what
//! the tokenizer of the reference gives for the same text.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

use super::Token;
use super::dictionary::Words;
use super::tokenize::{sentences, token};

/// The tokens of `ThaiTokenizer`.
pub(crate) fn tokenize(text: &str) -> Vec<Token> {
    words(text).into_iter().map(|span| token(text, span)).collect()
}

/// The byte ranges of the tokens in `text`, in order: the words that start with a letter or a
/// digit.
fn words(text: &str) -> Vec<(usize, usize)> {
    let in_text = |(at, sentence): (usize, &str)| {
        sentence_words(sentence).into_iter().map(move |(start, end)| (at + start, at + end)).collect::<Vec<_>>()
    };
    sentences(text).into_iter().flat_map(in_text).collect()
}

/// Words, and everything between them one character at a time.
static PIECES: LazyLock<Option<Regex>> = LazyLock::new(|| {
    // What follows a character belongs to it: the marks and format characters of other scripts.
    let x = r"[\p{Mn}\p{Me}\p{Cf}--[\p{Thai}\u{AD}\u{3099}\u{309A}]]*";
    let thai = r"[\u{E01}-\u{E2E}\u{E30}-\u{E3A}\u{E40}-\u{E44}\u{E47}-\u{E4E}]";
    let (hiragana, katakana, han) =
        (r"[\u{3041}-\u{3094}\u{3099}\u{309A}]", r"[\u{30A1}-\u{30FA}\u{3099}\u{309A}]", r"[\u{3005}\u{4E00}-\u{9FA5}\u{F900}-\u{FA2D}]");
    let letter = format!(r"[\p{{L}}\p{{Mc}}--[{thai}{hiragana}{katakana}{han}]]");
    // Runs of letters and of digits, with one punctuation mark between two of a kind.
    let letters = format!(r#"(?:{letter}{x})+(?:[\p{{Pd}}."'\u{{AD}}\u{{2027}}]{x}(?:{letter}{x})+)*"#);
    let digits = format!(r#"(?:\p{{N}}{x})+(?:[.,"'\u{{66B}}]{x}(?:\p{{N}}{x})+)*"#);
    let before_digits = format!(r"(?:[\#.\p{{Sc}}--¢]{x})?");
    let after_digits = format!(r"[%&¢\u{{66A}}‰‱]{x}");
    let after_letters = format!("[।॥]{x}");
    let pattern = format!(
        r#"(?x) ฯลฯ{x}
        | (?:^{x})? (?:
            (?:{hiragana}{x})+ | (?:{katakana}{x})+ | (?:{han}{x})+
            | (?P<thai>(?:{thai}{x})+) (?: (?P<etc>ฯลฯ{x}) | [ฯๆ]{x} )?
            | {letters} (?:{digits}{letters})* (?:{digits}(?:{after_digits})?|{after_letters})?
            | {before_digits}{digits} (?:{letters}{digits})* (?:{letters}(?:{after_letters})?|{after_digits})?
        )
        | (?s:.){x}"#
    );
    Regex::new(&pattern).ok()
});

fn sentence_words(sentence: &str) -> Vec<(usize, usize)> {
    let mut words = Vec::new();
    for found in PIECES.iter().flat_map(|pieces| pieces.captures_iter(sentence)) {
        let (Some(piece), etc) = (found.get(0), found.name("etc")) else { continue };
        let end = etc.map_or(piece.end(), |etc| etc.start());
        let run = sentence.get(piece.start()..end).unwrap_or_default();
        let next = sentence.get(end..).and_then(|rest| rest.chars().next());
        // One letter alone is not looked up.
        if found.name("thai").is_some() && run.chars().chain(next).filter(|c| is_dictionary_letter(*c)).nth(1).is_some() {
            let cuts = divide(run, next.is_none());
            words.extend(cuts.iter().scan(0, |from, to| Some((piece.start() + std::mem::replace(from, *to), piece.start() + to))));
        } else {
            words.push((piece.start(), end));
        }
        words.extend(etc.map(|etc| (etc.start(), etc.end())));
    }
    words.retain(|(start, end)| sentence.get(*start..*end).is_some_and(starts_a_token));
    words
}

/// `Character.isLetterOrDigit` of the first character.
fn starts_a_token(word: &str) -> bool {
    static LETTER_OR_DIGIT: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^[\p{L}\p{Nd}]").ok());
    LETTER_OR_DIGIT.as_ref().is_some_and(|pattern| pattern.is_match(word))
}

fn is_dictionary_letter(c: char) -> bool {
    is_thai(c) && !matches!(c, 'ฯ' | 'ๅ' | 'ๆ')
}

fn is_thai(c: char) -> bool {
    ('\u{E01}'..='\u{E4E}').contains(&c)
}

/// Whether the dictionary has a word with this character.
fn in_alphabet(c: char) -> bool {
    is_thai(c) && !matches!(c, 'ฃ' | 'ฅ' | '\u{E3B}'..='\u{E3F}' | '\u{E4D}' | '\u{E4E}')
}

/// Where the words of a run of Thai letters end. It looks for dictionary words that follow each
/// other up to the end, and tries long words first. Where that is impossible it keeps the words
/// that got farthest, skips the letter that fits no word and goes on after it, so that such
/// letters are part of the word after them. `last` says that the sentence ends with the run.
fn divide(run: &str, last: bool) -> Vec<usize> {
    let after = |at: usize| at + run.get(at..).and_then(|rest| rest.chars().next()).map_or(1, char::len_utf8);
    let limit = if last { run.char_indices().next_back().map_or(0, |(at, _)| at) } else { run.len() };
    let start = run.find(is_thai).unwrap_or(0);
    let (mut cuts, mut tried) = (Vec::new(), HashSet::new());
    let (mut at, mut farthest) = (start, start);
    while at < run.len() {
        // The words from `at` on, and the other words to try, each after so many of those.
        let (mut path, mut open, mut best) = (Vec::new(), Vec::new(), Vec::new());
        let mut from = at;
        loop {
            let (ends, stop) = word_ends(run, from);
            if ends.last() == Some(&stop) && !run.get(stop..).is_some_and(|rest| rest.starts_with(in_alphabet)) {
                cuts.append(&mut path);
                cuts.push(run.len());
                return cuts;
            }
            if stop.min(limit) > farthest {
                farthest = stop.min(limit);
                best.clone_from(&path);
            }
            open.extend(ends.into_iter().map(|end| (path.len(), end)));
            while open.pop_if(|(_, end)| tried.contains(end)).is_some() {}
            let Some((words, end)) = open.pop() else { break };
            tried.insert(end);
            path.truncate(words);
            path.push(end);
            from = end;
        }
        cuts.append(&mut best);
        at = after(farthest);
        if farthest == start {
            cuts.push(at);
        }
    }
    // The last word takes the letters after it that fit no word.
    cuts.pop();
    cuts.push(run.len());
    cuts
}

static DICTIONARY: LazyLock<Words> = LazyLock::new(|| Words::new(include_bytes!("../../resources/thai/words.fst")));

/// The ends of the words that start at `from`, shortest first, and the place where no longer word
/// matches.
fn word_ends(run: &str, from: usize) -> (Vec<usize>, usize) {
    let (mut ends, mut walk) = (Vec::new(), DICTIONARY.walk());
    for (at, c) in run.char_indices().skip_while(|(at, _)| *at < from) {
        walk = walk.and_then(|walk| walk.step(c));
        let Some(walk) = &walk else { return (ends, at) };
        ends.extend(walk.number().map(|_| at + c.len_utf8()));
    }
    (ends, run.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tokens of Lucene's `ThaiTokenizer` on the JDK of the reference image.
    #[rstest::rstest]
    #[case("การที่ได้ต้องแสดงว่างานดี", &["การ", "ที่", "ได้", "ต้อง", "แสดง", "ว่า", "งาน", "ดี"])]
    #[case("แมว หมา ๑๒๓ cats2 x-ray", &["แมว", "หมา", "๑๒๓", "cats2", "x-ray"])]
    #[case("ภาษาไทย. Hello, world! 😀 ok", &["ภาษา", "ไทย", "Hello", "world", "ok"])]
    #[case("กรุงเทพฯลฯ a'b 3.14% $5 5$ .5 a-1", &["กรุงเทพ", "ฯลฯ", "a'b", "3.14%", "5", "a", "1"])]
    #[case("漢字かなカナ ่ก", &["漢字", "かな", "カナ", "ก"])]
    // Letters that fit no word: they join the next word, and at the end the one before.
    #[case("ลูคัส เซียร์ราลี", &["ลูคัส", "เซียร์รา", "ลี"])]
    #[case("หมาแมวล", &["หมาแมวล"])]
    #[case("", &[])]
    fn text_is_cut_into_the_words_lucene_gives(#[case] text: &str, #[case] expected: &[&str]) {
        let words: Vec<&str> = words(text).into_iter().filter_map(|(start, end)| text.get(start..end)).collect();
        assert_eq!(words, expected);
    }

    /// Development aid: writes the UTF-16 offsets of the tokens of every line of the file
    /// `THAI_IN` to `THAI_OUT`, to compare with Lucene. In a line `\n` and `\r` stand for
    /// line ends.
    #[test]
    #[ignore = "needs THAI_IN and THAI_OUT"]
    fn tokenize_a_corpus() {
        use std::fmt::Write as _;
        let input = std::fs::read_to_string(std::env::var("THAI_IN").unwrap()).unwrap();
        let mut out = String::new();
        for line in input.lines() {
            let text = line.replace("\\n", "\n").replace("\\r", "\r");
            let utf16 = |byte: usize| text.get(..byte).map_or(0, |before| before.encode_utf16().count());
            let tokens: Vec<String> = words(&text).into_iter().map(|(start, end)| format!("{}|{}", utf16(start), utf16(end))).collect();
            writeln!(out, "{}", tokens.join("\t")).unwrap();
        }
        std::fs::write(std::env::var("THAI_OUT").unwrap(), out).unwrap();
    }
}
