//! `sort` of a search index: the order in which the index keeps its documents.

use bson::Document;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::rules::{model, rule, unless};
use crate::bsonx::DocumentOr;

/// The sort fields by path, most significant first.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(from = "IndexMap<String, DocumentOr<SortOrder, SortOptions>>")]
pub struct Sort(pub IndexMap<String, SortOptions>);

rule!(
    /// 1 for ascending or -1 for descending. A fraction does not count, as in Java's `intValue`.
    SortOrder(f64 = "f64"),
    direction => unless(direction.trunc().abs() == 1.0, "sort order must be 1 or -1")
);

model! {
    /// How one field sorts. Without `no_data`, documents without a value sort lowest.
    #[derive(Default)]
    pub struct SortOptions {
        pub order: Option<SortOrder>,
        #[serde(rename = "$meta")]
        pub meta: Option<Meta>,
        pub no_data: Option<NoData>,
        pub embedded_document: Option<EmbeddedScope>,
    }

    /// What to sort by instead of the value of the field.
    pub enum Meta { SearchScore }

    /// Where documents without a value for the sort field go.
    pub enum NoData { Lowest, Highest }

    pub struct EmbeddedScope {
        pub path: String,
        #[serde(deserialize_with = "crate::bsonx::document")]
        pub operator: Document,
    }
}

/// A bare number is the order of a sort by value.
impl From<IndexMap<String, DocumentOr<SortOrder, SortOptions>>> for Sort {
    fn from(fields: IndexMap<String, DocumentOr<SortOrder, SortOptions>>) -> Self {
        let options = |options| match options {
            DocumentOr::Other(order) => SortOptions { order: Some(order), ..SortOptions::default() },
            DocumentOr::Document(options) => options,
        };
        Self(fields.into_iter().map(|(path, given)| (path, options(given))).collect())
    }
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;
    use crate::bsonx::{Context, from_document};

    /// The operator keeps a value that looks like Extended JSON as the user wrote it.
    #[test]
    fn an_embedded_scope_keeps_its_operator_as_it_is() {
        let operator = doc! {"equals": {"path": "e.n", "value": {"$numberLong": "5"}}};
        let scope: EmbeddedScope = from_document(&Context::root(), &doc! {"path": "e", "operator": operator.clone()}).unwrap();
        assert_eq!(scope.operator, operator);
    }
}
