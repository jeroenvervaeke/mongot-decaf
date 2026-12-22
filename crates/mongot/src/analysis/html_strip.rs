//! Lucene's `HTMLStripCharFilter`: the state machine that JFlex made of its grammar, with the
//! actions of its rules and the offset corrections of `BaseCharFilter`. The tables were written by
//! `resources/tokenizer/Dump.java` from Lucene's class, the entities by
//! `resources/char_filter/entities.py` from its source.

use std::collections::HashMap;
use std::sync::LazyLock;

use super::filters::lowercase;
use super::scanner::Tables;

/// The text without markup, and for every byte of it and for its end the byte of `text` that
/// Lucene's `correctOffset` gives. Tags named in `kept_tags` stay as they are written.
pub(crate) fn strip(text: &str, kept_tags: &[String]) -> (String, Vec<usize>) {
    let characters: Vec<(usize, char)> = text.char_indices().collect();
    let mut units: Vec<usize> = characters.iter().scan(0, |at, (_, c)| Some(std::mem::replace(at, *at + c.len_utf16()))).collect();
    units.push(text.encode_utf16().count());
    let mut filter = Filter { characters, units, kept: kept_tags.iter().map(|tag| lowercase(tag)).collect(), ..Filter::default() };
    filter.run();
    // A unit offset inside a character is the start of the character.
    let byte = |unit: usize| {
        let at = filter.units.partition_point(|start| *start <= unit).saturating_sub(1);
        filter.characters.get(at).map_or(text.len(), |(byte, _)| *byte)
    };
    let source = |unit: usize| byte(filter.correct(unit));
    let (mut stripped, mut offsets, mut unit) = (String::new(), Vec::new(), 0);
    for character in char::decode_utf16(filter.output.iter().copied()).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)) {
        stripped.push(character);
        offsets.extend(std::iter::repeat_n(source(unit), character.len_utf8()));
        unit += character.len_utf16();
    }
    offsets.push(source(unit));
    (stripped, offsets)
}

static TABLES: LazyLock<Tables> = LazyLock::new(|| Tables::read(include_bytes!("../../resources/char_filter/html_strip.tables")));

static ENTITIES: LazyLock<HashMap<&str, u16>> = LazyLock::new(|| {
    let rows = include_str!("../../resources/char_filter/html_entities.txt").lines().filter_map(|row| row.split_once('\t'));
    rows.filter_map(|(name, code)| Some((name, u16::from_str_radix(code, 16).ok()?))).collect()
});

/// The lexical states of the grammar, as indexes of the start state table.
const INITIAL: usize = 0;
const AMPERSAND: usize = 2;
const NUMERIC_CHARACTER: usize = 4;
const CHARACTER_REFERENCE_TAIL: usize = 6;
const LEFT_ANGLE_BRACKET: usize = 8;
const BANG: usize = 10;
const COMMENT: usize = 12;
const SCRIPT: usize = 14;
const SCRIPT_COMMENT: usize = 16;
const LEFT_ANGLE_BRACKET_SLASH: usize = 18;
const LEFT_ANGLE_BRACKET_SPACE: usize = 20;
const CDATA: usize = 22;
const SERVER_SIDE_INCLUDE: usize = 24;
const SINGLE_QUOTED_STRING: usize = 26;
const DOUBLE_QUOTED_STRING: usize = 28;
const END_TAG_TAIL_INCLUDE: usize = 30;
const END_TAG_TAIL_EXCLUDE: usize = 32;
const END_TAG_TAIL_SUBSTITUTE: usize = 34;
const START_TAG_TAIL_INCLUDE: usize = 36;
const START_TAG_TAIL_EXCLUDE: usize = 38;
const START_TAG_TAIL_SUBSTITUTE: usize = 40;
const STYLE: usize = 42;
const STYLE_COMMENT: usize = 44;

/// The actions that only go to a state, some with the state to come back to after that one.
const MOVES: [(i32, usize, Option<usize>); 12] = [
    (16, DOUBLE_QUOTED_STRING, Some(SCRIPT_COMMENT)),
    (17, SINGLE_QUOTED_STRING, Some(SCRIPT_COMMENT)),
    (29, DOUBLE_QUOTED_STRING, Some(STYLE_COMMENT)),
    (30, SINGLE_QUOTED_STRING, Some(STYLE_COMMENT)),
    (33, COMMENT, None),
    (36, SCRIPT, None),
    (40, STYLE, None),
    (41, SCRIPT_COMMENT, None),
    (42, STYLE_COMMENT, None),
    (43, SERVER_SIDE_INCLUDE, Some(COMMENT)),
    (44, SERVER_SIDE_INCLUDE, Some(SCRIPT_COMMENT)),
    (45, SERVER_SIDE_INCLUDE, Some(STYLE_COMMENT)),
];

