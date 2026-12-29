//! Lucene's classic query syntax (`org.apache.lucene.queryparser.classic`): the grammar, what it
//! builds from clauses, and the texts of its errors. What a single clause means is up to the caller.

mod tokens;

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;

use crate::engine::{Occur, Query, max_clauses};
use crate::java::NO_MESSAGE;
use tokens::{Kind, Token, Tokens, escaped};

/// A clause without clauses in it.
#[derive(Debug, Clone, PartialEq)]
pub enum Leaf {
    /// Words, for the analyzer.
    Text(String),
    Fuzzy(String, f32),
    Phrase(String, i32),
    Prefix(String),
    /// A pattern as it is written, with its escapes.
    Wildcard(String),
    Regexp(String),
    /// The bounds that are no `*`, and whether they are part of the range.
    Range(Option<String>, Option<String>, bool, bool),
}

/// The query of a text. `leaf` gives the query of a clause on a field, or `None` when the analyzer
/// leaves nothing of it. The result is `None` when that is so for every clause.
pub fn parse(text: &str, field: &str, leaf: &mut dyn FnMut(&str, Leaf) -> Found) -> Result<Option<Query>, String> {
    let mut parser = Parser {
        tokens: Tokens::new(text),
        read: Vec::new(),
        at: 0,
        steps: 0,
        depth: 0,
        expected: BTreeSet::new(),
        looks: Default::default(),
        leaf,
    };
    let parsed = parser.query(field).and_then(|query| Ok(parser.consume(Kind::Eof).map(|_eof| query)?));
    parsed.map_err(|problem| match problem {
        Problem::Syntax(problem) => format!("Cannot parse '{text}': {problem}"),
        Problem::Other(problem) => problem,
    })
}

/// How deep groups can be nested. The stack of the reference is full between 3,000 and 5,000.
const DEEPEST: usize = 4000;

type Found = Result<Option<Query>, Problem>;

/// Why a text has no query.
#[derive(Debug)]
pub enum Problem {
    /// The text is wrong (`ParseException`).
    Syntax(String),
    /// Making the query of a clause went wrong.
    Other(String),
}

impl<T: Into<String>> From<T> for Problem {
    fn from(problem: T) -> Self {
        Self::Syntax(problem.into())
    }
}

/// The `jj_consume_token` machinery of JavaCC, as far as errors show it.
struct Parser<'a, 'b> {
    tokens: Tokens<'a>,
    /// The tokens read so far. `at` is the next one; a look ahead reads more.
    read: Vec<Token<'a>>,
    at: usize,
    /// The number of tokens consumed (`jj_gen`).
    steps: usize,
    /// How many groups the next token is in.
    depth: usize,
    /// What could have followed the last token.
    expected: BTreeSet<Kind>,
    /// The looks ahead of each of the three places that have one: until which step they count for an
    /// error, and where they began.
    looks: [Vec<(usize, usize)>; 3],
    leaf: &'b mut dyn FnMut(&str, Leaf) -> Found,
}

/// What can start a clause.
const CLAUSE: [Kind; 10] = [
    Kind::BareOper,
    Kind::Star,
    Kind::Quoted,
    Kind::Term,
    Kind::PrefixTerm,
    Kind::WildTerm,
    Kind::RegexpTerm,
    Kind::RangeInStart,
    Kind::RangeExStart,
    Kind::Number,
];
const MODIFIERS: [Kind; 3] = [Kind::Not, Kind::Plus, Kind::Minus];
const CONJUNCTIONS: [Kind; 2] = [Kind::And, Kind::Or];
const BOOST_OR_FUZZY: [Kind; 2] = [Kind::Carat, Kind::FuzzySlop];

type Clauses = Vec<(Occur, Query)>;

