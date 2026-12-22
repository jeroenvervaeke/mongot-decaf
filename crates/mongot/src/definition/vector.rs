//! The fields of a `vectorSearch` index.

use bson::Document;

use super::VectorDefinition;
use super::rules::{Bounded, Check, Typed, is_default, model, rule, unless};
use crate::bsonx::ParseError;
use crate::models;

model! {
    /// One entry of `fields`. A type that is kept as a `Document` is not modelled: it is stored
    /// and shown as the user wrote it.
    pub enum VectorField {
        Vector(VectorData),
        Filter(FilterField),
        Text(Document),
        EmbeddedDocuments(Document),
        AutoEmbed(AutoEmbed),
    }

    /// A field that holds the vectors to search.
    pub struct VectorData {
        pub path: String,
        pub num_dimensions: Bounded<1, 8192>,
        #[serde(default, skip_serializing_if = "is_default")]
        pub quantization: Quantization,
        pub hnsw_options: Option<HnswOptions>,
        #[serde(default, skip_serializing_if = "is_default")]
        pub indexing_method: IndexingMethod,
        pub similarity: VectorSimilarity,
        #[serde(default, skip_serializing_if = "is_default")]
        pub engine: VectorEngine,
    }

    /// A text field whose embeddings mongot asks the embedding provider for. The dimensions,
    /// quantization and similarity an index leaves out come from the model, see
    /// [`VectorDefinition::resolve`]; stored definitions always have them.
    pub struct AutoEmbed {
        pub path: String,
        /// In lower case once resolved.
        pub model: String,
        pub modality: Modality,
        #[serde(default, skip_serializing_if = "is_default")]
        pub indexing_method: IndexingMethod,
        pub hnsw_options: Option<HnswOptions>,
        pub num_dimensions: Option<Bounded<1, 8192>>,
        pub quantization: Option<EmbedQuantization>,
        pub similarity: Option<VectorSimilarity>,
    }

    /// How the provider encodes an embedding. `Binary` asks for floats and quantizes locally.
    #[derive(Copy)]
    pub enum EmbedQuantization { Float, Scalar, Binary, BinaryNoRescore }

    /// A field that `$vectorSearch` can filter on.
    pub struct FilterField { pub path: String }

    #[derive(Copy)]
    pub enum VectorSimilarity { Euclidean, DotProduct, Cosine }

    #[derive(Default, Copy)]
    pub enum Quantization { #[default] None, Scalar, Binary }

    #[derive(Default)]
    pub enum IndexingMethod { #[default] Hnsw, Flat }

    /// What stores and searches the vectors of a field.
    #[derive(Default)]
    pub enum VectorEngine { #[default] Lucene, Custom }

    /// An absent option has the reference's default: 16 edges, 100 candidates.
    pub struct HnswOptions {
        pub max_edges: Option<Bounded<16, 64>>,
        pub num_edge_candidates: Option<Bounded<100, 3200>>,
    }
}

impl Typed<VectorField> {
    pub fn path(&self) -> &str {
        match &self.0 {
            VectorField::Vector(vector) => &vector.path,
            VectorField::Filter(filter) => &filter.path,
            VectorField::AutoEmbed(embed) => &embed.path,
            VectorField::Text(other) | VectorField::EmbeddedDocuments(other) => other.get_str("path").unwrap_or_default(),
        }
    }
}

impl Check for VectorField {
    fn check(&mut self) -> Result<(), String> {
        let Self::Vector(vector) = self else {
            return Ok(());
        };
        let dimensions = vector.num_dimensions.0;
        if vector.quantization == Quantization::Binary && dimensions % 8 != 0 {
            return Err(format!("numDimensions {dimensions} must be a multiple of 8 for binary quantization"));
        }
        if vector.indexing_method == IndexingMethod::Flat && vector.hnsw_options.is_some() {
            return Err("hnswOptions is only supported with \"indexingMethod: hnsw\".".to_owned());
        }
        Ok(())
    }
}

/// What is wrong with the engines of the vector fields. A custom engine is asked for by a field,
/// or by `indexNamespace` for the whole index, and indexes a single field
/// (`VectorIndexDefinition.validateVectorEngines`, index/definition/VectorIndexDefinition.java:462).
pub(super) fn engine_problem(definition: &VectorDefinition) -> Option<&'static str> {
    const MIXED: &str = "vector fields must all use the same engine; cannot mix custom engine and Lucene vector fields in one index";
    let custom: Vec<Option<bool>> = definition
        .fields
        .0
        .iter()
        .filter_map(|field| match &field.0 {
            VectorField::Vector(vector) => Some(Some(vector.engine == VectorEngine::Custom)),
            VectorField::Filter(_) | VectorField::EmbeddedDocuments(_) => None,
            _ => Some(None),
        })
        .collect();
    let count = custom.iter().filter(|is_custom| **is_custom == Some(true)).count();
    let is_mixed = count > 0 && count != custom.len();
    match definition.index_namespace {
        Some(_) if custom.contains(&None) => Some("indexNamespace is only supported with vector fields of type \"vector\""),
        _ if is_mixed => Some(MIXED),
        Some(_) if custom.len() != 1 => Some("a vectorlite index supports exactly one vector field"),
        None if count > 1 => Some("a custom engine vector index supports exactly one vector field"),
        _ => None,
    }
}

/// The engine of these indexes is not part of the community build. `createSearchIndexes` accepts
/// them, as the reference does, and the stored definition then fails with this message where the
/// reference crashes. Serving them with our engine would ignore `indexNamespace`, which keeps the
/// documents of one tenant from another.
pub(super) fn unsupported_engine(definition: &VectorDefinition) -> Option<String> {
    let is_custom = |field: &Typed<VectorField>| matches!(&field.0, VectorField::Vector(vector) if vector.engine == VectorEngine::Custom);
    let is_unsupported = definition.index_namespace.is_some() || definition.fields.0.iter().any(is_custom);
    is_unsupported.then(|| "Custom vector engine indexes are not supported in the community build".to_owned())
}

rule!(Modality(String = "String"), modality => unless(modality.eq_ignore_ascii_case("text"), "must be 'text'"));

impl AutoEmbed {
    /// The autoEmbed type of the field `path` of a search index.
    pub fn at(path: &str, options: &bson::Document) -> Option<Self> {
        let mut options = options.clone();
        options.insert("path", path);
        let mut embed: Self = bson::deserialize_from_document(options).ok()?;
        embed.resolve().ok()?;
        Some(embed)
    }

    /// Fills in what the field leaves to the model and checks the result
    /// (`VectorAutoEmbedFieldSpecification.resolveWithSimilarityDefaults`). The errors name no
    /// field, as in the reference.
    fn resolve(&mut self) -> Result<(), ParseError> {
        self.model = self.model.to_lowercase();
        self.modality.0 = self.modality.0.to_lowercase();
        if self.num_dimensions.is_none() || self.quantization.is_none() || self.similarity.is_none() {
            models::get(&self.model).map_err(ParseError::plain)?;
        }
        let dimensions = self.num_dimensions.get_or_insert(Bounded(models::OUTPUT_DIMENSIONS)).0;
        let quantization = *self.quantization.get_or_insert(EmbedQuantization::Float);
        let binary = matches!(quantization, EmbedQuantization::Binary | EmbedQuantization::BinaryNoRescore);
        let default = if binary { VectorSimilarity::Euclidean } else { VectorSimilarity::DotProduct };
        let similarity = *self.similarity.get_or_insert(default);
        if quantization == EmbedQuantization::BinaryNoRescore && similarity != VectorSimilarity::Euclidean {
            let name = bson::serialize_to_bson(&similarity).ok();
            let name = name.as_ref().and_then(bson::Bson::as_str).unwrap_or_default();
            let problem = format!("quantization 'binaryNoRescore' only supports 'euclidean' similarity, got '{name}'");
            return Err(ParseError::plain(problem));
        }
        if binary && dimensions % 8 != 0 {
            let name = heck::ToShoutySnakeCase::to_shouty_snake_case(format!("{quantization:?}").as_str());
            let problem = format!("numDimensions must be a multiple of 8 for quantization type {name}; but got {dimensions}");
            return Err(ParseError::plain(problem));
        }
        Ok(())
    }
}

impl VectorDefinition {
    /// The paths of the filter fields.
    pub(super) fn filter_paths(&self) -> impl Iterator<Item = &str> {
        self.fields.0.iter().filter_map(|field| match &field.0 {
            VectorField::Filter(filter) => Some(filter.path.as_str()),
            _ => None,
        })
    }

    /// Resolves every autoEmbed field, see [`AutoEmbed::resolve`].
    pub(super) fn resolve(&mut self) -> Result<(), ParseError> {
        self.fields.0.iter_mut().try_for_each(|field| match &mut field.0 {
            VectorField::AutoEmbed(embed) => embed.resolve(),
            _ => Ok(()),
        })
    }
}
