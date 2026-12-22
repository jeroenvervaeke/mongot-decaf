//! Checking a regular expression of a custom analyzer as `java.util.regex.Pattern.compile` does.

use fancy_regex::{Error, ParseError, Regex};

/// The number of capturing groups, or the message of Java's `PatternSyntaxException`: what is
/// wrong, the pattern, and a caret under the place when that is inside the pattern.
///
/// The three most common syntax errors get Java's wording; any other one gets the wording of the
/// regex engine used here.
pub fn group_count(pattern: &str) -> Result<usize, String> {
    let end = pattern.encode_utf16().count();
    let (problem, index) = match Regex::new(pattern) {
        Ok(regex) => return Ok(regex.captures_len().saturating_sub(1)),
        Err(Error::ParseError(_, ParseError::UnclosedOpenParen)) => ("Unclosed group", end),
        Err(Error::ParseError(_, ParseError::InvalidClass)) => ("Unclosed character class", end.saturating_sub(1)),
        Err(Error::ParseError(at, ParseError::TargetNotRepeatable)) => ("Dangling meta character", at),
        Err(other) => return Err(other.to_string()),
    };
    let dangling = pattern.chars().nth(index).filter(|_| problem.starts_with("Dangling"));
    let dangling = dangling.map_or_else(String::new, |meta| format!(" '{meta}'"));
    let caret = if index < end { format!("\n{}^", " ".repeat(index)) } else { String::new() };
    Err(format!("{problem}{dangling} near index {index}\n{pattern}{caret}"))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("(abc", "Unclosed group near index 4\n(abc")]
    #[case("*abc", "Dangling meta character '*' near index 0\n*abc\n^")]
    #[case("[a", "Unclosed character class near index 1\n[a\n ^")]
    fn syntax_errors_read_as_in_java(#[case] pattern: &str, #[case] message: &str) {
        assert_eq!(group_count(pattern), Err(message.to_owned()));
    }

    #[rstest]
    #[case("ab", 0)]
    #[case("(a)b", 1)]
    #[case("(?:a)(b)(?<n>c)", 2)]
    fn counts_capturing_groups(#[case] pattern: &str, #[case] groups: usize) {
        assert_eq!(group_count(pattern), Ok(groups));
    }
}
