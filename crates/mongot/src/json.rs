//! JSON text as the Java driver's writer spaces it.

use serde::Serialize;
use serde_json::ser::{Formatter, Serializer};

/// `value` as `{"a": 1, "b": [1, 2]}`.
pub fn spaced(value: &impl Serialize) -> String {
    let mut text = Vec::new();
    // Writing to memory cannot fail, and the values are plain data.
    drop(value.serialize(&mut Serializer::with_formatter(&mut text, Spaced)));
    String::from_utf8(text).unwrap_or_default()
}

struct Spaced;

impl Formatter for Spaced {
    fn begin_object_key<W: ?Sized + std::io::Write>(&mut self, writer: &mut W, first: bool) -> std::io::Result<()> {
        writer.write_all(if first { b"" } else { b", " })
    }

    fn begin_object_value<W: ?Sized + std::io::Write>(&mut self, writer: &mut W) -> std::io::Result<()> {
        writer.write_all(b": ")
    }

    fn begin_array_value<W: ?Sized + std::io::Write>(&mut self, writer: &mut W, first: bool) -> std::io::Result<()> {
        writer.write_all(if first { b"" } else { b", " })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn json_is_spaced_as_the_reference_spaces_it() {
        assert_eq!(spaced(&json!({"a": 1, "b": [1, 2], "c": {}})), r#"{"a": 1, "b": [1, 2], "c": {}}"#);
    }
}
