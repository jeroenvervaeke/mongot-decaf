//! The internal index definition as it is stored in the catalog: an index's identity around its
//! definition fields (`IndexDefinition.fromBson`, `SearchIndexDefinition.toBson`).

use bson::{Bson, Document, doc};
use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::bsonx::{self, Context, Id, ParseError, Parsed};
use crate::definition::{self, IndexDefinition, IndexKind};
use crate::model::CatalogEntry;
use crate::view::View;

/// The format of `definitionVersionCreatedAt`, in GMT.
const CREATED_AT_FORMAT: &str = "%Y-%m-%dT%H:%M:%SZ";

/// Whether a stored definition may have fields this mongot does not know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownFields {
    Reject,
    Allow,
}

/// Everything of a stored definition but the definition fields, in the order the reference
/// reads it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    /// Written for vector indexes only; a definition without it is a search index.
    #[serde(rename = "type", default)]
    pub kind: IndexKind,
    #[serde(rename = "indexID")]
    pub index_id: Id,
    index_feature_version: Option<i32>,
    #[serde(deserialize_with = "bsonx::non_empty")]
    pub name: String,
    #[serde(deserialize_with = "bsonx::non_empty")]
    pub database: String,
    /// The source collection, also for an index on a view.
    #[serde(rename = "lastObservedCollectionName", deserialize_with = "bsonx::non_empty")]
    pub collection: String,
    #[serde(rename = "collectionUUID", deserialize_with = "bsonx::uuid")]
    pub collection_uuid: bson::Uuid,
    pub view: Option<View>,
    pub definition_version: Option<i64>,
    #[serde(default, deserialize_with = "created_at_text")]
    definition_version_created_at: Option<String>,
    materialized_view_name_format_version: Option<i64>,
    definition_version_id: Option<IgnoredAny>,
    #[serde(rename = "indexIDAtCreationTime")]
    index_id_at_creation_time: Option<IgnoredAny>,
    auto_embedding_definition_version: Option<IgnoredAny>,
}

/// What can be read of any stored definition, also of one that does not parse in full.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lineage {
    #[serde(rename = "type", default)]
    pub kind: IndexKind,
    pub view: Option<View>,
    pub definition_version: Option<i64>,
    pub materialized_view_name_format_version: Option<i64>,
}

impl Lineage {
    pub fn read(stored: &Document) -> Parsed<Self> {
        bsonx::from_open_document(&Context::root(), stored)
    }

    /// The stored definition of generation `version` of the index of `entry`, which keeps the
    /// view. The source collection is `namespace`.
    pub fn next(&self, entry: &CatalogEntry, namespace: (&str, &str), version: i64, new: &IndexDefinition) -> Document {
        let mut stored = Document::new();
        if new.kind() == IndexKind::VectorSearch {
            stored.insert("type", "vectorSearch");
        }
        stored.extend(doc! {
            "indexID": entry.index_id,
            "name": &entry.key.index_name,
            "database": namespace.0,
            "lastObservedCollectionName": namespace.1,
            "collectionUUID": entry.key.collection_uuid,
        });
        if let Some(view) = &self.view {
            stored.insert("view", view.to_document());
        }
        stored.extend(new.to_internal());
        let now = jiff::Timestamp::now().strftime(CREATED_AT_FORMAT).to_string();
        stored.extend(doc! {
            "indexFeatureVersion": 4,
            "definitionVersion": version,
            "definitionVersionCreatedAt": now,
            "materializedViewNameFormatVersion": self.materialized_view_name_format_version.unwrap_or(1),
        });
        stored
    }
}

/// A stored definition that this mongot understands in full.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredDefinition {
    pub identity: Identity,
    pub definition: IndexDefinition,
}

impl StoredDefinition {
    pub fn parse(stored: &Document, unknown: UnknownFields) -> Parsed<Self> {
        let root = Context::root();
        let kind = Lineage::read(stored)?.kind;
        let is_own = |key: &str| definition::field_names(kind).any(|field| field == key);
        let (own, rest): (Document, Document) = stored.clone().into_iter().partition(|(key, _)| is_own(key));
        let definition = definition::parse_stored(kind, &own)?;
        if kind == IndexKind::VectorSearch && own.get("storedSource") == Some(&Bson::Boolean(true)) {
            return Err(ParseError::plain("storedSource true not allowed for vector indexes"));
        }
        let identity: Identity = match unknown {
            UnknownFields::Reject => bsonx::from_document(&root, &rest)?,
            UnknownFields::Allow => bsonx::from_open_document(&root, &rest)?,
        };
        match &identity.view {
            Some(view) if view.exists && view.effective_pipeline.is_none() => {
                let message = format!("View {} exists but the pipeline is not present", view.name);
                Err(root.child("view").error(message))
            }
            _ => Ok(Self { identity, definition }),
        }
    }
}

/// `definitionVersion` of a stored definition, 0 when it has none.
pub fn version(stored: &Document) -> i64 {
    Lineage::read(stored).unwrap_or_default().definition_version.unwrap_or(0)
}

