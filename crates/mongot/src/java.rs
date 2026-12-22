//! Text that Java's `toString` gives and that replies show.

use std::fmt::{Debug, LowerExp};

use bson::Bson;
use heck::ToShoutySnakeCase;

/// What the reference answers for an exception without a text, such as a `StackOverflowError`.
pub const NO_MESSAGE: &str = "unknown error";

/// `Float.toString` and `Double.toString`.
pub fn number<T: Copy + Debug + LowerExp + Into<f64>>(number: T) -> String {
    let magnitude = number.into().abs();
    if magnitude.is_infinite() {
        return if number.into() > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    if magnitude == 0.0 || magnitude.is_nan() || (1e-3..1e7).contains(&magnitude) {
        return format!("{number:?}");
    }
    let scientific = format!("{number:e}");
    let (digits, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let point = if digits.contains('.') { "" } else { ".0" };
    format!("{digits}{point}E{exponent}")
}

/// Lucene's `BytesRef.toString`.
pub fn bytes(bytes: &[u8]) -> String {
    let hex: Vec<String> = bytes.iter().map(|byte| format!("{byte:x}")).collect();
    format!("[{}]", hex.join(" "))
}

/// Lucene's `Term.toString`: the text of a term, or its bytes when it is not text.
pub fn term(term: &[u8]) -> String {
    std::str::from_utf8(term).map_or_else(|_| bytes(term), str::to_owned)
}

/// The name of a value's `BsonType`.
pub fn bson_type(value: &Bson) -> String {
    format!("{:?}", value.element_type()).to_shouty_snake_case().replace("JAVA_SCRIPT_CODE", "JAVASCRIPT")
}

/// Where a `HashMap` of this size has a string.
pub fn hash_slot(name: &str, size: usize) -> usize {
    let capacity = (4 * size).div_ceil(3).next_power_of_two().max(16);
    let hash = name.encode_utf16().fold(0_u32, |hash, unit| hash.wrapping_mul(31).wrapping_add(u32::from(unit)));
    usize::try_from(hash ^ (hash >> 16)).unwrap_or_default() % capacity
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case(Bson::MinKey, "MIN_KEY")]
    #[case(Bson::Decimal128("1".parse().unwrap()), "DECIMAL128")]
    #[case(Bson::JavaScriptCode(String::new()), "JAVASCRIPT")]
    fn types_have_the_names_of_the_java_driver(#[case] value: Bson, #[case] name: &str) {
        assert_eq!(bson_type(&value), name);
    }

    // The orders of the reference's `HashSet` of highlighted paths.
    #[rstest::rstest]
    #[case(&["$type:string/v.s", "$type:string/s"])]
    #[case(&["$type:string/v.s", "$type:string/v.b", "$type:string/v.t", "$type:string/x", "$type:string/s"])]
    #[case(&["$type:string/v.s", "$type:autocomplete/a", "$type:string/x", "$type:string/s"])]
    fn strings_take_the_order_of_their_hash_slots(#[case] expected: &[&str]) {
        let mut names = expected.to_vec();
        names.sort_unstable();
        names.sort_by_key(|name| hash_slot(name, expected.len()));
        assert_eq!(names, expected);
    }

    #[rstest::rstest]
    #[case(1.0, "1.0")]
    #[case(0.1, "0.1")]
    #[case(-2.5, "-2.5")]
    #[case(9_999_999.0, "9999999.0")]
    #[case(10_000_000.0, "1.0E7")]
    #[case(0.000_12, "1.2E-4")]
    #[case(f64::MAX, "1.7976931348623157E308")]
    #[case(f64::NEG_INFINITY, "-Infinity")]
    fn numbers_print_as_java_prints_them(#[case] value: f64, #[case] expected: &str) {
        assert_eq!(number(value), expected);
    }

    #[test]
    fn a_float_prints_the_digits_that_tell_it_apart() {
        assert_eq!(number(1.0_f32 / 3.0), "0.33333334");
    }
}
