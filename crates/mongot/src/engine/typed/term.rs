//! The part of a keyword value that a Lucene term holds.

/// The most UTF-16 units of a keyword value that are indexed: a term holds 32766 bytes, and
/// a unit takes at most 4 of them (`LuceneConfig.MAX_TERM_CHAR_LENGTH`; a facet label has the same
/// limit, `FacetLabel.MAX_CATEGORY_PATH_LENGTH`).
pub const MAX_TERM_CHARS: usize = 8191;

/// The first `units` UTF-16 units of `text`, as Java's `substring` keeps them. A pair cut in half
/// leaves U+FFFD, which is what Lucene writes for a lone surrogate.
pub fn java_prefix(text: &str, units: usize) -> String {
    if text.len() <= units {
        return text.to_owned();
    }
    let mut taken = 0;
    let mut kept = String::new();
    for c in text.chars() {
        taken += c.len_utf16();
        if taken > units {
            if taken - c.len_utf16() < units {
                kept.push('\u{fffd}');
            }
            break;
        }
        kept.push(c);
    }
    kept
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::short("abc", 5, "abc")]
    #[case::cut("abcdef", 3, "abc")]
    #[case::wide_chars_count_once("ééé", 2, "éé")]
    #[case::a_pair_cut_in_half("a😀b", 2, "a\u{fffd}")]
    #[case::a_whole_pair("a😀b", 3, "a😀")]
    fn a_value_is_cut_as_java_cuts_it(#[case] text: &str, #[case] units: usize, #[case] kept: &str) {
        assert_eq!(java_prefix(text, units), kept);
    }
}
