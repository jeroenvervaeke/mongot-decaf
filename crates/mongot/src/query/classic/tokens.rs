//! The tokens of Lucene's classic query syntax (`QueryParserTokenManager`).

use std::sync::LazyLock;

use regex::Regex;

macro_rules! kinds {
    ($($kind:ident $image:literal)*) => {
        /// The kinds of tokens, in the order that decides between matches of one length.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        pub enum Kind { $($kind,)* }

        impl Kind {
            /// How an error names the kind (`QueryParserConstants.tokenImage`).
            pub fn image(self) -> &'static str {
                match self { $(Self::$kind => $image,)* }
            }
        }
    };
}

kinds! {
    Eof "<EOF>" Whitespace "<token of kind 7>" And "<AND>" Or "<OR>" Not "<NOT>" Plus "\"+\"" Minus "\"-\"" BareOper "<BAREOPER>"
    LParen "\"(\"" RParen "\")\"" Colon "\":\"" Star "\"*\"" Carat "\"^\"" Quoted "<QUOTED>" Term "<TERM>" FuzzySlop "<FUZZY_SLOP>"
    PrefixTerm "<PREFIXTERM>" WildTerm "<WILDTERM>" RegexpTerm "<REGEXPTERM>" RangeInStart "\"[\"" RangeExStart "\"{\""
    Number "<NUMBER>" RangeTo "\"TO\"" RangeInEnd "\"]\"" RangeExEnd "\"}\"" RangeQuoted "<RANGE_QUOTED>" RangeGoop "<RANGE_GOOP>"
}

#[derive(Debug, Clone)]
pub struct Token<'a> {
    pub kind: Kind,
    pub image: &'a str,
    /// Where it begins, in UTF-16 units.
    pub column: usize,
}

/// What the next token can be: a boost follows `^`, and a range has tokens of its own.
#[derive(Debug, Clone, Copy, PartialEq)]
enum State {
    Boost,
    Range,
    Default,
}

/// Reads the tokens of a query one by one.
pub struct Tokens<'a> {
    text: &'a str,
    read: usize,
    /// `read` in UTF-16 units, kept as it grows: counting it again for every token takes long.
    column: usize,
    state: State,
}

impl<'a> Tokens<'a> {
    pub fn new(text: &'a str) -> Self {
        Self { text, read: 0, column: 0, state: State::Default }
    }

    pub fn next(&mut self) -> Result<Token<'a>, String> {
        loop {
            let rest = self.text.get(self.read..).unwrap_or_default();
            if rest.is_empty() {
                return Ok(Token { kind: Kind::Eof, image: "", column: self.column });
            }
            let grammar = GRAMMAR.iter().filter(|(state, ..)| *state == self.state);
            let matches = grammar.filter_map(|(_, kind, pattern)| Some((*kind, pattern.as_ref()?.find(rest)?.as_str())));
            // The longest match, and of those the first in the grammar.
            let Some((kind, image)) = matches.max_by_key(|(kind, image)| (image.len(), std::cmp::Reverse(*kind))) else {
                return Err(self.lexical_error(rest));
            };
            let column = self.column;
            self.read += image.len();
            self.column += units(image);
            self.state = match kind {
                Kind::Carat => State::Boost,
                Kind::RangeInStart | Kind::RangeExStart => State::Range,
                Kind::Number | Kind::RangeInEnd | Kind::RangeExEnd => State::Default,
                _ => self.state,
            };
            if kind != Kind::Whitespace {
                return Ok(Token { kind, image, column });
            }
        }
    }

    /// `TokenMgrError`: no token starts here. What is read before that shows is the part of it that could
    /// have started one.
    fn lexical_error(&self, rest: &str) -> String {
        let started = UNFINISHED.iter().find(|(state, _)| *state == self.state);
        let started = started.and_then(|(_, pattern)| Some(pattern.as_ref()?.find(rest)?.end())).unwrap_or(0);
        let (after, wrong) = rest.split_at_checked(started).unwrap_or_default();
        // The character that goes wrong is read before the end is seen.
        let at_end = units(wrong) <= 1;
        let unit = wrong.encode_utf16().next().filter(|_| !at_end);
        let encountered = unit.map_or_else(|| "<EOF>".to_owned(), |unit| format!("'{unit}' ({unit}),"));
        let column = if at_end { units(self.text) } else { units(self.text) - units(wrong) } + 1;
        let after = if units(after) <= 1 { String::new() } else { format!(" after prefix \"{}\"", escaped(after)) };
        let number = match self.state {
            State::Boost => "",
            State::Range => " (in lexical state 1)",
            State::Default => " (in lexical state 2)",
        };
        format!("Lexical error at line 1, column {column}.  Encountered: {encountered}{after}{number}")
    }
}

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `ParseException.add_escapes`.
pub fn escaped(text: &str) -> String {
    let escape = |unit: u16| match char::from_u32(u32::from(unit)) {
        Some('\u{8}') => "\\b".to_owned(),
        Some('\t') => "\\t".to_owned(),
        Some('\n') => "\\n".to_owned(),
        Some('\u{c}') => "\\f".to_owned(),
        Some('\r') => "\\r".to_owned(),
        Some(c @ ('"' | '\'' | '\\')) => format!("\\{c}"),
        Some(c @ ' '..='~') => c.to_string(),
        _ => format!("\\u{unit:04x}"),
    };
    text.encode_utf16().map(escape).collect()
}