#[derive(Default)]
struct Filter {
    characters: Vec<(usize, char)>,
    /// The UTF-16 offset of each character, and of the end.
    units: Vec<usize>,
    /// The tags to keep, lowercased.
    kept: Vec<String>,
    /// The character up to which the text is read.
    read: usize,
    lexical_state: usize,
    restore_state: usize,
    previous_restore_state: usize,
    /// The markup read so far, which is output when it turns out to be text, and where it started.
    input: Vec<u16>,
    input_start: usize,
    /// What the character reference that was read last stands for.
    entity: Vec<u16>,
    output: Vec<u16>,
    cumulative_diff: isize,
    /// `BaseCharFilter`: from an output offset on, what to add to get the input offset.
    corrections: Vec<(usize, isize)>,
}

impl Filter {
    fn run(&mut self) {
        while let Some((action, end)) = TABLES.scan(&self.characters, self.read, self.lexical_state, usize::MAX) {
            let start = std::mem::replace(&mut self.read, end);
            let text: String = self.characters.get(start..end).unwrap_or_default().iter().map(|(_, c)| *c).collect();
            match MOVES.iter().find(|(moving, ..)| *moving == action) {
                // `<!` with something before `--` is not a comment.
                Some((_, state, restore)) if action != 33 || self.input.len() <= 2 => {
                    (self.lexical_state, self.restore_state) = (*state, restore.unwrap_or(self.restore_state));
                }
                _ => self.act(action, &text, self.units.get(start).copied().unwrap_or(0), start),
            }
        }
        self.end_of_input();
    }

    fn correct(&self, offset: usize) -> usize {
        let before = self.corrections.partition_point(|(from, _)| *from <= offset);
        let diff = before.checked_sub(1).and_then(|at| self.corrections.get(at)).map_or(0, |(_, diff)| *diff);
        offset.saturating_add_signed(diff)
    }

    /// `addOffCorrectMap`, after adding to the cumulative difference.
    fn skipped(&mut self, units: isize, written: usize) {
        self.cumulative_diff += units;
        let at = self.output.len() + written;
        match self.corrections.last_mut() {
            Some((last, diff)) if *last == at => *diff = self.cumulative_diff,
            _ => self.corrections.push((at, self.cumulative_diff)),
        }
    }

    fn keeps(&self, tag: &str) -> bool {
        self.kept.contains(&lowercase(tag))
    }

    /// The markup read so far is text after all.
    fn emit_input(&mut self, state: usize) {
        self.output.extend(&self.input);
        self.lexical_state = state;
    }

    /// `written` takes the place of the markup read so far and `length` units more.
    fn replace_input(&mut self, length: isize, written: &[u16], state: usize) {
        self.skipped(self.input.len().cast_signed() + length - written.len().cast_signed(), written.len());
        self.output.extend(written);
        self.input.clear();
        self.lexical_state = state;
    }