impl<'a> Parser<'a, '_> {
    fn peek(&mut self, ahead: usize) -> Result<Token<'a>, String> {
        while self.read.len() <= ahead {
            self.read.push(self.tokens.next()?);
        }
        self.read.get(ahead).cloned().ok_or_else(String::new)
    }

    fn consume(&mut self, kind: Kind) -> Result<Token<'a>, String> {
        match self.choose(&[kind])? {
            Some(token) => Ok(token),
            None => Err(self.unexpected()),
        }
    }

    /// Consumes the next token if it is of one of these kinds.
    fn choose(&mut self, kinds: &[Kind]) -> Result<Option<Token<'a>>, String> {
        let token = self.peek(self.at)?;
        if kinds.contains(&token.kind) {
            (self.at, self.steps) = (self.at + 1, self.steps + 1);
            self.expected.clear();
            return Ok(Some(token));
        }
        self.expected.extend(kinds);
        Ok(None)
    }

    /// Whether the next token can be one of `kinds`.
    fn is_next(&mut self, kinds: &[Kind]) -> Result<bool, String> {
        let next = kinds.contains(&self.peek(self.at)?.kind);
        self.expected.extend(kinds.iter().filter(|_| !next));
        Ok(next)
    }

    /// `Query`: clauses up to the end of the text or of the group.
    fn query(&mut self, field: &str) -> Found {
        let mut clauses = Vec::new();
        let starts = [&MODIFIERS[..], &CLAUSE, &[Kind::LParen]].concat();
        let first = if self.two_terms(0)? {
            self.terms(field, &mut clauses)?
        } else if self.is_next(&starts)? {
            let modifier = self.choose(&MODIFIERS)?;
            let query = self.clause(field)?;
            add(&mut clauses, None, modifier.as_ref(), query.clone());
            query.filter(|_| modifier.is_none())
        } else {
            return Err(self.unexpected().into());
        };
        while self.is_next(&[&CONJUNCTIONS[..], &starts].concat())? {
            if self.two_terms(1)? {
                self.terms(field, &mut clauses)?;
            } else {
                let (conjunction, modifier) = (self.choose(&CONJUNCTIONS)?, self.choose(&MODIFIERS)?);
                let query = self.clause(field)?;
                add(&mut clauses, conjunction.as_ref(), modifier.as_ref(), query);
            }
        }
        let query = match clauses.len() {
            0 => None,
            1 if first.is_some() => first,
            _ => Some(Query::Boolean(clauses)),
        };
        match query {
            Some(Query::Boolean(clauses)) if clauses.len() > max_clauses() => Err("too many boolean clauses".to_owned().into()),
            query => Ok(query),
        }
    }

    /// `MultiTerm`: words without anything between them are analyzed together.
    fn terms(&mut self, field: &str, clauses: &mut Clauses) -> Found {
        let mut text = self.consume(Kind::Term)?.image.to_owned();
        loop {
            text = text + " " + self.consume(Kind::Term)?.image;
            if !self.term_follows(self.at)? {
                break;
            }
        }
        let query = (self.leaf)(field, Leaf::Text(unescaped(&text)?))?;
        match query.clone() {
            // The clauses of several terms are optional all the same.
            Some(Query::Boolean(inner)) => clauses.extend(inner.into_iter().map(|(_, query)| (Occur::Should, query))),
            query => clauses.extend(query.map(|query| (Occur::Should, query))),
        }
        Ok(query)
    }

    /// Whether a term starts at `at` that is not the start of something longer.
    fn term_follows(&mut self, at: usize) -> Result<bool, String> {
        use Kind::{And, Carat, Colon, FuzzySlop, Or, Star, Term};
        Ok(self.peek(at)?.kind == Term && ![Colon, Star, FuzzySlop, Carat, And, Or].contains(&self.peek(at + 1)?.kind))
    }

    /// `Clause`: an optional field, then a group or a leaf.
    fn clause(&mut self, field: &str) -> Found {
        let named = match self.look(2)? {
            true => self.choose(&[Kind::Term, Kind::Star])?,
            false => None,
        };
        let name = named.map(|name| if name.kind == Kind::Star { Ok("*".to_owned()) } else { unescaped(name.image) });
        if name.is_some() {
            self.consume(Kind::Colon)?;
        }
        let field = name.transpose()?.unwrap_or_else(|| field.to_owned());
        if self.is_next(&[&CLAUSE[..], &[Kind::LParen]].concat())? && self.choose(&[Kind::LParen])?.is_some() {
            self.depth += 1;
            if self.depth > DEEPEST {
                return Err(Problem::Other(NO_MESSAGE.to_owned()));
            }
            let query = self.query(&field)?;
            self.depth -= 1;
            self.consume(Kind::RParen)?;
            let boost = self.boost()?;
            return Ok(boosted(query, boost));
        }
        self.leaf(&field)
    }

    /// `Term`.
    fn leaf(&mut self, field: &str) -> Found {
        let Some(token) = self.choose(&CLAUSE)? else { return Err(self.unexpected().into()) };
        let (leaf, boost) = match token.kind {
            Kind::RangeInStart | Kind::RangeExStart => {
                let goop = [Kind::RangeGoop, Kind::RangeQuoted, Kind::RangeTo];
                let Some(low) = self.choose(&goop)? else { return Err(self.unexpected().into()) };
                self.consume(Kind::RangeTo)?;
                let Some(high) = self.choose(&goop)? else { return Err(self.unexpected().into()) };
                let Some(end) = self.choose(&[Kind::RangeInEnd, Kind::RangeExEnd])? else { return Err(self.unexpected().into()) };
                let boost = self.boost()?;
                let bound = |token: Token<'_>| match token.kind {
                    Kind::RangeQuoted => unescaped(inside(token.image)).map(Some),
                    _ if token.image == "*" => Ok(None),
                    _ => unescaped(token.image).map(Some),
                };
                (Leaf::Range(bound(low)?, bound(high)?, token.kind == Kind::RangeInStart, end.kind == Kind::RangeInEnd), boost)
            }
            kind => {
                let (boost, fuzzy) = self.boost_and_fuzzy()?;
                let amount = fuzzy.map(|token| java_float(token.image.get(1..).unwrap_or_default()));
                let leaf = match kind {
                    Kind::Quoted => Leaf::Phrase(unescaped(inside(token.image))?, whole(amount.flatten().unwrap_or(0.0))),
                    Kind::Star | Kind::WildTerm => {
                        unescaped(token.image)?;
                        Leaf::Wildcard(token.image.to_owned())
                    }
                    Kind::PrefixTerm => Leaf::Prefix(unescaped(token.image.strip_suffix('*').unwrap_or_default())?),
                    Kind::RegexpTerm => {
                        unescaped(token.image)?;
                        Leaf::Regexp(inside(token.image).to_owned())
                    }
                    _ => {
                        let text = unescaped(if kind == Kind::BareOper { token.image.get(..1).unwrap_or_default() } else { token.image })?;
                        match amount {
                            None => Leaf::Text(text),
                            Some(edits) => Leaf::Fuzzy(text, edits.unwrap_or(2.0)),
                        }
                    }
                };
                (leaf, boost)
            }
        };
        Ok(boosted((self.leaf)(field, leaf)?, boost))
    }

    fn boost(&mut self) -> Result<Option<f32>, String> {
        let Some(_carat) = self.choose(&[Kind::Carat])? else { return Ok(None) };
        Ok(Some(java_float(self.consume(Kind::Number)?.image).unwrap_or(1.0)))
    }

    /// A boost and a `~`, in either order.
    fn boost_and_fuzzy(&mut self) -> Result<(Option<f32>, Option<Token<'a>>), String> {
        if !self.is_next(&BOOST_OR_FUZZY)? {
            return Ok((None, None));
        }
        match self.choose(&[Kind::FuzzySlop])? {
            Some(fuzzy) => Ok((self.boost()?, Some(fuzzy))),
            None => Ok((self.boost()?, self.choose(&[Kind::FuzzySlop])?)),
        }
    }

    /// Whether `MultiTerm` comes next, as the place `place` asks.
    fn two_terms(&mut self, place: usize) -> Result<bool, String> {
        self.look(place)
    }

    /// Looks two tokens ahead (`jj_2_1` to `jj_2_3`): for two terms at the first two places, for a
    /// field name at the third.
    fn look(&mut self, place: usize) -> Result<bool, String> {
        let (scanned, found) = self.scan(place, self.at)?;
        let furthest = scanned.iter().map(|(_, ahead)| *ahead).max().unwrap_or(0);
        let look = (self.steps + furthest, self.at);
        if let Some(looks) = self.looks.get_mut(place) {
            // A look that no longer counts makes room.
            match looks.iter().position(|(until, _)| *until <= self.steps) {
                Some(old) => looks.splice(old..=old, [look]).for_each(drop),
                None => looks.push(look),
            }
        }
        Ok(found)
    }

    /// What a look ahead from `from` compares: kinds, and with how many tokens further on.
    fn scan(&mut self, place: usize, from: usize) -> Result<(Vec<(Kind, usize)>, bool), String> {
        let first = self.peek(from)?.kind;
        let mut scanned = vec![(Kind::Term, 1)];
        if place < 2 {
            let found = first == Kind::Term && self.term_follows(from + 1)?;
            scanned.extend(found.then_some((Kind::Term, 2)));
            return Ok((scanned, found));
        }
        for kind in [Kind::Term, Kind::Star] {
            if kind == Kind::Star {
                scanned.push((kind, 1));
            }
            if first == kind {
                scanned.push((Kind::Colon, 2));
                if self.peek(from + 1)?.kind == Kind::Colon {
                    return Ok((scanned, true));
                }
            }
        }
        Ok((scanned, false))
    }

    /// `ParseException` of the token that nothing expected.
    fn unexpected(&mut self) -> String {
        match self.describe() {
            Ok(text) | Err(text) => text,
        }
    }

    fn describe(&mut self) -> Result<String, String> {
        let mut expected: Vec<Kind> = self.expected.iter().copied().collect();
        // JavaCC goes over the last looks ahead again, to list longer sequences too, but it adds a
        // sequence only when it is there already. So what it adds is a kind for the second time.
        let mut sequence: Vec<Kind> = Vec::new();
        let mut twice = |sequence: &[Kind]| {
            if let Some(only) = sequence.first().filter(|only| sequence.len() == 1 && expected.contains(only)) {
                expected.push(*only);
            }
        };
        for place in 0..self.looks.len() {
            for (until, from) in self.looks.get(place).cloned().unwrap_or_default() {
                if until <= self.steps {
                    continue;
                }
                let (scanned, found) = self.scan(place, from)?;
                for (kind, ahead) in scanned {
                    let Some(position) = (from + ahead).checked_sub(self.at) else { continue };
                    if position != sequence.len() + 1 && !sequence.is_empty() {
                        twice(&sequence);
                        sequence.truncate(position.saturating_sub(1));
                    }
                    if position == sequence.len() + 1 {
                        sequence.push(kind);
                    }
                }
                if found {
                    break;
                }
            }
        }
        twice(&sequence);
        let token = self.peek(self.at)?;
        let encountered = match token.kind {
            Kind::Eof => token.kind.image().to_owned(),
            kind => format!(" {} \"{} \"", kind.image(), escaped(token.image)),
        };
        let one_of = if expected.len() == 1 { "" } else { " one of" };
        let line = |kind: &Kind| format!("{}{}\n    ", kind.image(), if *kind == Kind::Eof { " " } else { " ..." });
        let expected: String = expected.iter().map(line).collect();
        Ok(format!("Encountered \"{encountered}\" at line 1, column {}.\nWas expecting{one_of}:\n    {expected}", token.column))
    }
}

