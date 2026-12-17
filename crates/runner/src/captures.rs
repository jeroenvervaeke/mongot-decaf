//! Values captured by earlier steps of a scenario, for `$$ref`.

use std::borrow::Cow;
use std::collections::HashMap;

use bson::Bson;

/// The values a scenario captured so far, by name.
#[derive(Debug, Default, Clone)]
pub struct Captures(HashMap<String, Bson>);

/// A `$$ref` to a name no earlier step captured.
#[derive(Debug, thiserror::Error)]
#[error("`$$ref: {0}` names a value that no earlier step captured")]
pub struct UnknownCapture(pub String);

/// Why a `{{name}}` in a string could not be expanded.
#[derive(Debug, thiserror::Error)]
pub enum ExpandError {
    #[error(transparent)]
    Unknown(#[from] UnknownCapture),
    #[error("`{{{{{0}}}}}` is not a string or an ObjectId, so it cannot go into a string")]
    NotText(String),
    #[error("`{0}` opens `{{{{` without closing it")]
    Unclosed(String),
}

impl Captures {
    pub fn get(&self, name: &str) -> Result<&Bson, UnknownCapture> {
        self.0
            .get(name)
            .ok_or_else(|| UnknownCapture(name.to_owned()))
    }

    pub fn insert(&mut self, name: String, value: Bson) {
        self.0.insert(name, value);
    }

    /// Replaces every `{{name}}` in `text` with the captured string or ObjectId hex.
    pub fn expand<'t>(&self, text: &'t str) -> Result<Cow<'t, str>, ExpandError> {
        if !text.contains("{{") {
            return Ok(Cow::Borrowed(text));
        }
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some((before, after)) = rest.split_once("{{") {
            let (name, tail) = after
                .split_once("}}")
                .ok_or_else(|| ExpandError::Unclosed(text.to_owned()))?;
            out.push_str(before);
            let value = self.get(name)?;
            if let Bson::String(s) = value {
                out.push_str(s);
            } else if let Bson::ObjectId(id) = value {
                out.push_str(&id.to_hex());
            } else {
                return Err(ExpandError::NotText(name.to_owned()));
            }
            rest = tail;
        }
        out.push_str(rest);
        Ok(Cow::Owned(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_captured_strings_inside_text() {
        let mut captures = Captures::default();
        captures.insert("indexId".to_owned(), Bson::String("6b22".to_owned()));
        assert_eq!(
            captures.expand("fullDocument.{{indexId}}._id").unwrap(),
            "fullDocument.6b22._id"
        );
        assert_eq!(
            captures.expand("$fullDocument._id").unwrap(),
            "$fullDocument._id"
        );
        assert!(captures.expand("{{missing}}").is_err());
        assert!(captures.expand("{{indexId").is_err());
    }
}
