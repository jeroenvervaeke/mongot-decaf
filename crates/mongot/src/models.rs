//! The embedding models an index may name (`EmbeddingModelCatalog`,
//! `config/community/embedding-service-configs.yml`). They are registered at startup only when
//! auto-embedding is configured; until then every lookup fails.

use std::sync::atomic::{AtomicBool, Ordering};

/// One embedding model of the provider.
#[derive(Debug, PartialEq)]
pub struct Model {
    pub name: &'static str,
    /// The models whose query embeddings can be compared with this model's document embeddings.
    pub compatible: &'static [&'static str],
}

/// `numDimensions` when an index does not give it, and the values it may give.
pub const OUTPUT_DIMENSIONS: i32 = 1024;
pub const SUPPORTED_DIMENSIONS: [i32; 4] = [256, 512, 1024, 2048];
/// How many inputs one request may hold.
pub const BATCH_SIZE: usize = 1000;

const MODELS: [Model; 4] = [
    Model { name: "voyage-4", compatible: &["voyage-4-large", "voyage-4-lite"] },
    Model { name: "voyage-4-large", compatible: &["voyage-4", "voyage-4-lite"] },
    Model { name: "voyage-4-lite", compatible: &["voyage-4", "voyage-4-large"] },
    Model { name: "voyage-code-3", compatible: &[] },
];

static REGISTERED: AtomicBool = AtomicBool::new(false);

/// Makes the models known. Called once, when both embedding keys were read.
pub fn register() {
    REGISTERED.store(true, Ordering::Relaxed);
}

/// The registered models, sorted by name.
pub fn registered() -> &'static [Model] {
    if REGISTERED.load(Ordering::Relaxed) { &MODELS } else { &[] }
}

fn names() -> String {
    registered().iter().map(|model| model.name).collect::<Vec<_>>().join(", ")
}

pub fn find(name: &str) -> Option<&'static Model> {
    registered().iter().find(|model| model.name == name)
}

/// The model `name`, or the reference's error for a model that is not registered.
pub fn get(name: &str) -> Result<&'static Model, String> {
    let unknown = || format!("CanonicalModel: {name} not registered yet, supported models are: [{}]", names());
    find(name).ok_or_else(unknown)
}

/// The names of the registered models for an error text, or the reference's words for none.
pub fn supported() -> String {
    if registered().is_empty() { "none (embedding service not configured)".to_owned() } else { names() }
}

/// The model that embeds a query on an index built with `index_model`: the index's own, or the
/// compatible model the query asks for (`SearchAutoEmbeddingHelper.resolveQueryModel`).
pub fn for_query(index_model: &str, requested: Option<&str>) -> Result<&'static Model, String> {
    let index = get(index_model)?;
    let Some(requested) = requested.filter(|name| *name != index_model) else {
        return Ok(index);
    };
    match find(requested) {
        None => Err(format!("model '{requested}' is not allowed. Allowed models are: [{}]", names())),
        Some(model) if index.compatible.contains(&model.name) => Ok(model),
        Some(_) => Err(format!("query model '{requested}' is not compatible with the index model '{index_model}'")),
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(None, Ok("voyage-4"))]
    #[case(Some("voyage-4-lite"), Ok("voyage-4-lite"))]
    #[case(Some("voyage-code-3"), Err("query model 'voyage-code-3' is not compatible with the index model 'voyage-4'"))]
    #[case(Some("foo"), Err("model 'foo' is not allowed. Allowed models are: [voyage-4, voyage-4-large, voyage-4-lite, voyage-code-3]"))]
    fn a_query_is_embedded_with_the_index_model_or_a_compatible_one(#[case] requested: Option<&str>, #[case] expected: Result<&str, &str>) {
        register();
        let resolved = for_query("voyage-4", requested).map(|model| model.name);
        assert_eq!(resolved, expected.map_err(str::to_owned));
    }
}
