//! Lucene's `SmartChineseAnalyzer` (`lucene.smartcn`): sentences are cut into the most likely
//! words by a hidden Markov model over Lucene's own word and word-pair dictionaries.

use std::collections::HashSet;
use std::sync::LazyLock;

use super::dictionary::Words;
use super::filters::Stream;
use super::{Token, Units, stem, tokenize};

/// The tokens of `SmartChineseAnalyzer`: the words, stemmed as English, without stop words.
pub fn analyze(text: &str) -> Stream {
    let mut tokens = Vec::new();
    let mut gap = 0;
    for mut token in tokenize(text) {
        token.term = stem::porter(&token.term);
        if STOP_WORDS.contains(token.term.as_str()) {
            gap += 1;
        } else {
            token.position_increment = 1 + std::mem::take(&mut gap);
            tokens.push(token);
        }
    }
    Stream { tokens, end_gap: gap, ..Stream::default() }
}

/// The tokens of `HMMChineseTokenizer`: every word, number and punctuation mark of the text.
/// Punctuation is the term `,`.
pub fn tokenize(text: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    for (at, sentence) in tokenize::sentences(text) {
        let offsets = Units::of(sentence);
        for (term, start, end) in segment(&sentence.encode_utf16().collect::<Vec<u16>>()) {
            tokens.push(Token {
                term,
                position_increment: 1,
                start: at + offsets.byte(start),
                end: at + offsets.byte(end),
                position_length: 1,
                keyword: false,
            });
        }
    }
    tokens
}

/// `Utility.MAX_FREQUENCE`.
const MAX_FREQUENCY: f64 = 2_159_997.0;

/// `WordDictionary`: the words with how often each occurs.
static WORDS: LazyLock<Words> = LazyLock::new(|| Words::new(include_bytes!("../../resources/smartcn/words.fst")));

/// `BigramDictionary`: how often one word follows another, by the hash of the pair.
static PAIRS: LazyLock<Words> = LazyLock::new(|| Words::new(include_bytes!("../../resources/smartcn/pairs.fst")));

/// The words `SmartChineseAnalyzer` removes: punctuation only. A line that starts with `//` is
/// a comment.
static STOP_WORDS: LazyLock<HashSet<&str>> = LazyLock::new(|| {
    let lines = include_str!("../../resources/smartcn/stopwords.txt").lines().filter(|line| !line.starts_with("//"));
    // The ideographic space is a word of the list, so only what Java's `trim` removes goes.
    lines.map(|line| line.trim_matches(|c| c <= ' ')).filter(|word| !word.is_empty()).collect()
});

#[derive(Clone, Copy, PartialEq)]
enum Class {
    Delimiter,
    Letter,
    Digit,
    Hanzi,
    Space,
    WideLetter,
    WideDigit,
    Other,
    Surrogate,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Edge,
    Chinese,
    Text,
    Number,
    Delimiter,
    WideText,
    WideNumber,
}

/// A candidate word of a sentence. `start` and `end` count UTF-16 units from one before the
/// sentence, where the start marker stands.
struct Candidate {
    /// The word as the dictionaries know it: text and numbers are a marker word.
    word: Vec<u16>,
    start: usize,
    end: usize,
    kind: Kind,
    frequency: u32,
}

/// The words of a sentence with their UTF-16 offsets in it (`WordSegmenter.segmentSentence`).
fn segment(sentence: &[u16]) -> Vec<(String, usize, usize)> {
    let graph = candidates(sentence);
    let path = shortest_path(&graph).unwrap_or_default();
    let words = path.iter().filter(|candidate| candidate.kind != Kind::Edge);
    let written = |candidate: &Candidate| sentence.get(candidate.start - 1..candidate.end - 1).unwrap_or_default().to_vec();
    let narrow = |unit: u16| if unit >= 0xFF10 { unit - 0xFEE0 } else { unit };
    let lower = |unit: u16| if (0x41..=0x5A).contains(&unit) { unit + 0x20 } else { unit };
    let term = |candidate: &Candidate| match candidate.kind {
        Kind::Number => written(candidate),
        Kind::Text => written(candidate).into_iter().map(lower).collect(),
        Kind::WideText | Kind::WideNumber => written(candidate).into_iter().map(|unit| lower(narrow(unit))).collect(),
        Kind::Delimiter => vec![u16::from(b',')],
        Kind::Chinese | Kind::Edge => candidate.word.clone(),
    };
    words.map(|candidate| (String::from_utf16_lossy(&term(candidate)), candidate.start - 1, candidate.end - 1)).collect()
}

