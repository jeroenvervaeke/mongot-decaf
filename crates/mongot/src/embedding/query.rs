//! Queries on autoEmbed fields: a query on a source path becomes a query on the embeddings that
//! the materialized view keeps for that path. A text is embedded first; a vector must have the
//! type the embeddings are stored as.

use heck::ToLowerCamelCase;

use super::Embedder;
use super::voyage::EmbedError;
use crate::definition::{AUTO_EMBED_ROOT, AutoEmbed, AutoEmbedding, EmbedQuantization, IndexKind};
use crate::engine::vector::Vector;
use crate::live::LiveIndex;
use crate::metrics::commands::QUERIES;
use crate::models;
use crate::query::Operator;
use crate::query::vector::{Criteria, VectorQuery};

/// Resolves the query of a `vectorSearch` command (`VectorQueryEmbedder`). `expected_model` is
/// the model that a router embedded the query with. Gives the model that embedded a text.
pub async fn resolve_command(
    embedder: Option<&Embedder>,
    index: &LiveIndex,
    query: &mut VectorQuery,
    expected_model: Option<&str>,
) -> Result<Option<&'static str>, String> {
    check_not_reserved(&query.criteria.path)?;
    let embedding = match (index.stored.identity.kind, &index.embedding) {
        // `VectorSearchStageAutoEmbedValidator`: the command cannot read the autoEmbed fields of
        // a search index.
        (IndexKind::Search, Some(embedding)) => {
            if embedding.only_embeds(&query.criteria.path) {
                return Err(format!(
                    "$vectorSearch cannot query type:autoEmbed fields in search index '{}'. Use the vectorSearch operator in $search instead.",
                    query.index
                ));
            }
            query.filter_paths().into_iter().try_for_each(|path| check_not_only_embedded(embedding, path))?;
            None
        }
        (_, embedding) => embedding.as_ref(),
    };
    let criteria = &mut query.criteria;
    let path = &criteria.path;
    let text_field = index.texts.iter().find(|field| field.path == *path);
    let field = embedding.and_then(|embedding| embedding.field(path)).or(text_field);
    let model = match (&criteria.text, field) {
        (None, None) => return Ok(None),
        (None, Some(field)) => {
            check_type(field, &criteria.vector)?;
            None
        }
        (Some(_), None) if embedding.is_none() && index.texts.is_empty() => {
            return Err(format!(
                "Path '{path}' is not an auto-embed field; 'query' cannot be used as the vector input. Supply 'queryVector' for this field."
            ));
        }
        (Some(_), None) => return Err(format!("Path '{path}' is not defined in Automated Embedding index '{}'", query.index)),
        (Some((text, model)), Some(field)) => {
            let model = models::for_query(&field.model, model.as_deref())?.name;
            if text.is_empty() {
                return Err("'query' field cannot be empty when querying Automated Embedding index".to_owned());
            }
            let embedder = embedder.ok_or("Embedding service not initialized.")?;
            criteria.vector = embedder.embed_query(field, model, text).await.map_err(|e| match e {
                // A request the provider refuses for good is reported as the reference wraps it.
                EmbedError::InvalidRequest(_) => format!("Got error when embedding query: Optional[{e}]"),
                other => other.to_string(),
            })?;
            Some(model)
        }
    };
    if let (Some(expected), Some(field)) = (expected_model, field)
        && expected != model.unwrap_or(&field.model)
    {
        QUERIES.other_embedding_model.inc();
    }
    read_view(criteria);
    Ok(model)
}

