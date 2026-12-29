//! The sentences of a text as Java's `BreakIterator.getSentenceInstance(Locale.ROOT)` cuts it. The
//! rules are our own: the sentence breaks of UAX #29, adapted to what Java gives for the same text.

use std::sync::LazyLock;

/// The byte offsets of the sentence boundaries of `text`, from its start to its end.
pub fn breaks(text: &str) -> Vec<usize> {
    let Some(rules) = &*RULES else { return vec![0, text.len()] };
    let mut breaks = vec![0];
    let tail = rules.tail.find(text).map_or(text.len(), |tail| tail.start());
    let mut read = 0;
    for found in rules.endings.captures_iter(text).flatten().take_while(|found| found.get(0).is_some_and(|found| found.start() < tail)) {
        breaks.extend(found.name("alone").map(|stop| stop.start()));
        breaks.extend(found.name("alone").or(found.name("end")).map(|end| end.end()));
        read = found.get(0).map_or(read, |found| found.end());
    }
    for found in rules.tail_endings.captures_iter(text.get(tail.max(read)..).unwrap_or_default()) {
        let at = |offset: usize| tail.max(read) + offset;
        breaks.extend(found.name("alone").map(|stop| at(stop.start())));
        breaks.extend(found.get(0).map(|end| at(end.end())));
    }
    breaks.push(text.len());
    breaks.dedup();
    breaks
}

struct Rules {
    /// What ends a sentence (`end`), full stops that do not, and full stops that are a sentence of
    /// their own (`alone`).
    endings: fancy_regex::Regex,
    /// The end of a text from the first full stop on that has no letter, digit or other end of a
    /// sentence behind it, but has other characters.
    tail: regex::Regex,
    /// What ends a sentence there: every full stop is one of its own.
    tail_endings: regex::Regex,
}

static RULES: LazyLock<Option<Rules>> = LazyLock::new(|| {
    // Marks and format characters belong to the character before them.
    let x = r"[\p{Mn}\p{Me}\p{Cf}]*";
    let space = format!(r"(?:[\p{{Zs}}\t\n\r\f\u{{2028}}]{x})");
    let paragraph = format!(r"\u{{2029}}{x}");
    let closing = r"\p{Pe}\p{Pf}";
    let stops = "!?。！？";
    let trail = format!(r#"(?:[.．{closing}"']{x})"#);
    let not_other = format!(r"\p{{L}}\p{{N}}\p{{Z}}\p{{Mn}}\p{{Me}}\p{{Cf}}\t\n\r\f,.．{closing}{stops}");
    let other = format!("(?:[^{not_other}]{x})");
    // After a full stop a sentence starts with a letter behind spaces, after one space only when the
    // letter is not lowercase, or with other characters and then a letter.
    let start = format!(r"(?={other}++\p{{L}})");
    let endings = format!(
        r#"(?x) (?P<end> {paragraph}
            | [।॥]{x} {space}*+
            | [{stops}]{x} (?:[{stops}.．{closing}"']{x})*+ {space}*+ (?:{paragraph})?
            | [.．]{x} (?: {trail}* ["']{x} (?=\p{{L}})
                | {trail}*+ (?: {paragraph} | {start} | {space}++ (?: {paragraph} | {start} | (?=[\p{{L}}--\p{{Ll}}]) )
                    | {space}{space}++ (?=\p{{L}}) ))
        )
        # A single other character behind a quote or two spaces, with no letter after it.
        | (?P<alone>[.．]) (?= {x} (?: {trail}* ["']{x} (?!["']) | {trail}*+ {space}{space}++ ) (?>{other}) (?!{other} | \p{{L}}) )
        | [.．]{x} {trail}*+ {space}*+ {other}*+"#
    );
    // A quote behind the full stop belongs to it.
    let behind = format!(r#"[.．]{x}{trail}*(?:[^"'{not_other}]{x}|{space}+{other})"#);
    let tail = format!(r"(?:{behind}{other}*|[.．]{x}{trail}*{space}*)*{behind}{other}*\z");
    Some(Rules {
        endings: fancy_regex::Regex::new(&endings).ok()?,
        tail: regex::Regex::new(&tail).ok()?,
        tail_endings: regex::Regex::new(&format!("(?P<alone>[.．])|[।॥]{x}{space}*")).ok()?,
    })
});

#[cfg(test)]
mod tests {
    use super::*;

    /// Sentences as Java cuts them.
    #[rstest::rstest]
    #[case("", &[])]
    #[case("Hello. World", &["Hello. ", "World"])]
    #[case("Hello. world, v1.5 etc. 3", &["Hello. world, v1.5 etc. 3"])]
    #[case("好。好！ 好?\u{2029}好", &["好。", "好！ ", "好?\u{2029}", "好"])]
    #[case("a.b c. \"D\" e", &["a.b c. ", "\"D\" e"])]
    #[case("He left... (She)\nstayed.\nOk", &["He left... ", "(She)\nstayed.\n", "Ok"])]
    #[case("one.  two. three", &["one.  ", "two. three"])]
    #[case("x. .- .", &["x. .- ."])]
    #[case("Good.. 😀", &["Good", ".", ".", " 😀"])]
    fn a_text_is_cut_into_the_sentences_java_gives(#[case] text: &str, #[case] expected: &[&str]) {
        let breaks = breaks(text);
        let sentences: Vec<_> = breaks.iter().zip(breaks.iter().skip(1)).filter_map(|(from, to)| text.get(*from..*to)).collect();
        assert_eq!(sentences, expected);
    }

    /// A development aid: writes the UTF-16 offsets of the sentence ends of each line of the file
    /// `SENTENCES_IN` to `SENTENCES_OUT`. In a line `\n`, `\r` and `\p` stand for a line feed, a carriage
    /// return and a paragraph separator.
    #[test]
    #[ignore = "needs files named by the environment"]
    fn cut_a_corpus() {
        let mut out = String::new();
        for line in std::fs::read_to_string(std::env::var("SENTENCES_IN").unwrap()).unwrap().split_terminator('\n') {
            let text = line.replace("\\n", "\n").replace("\\r", "\r").replace("\\p", "\u{2029}");
            let ends = breaks(&text).into_iter().skip(1).map(|end| text.get(..end).unwrap().encode_utf16().count().to_string());
            out.push_str(&(ends.collect::<Vec<_>>().join(" ") + "\n"));
        }
        std::fs::write(std::env::var("SENTENCES_OUT").unwrap(), out).unwrap();
    }
}
