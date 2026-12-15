use std::collections::BTreeMap;

use serde::Deserialize;

use super::Namespace;
use crate::template::Template;

/// The state a scenario starts from.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Setup {
    #[serde(default)]
    pub mongot: MongotSetup,
    #[serde(default)]
    pub mongod: MongodSetup,
    #[serde(default)]
    pub indexes: Vec<IndexSetup>,
    pub embedding: Option<EmbeddingSetup>,
    #[serde(default)]
    pub files: Vec<FileSetup>,
}

/// How mongot is configured and started.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct MongotSetup {
    /// Deep-merged over `base-config.yaml`.
    pub config: Option<serde_norway::Value>,
    #[serde(default)]
    pub flags: Vec<String>,
    #[serde(default)]
    pub no_start: bool,
    #[serde(default)]
    pub feature_flags: BTreeMap<String, serde_norway::Value>,
    #[serde(default)]
    pub dynamic_feature_flags: BTreeMap<String, serde_norway::Value>,
    /// Not settable on any image; scenarios that set it fail with an explanation.
    pub synonym_doc_limit: Option<u64>,
}

/// The initial state of the replica set.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct MongodSetup {
    pub topology: Option<Topology>,
    pub min_version: Option<String>,
    #[serde(default)]
    pub collections: Vec<CollectionSetup>,
    #[serde(default)]
    pub views: Vec<ViewSetup>,
    #[serde(default)]
    pub users: Vec<UserSetup>,
    pub tls: Option<MongodTls>,
}

/// The only topology of the format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Topology {
    ReplicaSet,
}

/// A collection created before mongot starts.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectionSetup {
    pub ns: Namespace,
    pub uuid: Option<uuid::Uuid>,
    #[serde(default)]
    pub docs: Vec<Template>,
    pub collation: Option<Template>,
    pub generate: Option<Generate>,
}

/// `count` copies of `doc`, each with an int32 `_id` set to its position counted from 1.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Generate {
    pub count: u32,
    pub doc: Template,
}

/// A view created before mongot starts.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ViewSetup {
    pub ns: Namespace,
    pub view_on: String,
    pub pipeline: Template,
}

/// A user created on the replica set, next to `mongotUser`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserSetup {
    pub user: String,
    pub pwd: Option<String>,
    pub db: Option<String>,
    pub roles: Template,
}

/// TLS for the replica set, which takes mongot off the proxy.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct MongodTls {
    pub mode: String,
    pub ca_file: Option<String>,
    pub certificate_key_file: Option<String>,
}

/// An index created through `manageSearchIndex` before the steps run.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexSetup {
    pub ns: Namespace,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: IndexType,
    pub definition: Template,
    pub view: Option<Template>,
}

/// The two index types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IndexType {
    Search,
    VectorSearch,
}

impl IndexType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::VectorSearch => "vectorSearch",
        }
    }
}

/// The fake embedding provider.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmbeddingSetup {
    pub model: String,
    pub dimensions: usize,
    pub vector: VectorKind,
    #[serde(default)]
    pub vectors: BTreeMap<String, Vec<f64>>,
}

/// How the fake provider derives vectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VectorKind {
    Hash,
}

/// A file written into the mongot container before it starts.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileSetup {
    pub path: String,
    pub content: String,
    pub mode: Option<String>,
}