/// Resolves an operator of `$search` on an index with autoEmbed fields (`SearchAutoEmbeddingHelper`,
/// `AutoEmbedQueryPathValidator`).
pub async fn resolve_operator(embedder: Option<&Embedder>, index: &LiveIndex, operator: &mut dyn Operator) -> Result<(), String> {
    let Some(embedding) = &index.embedding else {
        return Ok(());
    };
    let paths = read_paths(operator);
    paths.iter().try_for_each(|path| check_not_reserved(path))?;
    for path in &paths {
        check_not_only_embedded(embedding, path)?;
        if embedding.empties(path) {
            return Err(format!(
                "Path '{path}' only contains type:autoEmbed fields, which can only be queried with the vectorSearch operator. To query it, \
                 also index one of its fields with another type, such as string."
            ));
        }
    }
    let Some(criteria) = operator.criteria() else {
        return Ok(());
    };
    check_not_reserved(&criteria.path)?;
    match (&criteria.text, embedding.field(&criteria.path)) {
        (None, None) => return Ok(()),
        (None, Some(field)) => check_type(field, &criteria.vector)?,
        (Some(_), None) => return Err(format!("No auto-embedding model configured for field path '{}'", criteria.path)),
        (Some((text, model)), Some(field)) => {
            let model = models::for_query(&field.model, model.as_deref())?.name;
            let embedder = embedder.ok_or("Embedding service not initialized for search auto-embedding")?;
            criteria.vector = embedder.embed_query(field, model, text).await.map_err(|e| match e {
                EmbedError::InvalidRequest(_) => format!("Failed to embed query text: {e}"),
                other => other.to_string(),
            })?;
        }
    }
    read_view(criteria);
    Ok(())
}

/// Points a query at the embeddings of its path.
fn read_view(criteria: &mut Criteria) {
    criteria.path = format!("{AUTO_EMBED_ROOT}.{}", criteria.path);
    criteria.text = None;
}

/// Every path the operator and the operators inside it read, except those of vector searches.
fn read_paths(operator: &dyn Operator) -> Vec<String> {
    let own = operator.paths().unwrap_or_default();
    own.all().chain(operator.children().into_iter().flat_map(|child| read_paths(child))).collect()
}

fn check_not_reserved(path: &str) -> Result<(), String> {
    if path == AUTO_EMBED_ROOT || path.strip_prefix(AUTO_EMBED_ROOT).is_some_and(|rest| rest.starts_with('.')) {
        return Err(format!(
            "Path '{path}' is reserved for internal automated embeddings fields. Query the field by its source path instead."
        ));
    }
    Ok(())
}

fn check_not_only_embedded(embedding: &AutoEmbedding, path: &str) -> Result<(), String> {
    if embedding.only_embeds(path) {
        return Err(format!(
            "Path '{path}' is a type:autoEmbed field and can only be queried with the vectorSearch operator. To use it in other operators, \
             filters, sort, highlight, or facets, also index it with another type, such as string."
        ));
    }
    Ok(())
}

/// `AutoEmbedQueryVectorReconciler`: a query vector must have the type of the stored embeddings.
fn check_type(field: &AutoEmbed, vector: &Vector) -> Result<(), String> {
    let quantization = field.quantization.unwrap_or(EmbedQuantization::Float);
    let (stored, input) = match quantization {
        EmbedQuantization::Float | EmbedQuantization::Binary => ("float32", "an array of numbers or a BSON vector of type float32"),
        EmbedQuantization::Scalar => ("int8", "a BSON vector of type int8"),
        EmbedQuantization::BinaryNoRescore => ("packedBit", "a BSON vector of type packedBit"),
    };
    let given = match vector {
        Vector::Float(_) => "float32",
        Vector::Float16(_) => "float16",
        Vector::Int8(_) => "int8",
        Vector::Bit(_) => "packedBit",
    };
    if given == stored {
        return Ok(());
    }
    let (path, quantization) = (&field.path, format!("{quantization:?}").to_lower_camel_case());
    Err(format!(
        "queryVector of type {given} cannot be used with autoEmbed quantization '{quantization}' on path '{path}', which indexes {stored} \
         embeddings. Provide {input}, or use 'query' with text so the query embedding is generated automatically."
    ))
}