type Pattern = Option<Regex>;

static GRAMMAR: LazyLock<Vec<(State, Kind, Pattern)>> = LazyLock::new(|| {
    use Kind::*;
    let start = r#"(?:[^ \t\n\r\u{3000}+\-!():^\[\]"{}~*?\\/]|\\.)"#;
    let inner = format!(r"(?:{start}|[-+])");
    let blank = r"[ \t\n\r\u{3000}]";
    let default = [
        (Whitespace, blank.to_owned()),
        (And, "AND|&&".to_owned()),
        (Or, r"OR|\|\|".to_owned()),
        (Not, "NOT|!".to_owned()),
        (Plus, r"\+".to_owned()),
        (Minus, "-".to_owned()),
        (BareOper, format!("[-+!]{blank}")),
        (LParen, r"\(".to_owned()),
        (RParen, r"\)".to_owned()),
        (Colon, ":".to_owned()),
        (Star, r"\*".to_owned()),
        (Carat, r"\^".to_owned()),
        (Quoted, r#""(?:[^"\\]|\\.)*""#.to_owned()),
        (Term, format!("{start}{inner}*")),
        (FuzzySlop, format!(r"~(?:[0-9]+(?:\.[0-9]+)?)?{inner}*")),
        (PrefixTerm, format!(r"(?:{start}{inner}*)?\*")),
        (WildTerm, format!(r"(?:{start}|[*?])(?:{inner}|[*?])*")),
        (RegexpTerm, r"/(?:\\/|[^/])*/".to_owned()),
        (RangeInStart, r"\[".to_owned()),
        (RangeExStart, r"\{".to_owned()),
    ];
    let range = [
        (Whitespace, blank.to_owned()),
        (RangeTo, "TO".to_owned()),
        (RangeInEnd, r"\]".to_owned()),
        (RangeExEnd, r"\}".to_owned()),
        (RangeQuoted, r#""(?:\\"|[^"])+""#.to_owned()),
        (RangeGoop, r"[^ \]}]+".to_owned()),
    ];
    let boost = [(Number, r"[0-9]+(?:\.[0-9]+)?".to_owned())];
    let compiled = |state| move |(kind, pattern): (Kind, String)| (state, kind, anchored(&pattern));
    let default = default.into_iter().map(compiled(State::Default));
    default.chain(range.into_iter().map(compiled(State::Range))).chain(boost.into_iter().map(compiled(State::Boost))).collect()
});

/// The starts of tokens that a text can end in or go wrong in.
static UNFINISHED: LazyLock<[(State, Pattern); 1]> = LazyLock::new(|| [(State::Default, anchored(r#"(?:"(?:[^"\\]|\\.)*|/[^/]*)\\?|\\"#))]);

fn anchored(pattern: &str) -> Pattern {
    Regex::new(&format!("^(?s:{pattern})")).ok()
}
