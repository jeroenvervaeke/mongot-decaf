use std::fmt;

/// A `db.collection` namespace.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Deserialize)]
#[serde(try_from = "String")]
pub struct Namespace {
    db: String,
    collection: String,
}

/// A namespace without a dot, or with an empty database or collection name.
#[derive(Debug, thiserror::Error)]
#[error("`{0}` is not a namespace of the form db.collection")]
pub struct InvalidNamespace(String);

impl Namespace {
    pub fn db(&self) -> &str {
        &self.db
    }

    pub fn collection(&self) -> &str {
        &self.collection
    }
}

impl TryFrom<String> for Namespace {
    type Error = InvalidNamespace;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.split_once('.') {
            Some((db, collection)) if !db.is_empty() && !collection.is_empty() => Ok(Self {
                db: db.to_owned(),
                collection: collection.to_owned(),
            }),
            _ => Err(InvalidNamespace(value)),
        }
    }
}

impl fmt::Display for Namespace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.db, self.collection)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case("test.movies", Some(("test", "movies")))]
    #[case("__mdb_internal_search.indexCatalog", Some(("__mdb_internal_search", "indexCatalog")))]
    #[case("test.system.views", Some(("test", "system.views")))]
    #[case("test", None)]
    #[case(".movies", None)]
    #[case("test.", None)]
    fn parses_db_and_collection(#[case] input: &str, #[case] expected: Option<(&str, &str)>) {
        let parsed = Namespace::try_from(input.to_owned()).ok();
        assert_eq!(parsed.as_ref().map(|n| (n.db(), n.collection())), expected);
    }
}