/// Every word that can start at each place of the sentence (`HHMMSegmenter.createSegGraph`),
/// between a start and an end marker.
fn candidates(sentence: &[u16]) -> Vec<Vec<Candidate>> {
    let classes: Vec<Class> = sentence.iter().map(|unit| class(*unit)).collect();
    let class_at = |at: usize| classes.get(at).copied();
    let run = |from: usize, of: [Class; 2]| {
        (from..sentence.len()).find(|at| class_at(*at).is_none_or(|class| !of.contains(&class))).unwrap_or(sentence.len())
    };
    // Marker words stand for the start of a sentence, its end, a run of letters and a run of digits.
    let marked = |marker: &str, start: usize, end: usize, kind: Kind| Candidate {
        word: marker.encode_utf16().collect(),
        start,
        end,
        kind,
        frequency: frequency(WORDS.get(marker)),
    };
    let mut graph: Vec<Vec<Candidate>> = std::iter::repeat_with(Vec::new).take(sentence.len() + 2).collect();
    let mut add = |candidate: Candidate| {
        if let Some(list) = graph.get_mut(candidate.start) {
            list.push(candidate);
        }
    };
    add(marked("始##始", 0, 1, Kind::Edge));
    let mut at = 0;
    while let (Some(class), Some(unit)) = (class_at(at), sentence.get(at).copied()) {
        let next = match class {
            Class::Space => at + 1,
            Class::Surrogate => {
                let pair = (0xD800..0xDC00).contains(&unit) && sentence.get(at + 1).is_some_and(|low| (0xDC00..0xE000).contains(low));
                let end = at + 1 + usize::from(pair);
                let word = sentence.get(at..end).unwrap_or_default().to_vec();
                add(Candidate { word, start: at + 1, end: end + 1, kind: Kind::Chinese, frequency: 0 });
                end
            }
            Class::Hanzi => {
                // The character alone, and longer words as long as some word starts with what was
                // read. Spaces inside a word are skipped.
                let (mut walk, mut word, mut end) = (WORDS.walk(), Vec::new(), at);
                while let Some(more) = sentence.get(end).filter(|_| class_at(end) == Some(Class::Hanzi)) {
                    walk = walk.and_then(|walk| walk.step(char::from_u32(u32::from(*more))?));
                    word.push(*more);
                    end += 1;
                    let known = walk.as_ref().and_then(|walk| walk.number());
                    if word.len() == 1 || known.is_some() {
                        let (word, frequency) = (word.clone(), frequency(known));
                        add(Candidate { word, start: at + 1, end: end + 1, kind: Kind::Chinese, frequency });
                    }
                    if walk.is_none() {
                        break;
                    }
                    end = run(end, [Class::Space, Class::Space]);
                }
                at + 1
            }
            Class::Letter | Class::WideLetter => {
                let end = run(at, [Class::Letter, Class::WideLetter]);
                let wide = classes.get(at..end).is_some_and(|run| run.contains(&Class::WideLetter));
                add(marked("未##串", at + 1, end + 1, if wide { Kind::WideText } else { Kind::Text }));
                end
            }
            Class::Digit | Class::WideDigit => {
                let end = run(at, [Class::Digit, Class::WideDigit]);
                let wide = classes.get(at..end).is_some_and(|run| run.contains(&Class::WideDigit));
                add(marked("未##数", at + 1, end + 1, if wide { Kind::WideNumber } else { Kind::Number }));
                end
            }
            Class::Delimiter => {
                // `Utility.MAX_FREQUENCE` as an integer.
                add(Candidate { word: vec![unit], start: at + 1, end: at + 2, kind: Kind::Delimiter, frequency: 2_159_997 });
                at + 1
            }
            Class::Other => {
                add(marked("未##串", at + 1, at + 2, Kind::Text));
                at + 1
            }
        };
        at = next;
    }
    add(marked("末##末", sentence.len() + 1, sentence.len() + 2, Kind::Edge));
    graph
}

/// The number of an entry, 0 for no entry.
fn frequency(entry: Option<usize>) -> u32 {
    entry.and_then(|frequency| u32::try_from(frequency).ok()).unwrap_or(0)
}

/// The most likely sequence of candidates from the start marker to the end marker
/// (`BiSegGraph`): each pair of neighbours costs the negative logarithm of its smoothed
/// probability. `None` when some candidate cannot be reached, which the graph does not produce.
fn shortest_path(graph: &[Vec<Candidate>]) -> Option<Vec<&Candidate>> {
    let order: Vec<&Candidate> = graph.iter().flatten().collect();
    let first: Vec<usize> = graph.iter().scan(0, |total, list| Some(std::mem::replace(total, *total + list.len()))).collect();
    let numbered = |start: usize| Some((*first.get(start)?..).zip(graph.get(start)?));
    let mut incoming: Vec<Vec<(usize, f64)>> = vec![Vec::new(); order.len()];
    for start in 0..graph.len().saturating_sub(1) {
        for (from, left) in numbered(start)? {
            let Some(next) = (left.end..graph.len()).find(|next| graph.get(*next).is_some_and(|list| !list.is_empty())) else { break };
            for (to, right) in numbered(next)? {
                let pair = [left.word.as_slice(), &[u16::from(b'@')], &right.word].concat();
                let pair_frequency = f64::from(frequency(PAIRS.get(pair_id(&pair).to_be_bytes())));
                let (smooth, tiny, frequency) = (0.1, 1.0 / MAX_FREQUENCY, f64::from(left.frequency));
                let likelihood = smooth * (1.0 + frequency) / MAX_FREQUENCY
                    + (1.0 - smooth) * ((1.0 - tiny) * pair_frequency / (1.0 + frequency) + tiny);
                incoming.get_mut(to)?.push((from, -likelihood.ln()));
            }
        }
    }
    // The best way to reach each candidate: its total cost and the candidate before it.
    let mut best: Vec<(f64, usize)> = vec![(0.0, 0)];
    for edges in incoming.iter().skip(1) {
        let mut least: Option<(f64, usize)> = None;
        for (from, cost) in edges {
            let total = best.get(*from)?.0 + cost;
            if least.is_none_or(|(least, _)| total < least) {
                least = Some((total, *from));
            }
        }
        best.push(least?);
    }
    let mut path = vec![order.last().copied()?];
    let mut current = best.len() - 1;
    while current != 0 {
        current = best.get(current)?.1;
        path.push(order.get(current).copied()?);
    }
    path.reverse();
    Some(path)
}