/// `addClause` with the default operator OR.
fn add(clauses: &mut Clauses, conjunction: Option<&Token<'_>>, modifier: Option<&Token<'_>>, query: Option<Query>) {
    let and = conjunction.is_some_and(|token| token.kind == Kind::And);
    // A clause introduced by AND makes the clause before it required too.
    if let Some((before, _)) = clauses.last_mut().filter(|(before, _)| and && *before != Occur::MustNot) {
        *before = Occur::Must;
    }
    let occur = match modifier.map(|token| token.kind) {
        Some(Kind::Plus) => Occur::Must,
        Some(_) => Occur::MustNot,
        None if and => Occur::Must,
        None => Occur::Should,
    };
    clauses.extend(query.map(|query| (occur, query)));
}

fn boosted(query: Option<Query>, boost: Option<f32>) -> Option<Query> {
    match boost {
        Some(boost) => query.map(|query| query.boosted(boost)),
        None => query,
    }
}

/// A delimited token without its delimiters.
fn inside(image: &str) -> &str {
    image.len().checked_sub(1).and_then(|end| image.get(1..end)).unwrap_or_default()
}

/// `Float.parseFloat`, which takes a type suffix and surrounding blanks too.
fn java_float(text: &str) -> Option<f32> {
    let text = text.trim_matches(|c| c <= ' ');
    let number = text.strip_suffix(['f', 'F', 'd', 'D']).unwrap_or(text);
    number.parse().ok().filter(|_| !number.to_ascii_lowercase().contains("inf") || number.contains("Infinity"))
}

/// Java's narrowing of a float to an int.
#[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "Java saturates and makes NaN 0, and so does `as`")]
fn whole(number: f32) -> i32 {
    number as i32
}

/// `discardEscapeChar`: a backslash makes the next character plain, and `\u` stands for the UTF-16 unit
/// that four hexadecimal digits give.
fn unescaped(text: &str) -> Result<String, String> {
    let mut units: Vec<u16> = Vec::new();
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        let plain = if character == '\\' { characters.next().ok_or("Term can not end with escape character.")? } else { character };
        if character == '\\' && plain == 'u' {
            let mut unit = 0;
            for _ in 0..4 {
                let digit = characters.next().ok_or("Truncated Unicode escape sequence.")?;
                let value = digit.to_digit(16).ok_or_else(|| format!("Non-hex character in Unicode escape sequence: {digit}"))?;
                unit = unit << 4 | u16::try_from(value).unwrap_or_default();
            }
            units.push(unit);
        } else {
            units.extend(plain.encode_utf16(&mut [0; 2]).iter());
        }
    }
    Ok(String::from_utf16_lossy(&units))
}