/// `DateUtil.parseDate`: the text must have the form of [`CREATED_AT_FORMAT`]. The error names
/// the first character that does not fit, as Java's `DateTimeParseException` does.
fn created_at_text<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    const SHAPE: &str = "dddd-dd-ddTdd:dd:ddZ";
    let Some(text) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let fits = |(given, shape): (char, char)| if shape == 'd' { given.is_ascii_digit() } else { given == shape };
    let fitting = text.chars().zip(SHAPE.chars()).take_while(|pair| fits(*pair)).count();
    if fitting == SHAPE.len() && text.len() == SHAPE.len() {
        Ok(Some(text))
    } else {
        Err(serde::de::Error::custom(format!("could not be parsed: Text '{text}' could not be parsed at index {fitting}")))
    }
}

/// `definitionVersionCreatedAt` of a stored definition, now when it has no readable one.
pub fn created_at(stored: &Document) -> bson::DateTime {
    let read = || {
        let raw = stored.get_str("definitionVersionCreatedAt").ok()?;
        let time = jiff::civil::DateTime::strptime(CREATED_AT_FORMAT, raw).ok()?;
        let time = time.to_zoned(jiff::tz::TimeZone::UTC).ok()?.timestamp();
        Some(bson::DateTime::from_millis(time.as_millisecond()))
    };
    read().unwrap_or_else(bson::DateTime::now)
}

impl std::fmt::Display for Identity {
    /// `SearchIndexDefinition.toString` and `VectorIndexDefinition.toString`, which error texts show.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = if self.kind == IndexKind::VectorSearch { "vector index" } else { "index" };
        let collection = match &self.view {
            Some(view) => format!("view '{}' on collection '{}'", view.name, self.collection),
            None => format!("collection {}", self.collection),
        };
        write!(
            f,
            "{} ({kind} {} {collection} ({}) in database {})",
            self.index_id.0.to_hex(),
            self.name,
            self.collection_uuid,
            self.database
        )
    }
}

#[cfg(test)]
mod tests {
    use bson::oid::ObjectId;
    use rstest::rstest;

    use super::*;

    #[test]
    fn an_index_is_described_as_in_the_reference() {
        let id = bson::oid::ObjectId::from_bytes([1; 12]);
        let uuid = bson::Uuid::from_bytes([2; 16]);
        let definition = doc! {
            "indexID": id, "name": "default", "database": "test", "lastObservedCollectionName": "t", "collectionUUID": uuid,
            "mappings": {"dynamic": true},
        };
        let stored = StoredDefinition::parse(&definition, UnknownFields::Reject).unwrap();
        let expected = format!("{} (index default collection t ({uuid}) in database test)", id.to_hex());
        assert_eq!(stored.identity.to_string(), expected);
    }

    fn stored() -> Document {
        doc! {
            "indexID": ObjectId::new(), "name": "default", "database": "test",
            "lastObservedCollectionName": "movies", "collectionUUID": bson::Uuid::new(),
            "mappings": {"dynamic": true}, "definitionVersion": 7_i64,
            "definitionVersionCreatedAt": "2024-01-02T03:04:05Z",
        }
    }

    #[rstest]
    #[case(doc! {"futureField": 1}, "unrecognized field \"futureField\". Expected fields are: ")]
    #[case(doc! {"name": ""}, "\"name\" cannot be empty")]
    #[case(doc! {"definitionVersionCreatedAt": "yesterday"}, "\"definitionVersionCreatedAt\" could not be parsed: Text 'yesterday' could not be parsed at index 0")]
    #[case(doc! {"type": "lexical"}, "\"type\" must be one of [search, vectorSearch]")]
    #[case(doc! {"view": {"name": "v", "exists": true}}, "\"view\" View v exists but the pipeline is not present")]
    #[case(doc! {"type": "vectorSearch", "fields": [{"type": "vector", "path": "v", "numDimensions": 2, "similarity": "euclidean"}], "storedSource": true}, "storedSource true not allowed for vector indexes")]
    fn the_strict_parse_rejects(#[case] change: Document, #[case] message: &str) {
        let mut stored = stored();
        stored.extend(change);
        let error = StoredDefinition::parse(&stored, UnknownFields::Reject).unwrap_err();
        assert!(error.to_string().starts_with(message), "{error}");
    }

    #[rstest]
    #[case(doc! {"futureField": 1}, UnknownFields::Allow)]
    #[case(doc! {"definitionVersionId": ObjectId::new(), "indexIDAtCreationTime": ObjectId::new(), "autoEmbeddingDefinitionVersion": 3_i64}, UnknownFields::Reject)]
    fn the_parse_accepts(#[case] change: Document, #[case] unknown: UnknownFields) {
        let mut stored = stored();
        stored.extend(change);
        assert!(StoredDefinition::parse(&stored, unknown).is_ok());
    }

    #[test]
    fn the_next_generation_reads_back() {
        let entry: CatalogEntry = bson::deserialize_from_document(doc! {
            "_id": {"collectionUuid": bson::Uuid::new(), "indexName": "default"},
            "indexId": ObjectId::new(), "schemaVersion": 1, "definition": stored(),
        })
        .unwrap();
        let old = StoredDefinition::parse(&entry.definition, UnknownFields::Reject).unwrap();
        let lineage = Lineage::read(&entry.definition).unwrap();
        let next = lineage.next(&entry, ("test", "movies"), 8, &old.definition);
        assert_eq!(version(&next), 8);
        assert_eq!(StoredDefinition::parse(&next, UnknownFields::Reject).unwrap().definition, old.definition);
    }

    #[test]
    fn the_creation_time_is_read_as_gmt() {
        assert_eq!(created_at(&stored()).timestamp_millis(), 1_704_164_645_000);
    }
}