/// `AbstractDictionary.hash1` of a word pair, the key of the pair dictionary: FNV-1 over the low
/// and the high byte of every UTF-16 unit.
fn pair_id(pair: &[u16]) -> i64 {
    let bytes = pair.iter().flat_map(|unit| [unit & 0xFF, unit >> 8]);
    bytes.fold(0xcbf2_9ce4_8422_2325_u64.cast_signed(), |hash, byte| (hash ^ i64::from(byte)).wrapping_mul(1_099_511_628_211))
}

/// `Utility.getCharType`.
fn class(unit: u16) -> Class {
    match unit {
        0xD800..=0xDFFF => Class::Surrogate,
        0x4E00..=0x9FA5 => Class::Hanzi,
        0x41..=0x5A | 0x61..=0x7A => Class::Letter,
        0x30..=0x39 => Class::Digit,
        0x20 | 0x09 | 0x0D | 0x0A | 0x3000 => Class::Space,
        0x21..=0xBB | 0x2010..=0x2642 | 0x3001..=0x301E => Class::Delimiter,
        0xFF21..=0xFF3A | 0xFF41..=0xFF5A => Class::WideLetter,
        0xFF10..=0xFF19 => Class::WideDigit,
        0xFE30..=0xFF63 => Class::Delimiter,
        _ => Class::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terms(tokens: Vec<Token>) -> Vec<String> {
        tokens.into_iter().map(|token| format!("{}@{}:{}-{}", token.term, token.position_increment, token.start, token.end)).collect()
    }

    #[test]
    fn a_sentence_is_cut_into_dictionary_words() {
        let expected = ["我@1:0-3", "是@1:3-6", "中国@1:6-12", "人@1:12-15"];
        assert_eq!(terms(analyze("我是中国人").tokens), expected);
    }

    #[test]
    fn punctuation_leaves_a_gap_and_latin_text_is_narrowed_lowered_and_stemmed() {
        let expected = ["购买@1:0-6", "了@1:6-9", "道具@1:9-15", "run@2:18-25", "ab@1:26-32", "12@1:32-38", "😀@1:38-42"];
        assert_eq!(terms(analyze("购买了道具。Running ＡＢ１２😀").tokens), expected);
    }

    #[test]
    fn spaces_inside_a_word_are_skipped() {
        assert_eq!(terms(tokenize("中 国，人")), ["中国@1:0-7", ",@1:7-10", "人@1:10-13"]);
    }

    /// A full buffer of 1024 UTF-16 units ends after its last line end, or else where it is full.
    #[rstest::rstest]
    #[case(format!("{}中国", "a".repeat(1023)), &["中", "国"])]
    #[case(format!("{}\n中国", "a".repeat(1022)), &["中国"])]
    fn a_long_text_is_read_in_buffers(#[case] text: String, #[case] last: &[&str]) {
        let terms: Vec<String> = tokenize(&text).into_iter().skip(1).map(|token| token.term).collect();
        assert_eq!(terms, last);
    }

    /// Development aid: analyzes every line of the file `SMARTCN_IN` and writes the tokens as
    /// `term|increment|start|end` with UTF-16 offsets to `SMARTCN_OUT`, to compare with Lucene.
    #[test]
    #[ignore = "needs a corpus"]
    fn analyze_a_corpus() {
        let text = std::fs::read_to_string(std::env::var("SMARTCN_IN").unwrap()).unwrap();
        let utf16 = |line: &str, byte: usize| line.get(..byte).unwrap().encode_utf16().count();
        let tokens = |line: &str| {
            let token = |token: Token| {
                format!("{}|{}|{}|{}", token.term, token.position_increment, utf16(line, token.start), utf16(line, token.end))
            };
            analyze(line).tokens.into_iter().map(token).collect::<Vec<_>>().join("\t")
        };
        let lines = text.lines().map(tokens);
        std::fs::write(std::env::var("SMARTCN_OUT").unwrap(), lines.collect::<Vec<_>>().join("\n") + "\n").unwrap();
    }
}