    /// The action of a rule, by its number in the generated code. `text` is the match, which
    /// starts at UTF-16 offset `at` and at character `start`.
    fn act(&mut self, action: i32, text: &str, at: usize, start: usize) {
        const NEWLINE: &[u16] = &[0x0A];
        let length = text.encode_utf16().count().cast_signed();
        // These actions add the match to the markup read so far.
        if matches!(action, 2 | 3) {
            (self.input_start, self.input) = (at, Vec::new());
        }
        if matches!(action, 2 | 3 | 5 | 6 | 8..=13 | 18..=20 | 25 | 31..=33) || action == 48 && self.input.len() > 2 {
            self.input.extend(text.encode_utf16());
        }
        // `br`, `script` and `style` are kept by actions of their own.
        let in_tag = |kept: usize, dropped: usize| {
            let special = ["br", "script", "style"].iter().any(|tag| text.eq_ignore_ascii_case(tag));
            if self.keeps(text) && !special { kept } else { dropped }
        };
        match action {
            1 | 21 => self.output.extend(text.encode_utf16()),
            2 => self.lexical_state = AMPERSAND,
            3 => self.lexical_state = LEFT_ANGLE_BRACKET,
            5 => self.lexical_state = NUMERIC_CHARACTER,
            8 => self.lexical_state = LEFT_ANGLE_BRACKET_SPACE,
            9 => self.lexical_state = BANG,
            10 => self.lexical_state = LEFT_ANGLE_BRACKET_SLASH,
            11 => self.lexical_state = in_tag(START_TAG_TAIL_INCLUDE, START_TAG_TAIL_SUBSTITUTE),
            12 => self.lexical_state = in_tag(START_TAG_TAIL_INCLUDE, START_TAG_TAIL_EXCLUDE),
            19 => self.lexical_state = in_tag(END_TAG_TAIL_INCLUDE, END_TAG_TAIL_SUBSTITUTE),
            20 => self.lexical_state = in_tag(END_TAG_TAIL_INCLUDE, END_TAG_TAIL_EXCLUDE),
            // What looked like markup is text: it is output and the match is read again.
            4 => {
                self.read = start;
                self.emit_input(INITIAL);
            }
            6 | 32 => {
                let (digits, radix, longest) = if action == 6 { (text, 10, 7) } else { (text.get(1..).unwrap_or_default(), 16, 6) };
                match u32::from_str_radix(digits, radix).ok().filter(|code| length <= longest && *code <= 0x10_FFFF) {
                    None => self.emit_input(INITIAL),
                    Some(code) => {
                        self.entity = char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER).encode_utf16(&mut [0; 2]).to_vec();
                        self.lexical_state = CHARACTER_REFERENCE_TAIL;
                    }
                }
            }
            31 => {
                self.entity = vec![ENTITIES.get(text).copied().unwrap_or(0xFFFD)];
                self.lexical_state = CHARACTER_REFERENCE_TAIL;
            }
            7 => {
                let entity = std::mem::take(&mut self.entity);
                self.replace_input(length, &entity, INITIAL);
            }
            14 | 27 => self.replace_input(length, &[], INITIAL),
            26 | 28 => self.replace_input(length, NEWLINE, INITIAL),
            22 | 23 => {
                self.previous_restore_state = std::mem::replace(&mut self.restore_state, SERVER_SIDE_INCLUDE);
                self.lexical_state = if action == 22 { DOUBLE_QUOTED_STRING } else { SINGLE_QUOTED_STRING };
            }
            24 => self.lexical_state = std::mem::replace(&mut self.restore_state, self.previous_restore_state),
            25 => self.emit_input(INITIAL),
            34 | 37 if self.keeps("br") => {
                self.input.extend(text.encode_utf16());
                self.emit_input(INITIAL);
            }
            34 | 37 => self.replace_input(length, NEWLINE, INITIAL),
            35 => {
                self.input.clear();
                self.replace_input(at.cast_signed() - self.input_start.cast_signed() + length, &[], INITIAL);
            }
            38 => {
                self.skipped(length, 0);
                self.lexical_state = INITIAL;
            }
            39 => self.lexical_state = self.restore_state,
            // The start tag of a style or a script: kept, it is output as it is.
            46 | 47 => {
                let (state, tag) = if action == 46 { (STYLE, "style") } else { (SCRIPT, "script") };
                self.lexical_state = state;
                if self.keeps(tag) {
                    self.input.extend(text.encode_utf16());
                    self.input_start += 1 + length.unsigned_abs();
                    self.emit_input(state);
                }
            }
            48 if self.input.len() <= 2 => self.replace_input(length, &[], CDATA),
            // The end tag of a style or a script: all of it is one line break, or kept, the content goes.
            49 | 50 => {
                let kept = self.keeps(if action == 49 { "style" } else { "script" });
                self.input.clear();
                self.cumulative_diff += at.cast_signed() - self.input_start.cast_signed();
                if kept {
                    self.skipped(0, 0);
                    self.output.extend(text.encode_utf16());
                    self.lexical_state = INITIAL;
                } else {
                    self.replace_input(length, NEWLINE, INITIAL);
                }
            }
            51..=54 => self.surrogate_pair(action, text, start, length),
            _ => {}
        }
    }

    /// Two numeric references that are the halves of one character. The first is decimal in
    /// rules 51 and 52, the second in 51 and 53; Lucene checks only the decimal ones.
    fn surrogate_pair(&mut self, action: i32, text: &str, start: usize, length: isize) {
        let number = |range: std::ops::Range<usize>, radix: u32| text.get(range).and_then(|digits| u16::from_str_radix(digits, radix).ok());
        let high = if action <= 52 { number(1..6, 10).filter(|unit| (0xD800..0xDC00).contains(unit)) } else { number(2..6, 16) };
        let low = if action % 2 == 1 { number(9..14, 10).filter(|unit| (0xDC00..0xE000).contains(unit)) } else { number(10..14, 16) };
        let (Some(high), Some(low)) = (high, low) else {
            // Only the `#` is taken; the digits are read again as one reference.
            self.read = start + 1;
            self.input.push(u16::from(b'#'));
            self.lexical_state = NUMERIC_CHARACTER;
            return;
        };
        self.replace_input(length, &[high, low], INITIAL);
    }

    /// `zzDoEOF`: markup that the text ends in is output as text when it was not recognized yet,
    /// a character reference without its semicolon is replaced, and other markup is dropped.
    fn end_of_input(&mut self) {
        match self.lexical_state {
            INITIAL => {}
            CHARACTER_REFERENCE_TAIL => {
                let entity = std::mem::take(&mut self.entity);
                self.replace_input(0, &entity, INITIAL);
            }
            BANG
            | CDATA
            | AMPERSAND
            | NUMERIC_CHARACTER
            | END_TAG_TAIL_INCLUDE
            | START_TAG_TAIL_INCLUDE
            | LEFT_ANGLE_BRACKET
            | LEFT_ANGLE_BRACKET_SLASH
            | LEFT_ANGLE_BRACKET_SPACE => self.emit_input(INITIAL),
            _ => self.skipped(self.units.last().copied().unwrap_or(0).cast_signed() - self.input_start.cast_signed(), 0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Outputs of Lucene's filter.
    #[rstest::rstest]
    #[case("a <b>bold</b> &amp; <p>para</p>", &[], "a bold & \npara\n")]
    #[case("x<![CDATA[y <b>z</b>]]>w &#55357;&#56832; &eacute", &[], "xy <b>z</b>w \u{1f600} \u{e9}")]
    #[case("<b>k</b><script>var a;</script><i>t</i>", &["b"], "<b>k</b>\nt")]
    fn markup_goes_and_entities_are_decoded(#[case] text: &str, #[case] kept: &[&str], #[case] stripped: &str) {
        let kept: Vec<String> = kept.iter().map(|tag| (*tag).to_owned()).collect();
        assert_eq!(strip(text, &kept).0, stripped);
    }

    #[test]
    fn offsets_point_into_the_original_text() {
        let (stripped, offsets) = strip("<b>bold</b> é", &[]);
        assert_eq!(stripped, "bold é");
        assert_eq!(offsets, [3, 4, 5, 6, 11, 12, 12, 14]);
    }

    /// A development aid: strips the lines of the file `HTML_STRIP_IN` (after a tab, when the
    /// part before it lists kept tags) into `HTML_STRIP_OUT` as `term|start|end` with UTF-16
    /// offsets, to compare with Lucene.
    #[test]
    #[ignore = "needs a corpus"]
    fn strip_a_corpus_of_html() {
        let input = std::fs::read_to_string(std::env::var("HTML_STRIP_IN").unwrap()).unwrap();
        let kept: Vec<String> =
            std::env::var("HTML_STRIP_KEPT").unwrap_or_default().split(',').filter(|t| !t.is_empty()).map(str::to_owned).collect();
        let mut out = String::new();
        for line in input.lines() {
            let (stripped, offsets) = strip(line, &kept);
            let units = |byte: usize| line.get(..offsets.get(byte).copied().unwrap()).unwrap().encode_utf16().count();
            let mut terms = Vec::new();
            let mut from = None;
            for (at, c) in stripped.char_indices().chain([(stripped.len(), ' ')]) {
                match (crate::analysis::tokenize::java_whitespace(c), from) {
                    (true, Some(start)) => {
                        terms.push(format!("{}|{}|{}", stripped.get(start..at).unwrap(), units(start), units(at)));
                        from = None;
                    }
                    (false, None) => from = Some(at),
                    _ => {}
                }
            }
            out.push_str(&(terms.join("\t") + "\n"));
        }
        std::fs::write(std::env::var("HTML_STRIP_OUT").unwrap(), out).unwrap();
    }
}
