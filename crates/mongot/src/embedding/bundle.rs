//! The provider requests for a bundle of documents (`EmbeddingIndexingWorkScheduler`): one per
//! batch key, with each text once. The reference collects the texts in a `HashSet`, so their
//! order within a request is not the reference's.

use std::collections::HashMap;

use bson::Bson;
use indexmap::IndexSet;

use super::Embedder;
use crate::definition::AutoEmbed;
use crate::metrics::embedding::Workload;
use crate::models::BATCH_SIZE;
use crate::replication::mongod::Failure;

/// The positions of the documents that want texts, in bundles of at most [`BATCH_SIZE`]
/// (`MAX_AUTO_EMBED_DOCUMENT_BUNDLE_SIZE`). A document without texts is in none.
pub fn bundles(wants: impl IntoIterator<Item = bool>) -> Vec<Vec<usize>> {
    let wanting: Vec<usize> = wants.into_iter().enumerate().filter_map(|(position, wants)| wants.then_some(position)).collect();
    wanting.chunks(BATCH_SIZE).map(<[usize]>::to_vec).collect()
}

/// The embeddings of one bundle, by batch key and text.
pub struct Embeddings<'a>(Vec<(&'a AutoEmbed, HashMap<&'a str, Bson>)>);

impl Embeddings<'_> {
    /// The embedding of `text` by the model, dimensions and quantization of `field`.
    pub fn get(&self, field: &AutoEmbed, text: &str) -> Option<&Bson> {
        self.0.iter().find(|(key, _)| same_batch(key, field))?.1.get(text)
    }
}

impl Embedder {
    /// Embeds the texts that the documents of one bundle want, with one request per batch key
    /// (`getTextValueBundles`, `getEmbeddings`).
    pub async fn embed_bundle<'a>(
        &self,
        wanted: impl IntoIterator<Item = (&'a AutoEmbed, &'a str)>,
        workload: Workload,
    ) -> Result<Embeddings<'a>, Failure> {
        let mut embeddings = Vec::new();
        for (field, texts) in requests(wanted) {
            let texts: Vec<&str> = texts.into_iter().collect();
            let vectors = self.embed_documents(field, &texts, workload).await?;
            embeddings.push((field, texts.into_iter().zip(vectors).collect()));
        }
        Ok(Embeddings(embeddings))
    }
}

/// The texts per batch key, each once (`mergeTextsByBatchKey`).
fn requests<'a>(wanted: impl IntoIterator<Item = (&'a AutoEmbed, &'a str)>) -> Vec<(&'a AutoEmbed, IndexSet<&'a str>)> {
    let mut requests: Vec<(&AutoEmbed, IndexSet<&str>)> = Vec::new();
    for (field, text) in wanted {
        match requests.iter_mut().find(|(key, _)| same_batch(key, field)) {
            Some((_, texts)) => {
                texts.insert(text);
            }
            None => requests.push((field, IndexSet::from([text]))),
        }
    }
    requests
}

/// `EmbedConfigurationForBatch`: fields share a request when their model, dimensions and
/// quantization are the same.
fn same_batch(one: &AutoEmbed, other: &AutoEmbed) -> bool {
    (&one.model, &one.num_dimensions, &one.quantization) == (&other.model, &other.num_dimensions, &other.quantization)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bson::{Document, doc};

    use super::*;
    use crate::definition::{AUTO_EMBED_ROOT, EmbedQuantization, get};
    use crate::embedding::stand_in::{self, Requests};

    #[test]
    fn bundles_hold_a_thousand_documents_that_want_texts() {
        let wants = (0..2003).map(|position| position != 5 && position < 2002);
        let bundles = bundles(wants);
        assert_eq!(bundles.iter().map(Vec::len).collect::<Vec<_>>(), [1000, 1000, 1]);
        assert_eq!((bundles[0][5], bundles[1][0], bundles[2][0]), (6, 1001, 2001));
    }

    #[test]
    fn fields_of_one_batch_key_share_a_request_with_each_text_once() {
        let title = stand_in::field("title", 4, EmbedQuantization::Float);
        let plot = stand_in::field("plot", 4, EmbedQuantization::Float);
        let small = stand_in::field("summary", 2, EmbedQuantization::Float);
        let binary = stand_in::field("tagline", 4, EmbedQuantization::Binary);
        let wanted = [(&title, "a"), (&plot, "b"), (&plot, "a"), (&small, "a"), (&binary, "a"), (&title, "b")];
        let requests: Vec<(&str, Vec<&str>)> =
            requests(wanted).into_iter().map(|(field, texts)| (field.path.as_str(), texts.into_iter().collect())).collect();
        assert_eq!(requests, [("title", vec!["a", "b"]), ("summary", vec!["a"]), ("tagline", vec!["a"])]);
    }

    #[tokio::test]
    async fn documents_with_texts_are_embedded_in_bundles_of_a_thousand_with_one_request_per_batch_key() {
        let requests = Arc::new(Requests::default());
        let embedder = stand_in::embedder(stand_in::provider(requests.clone()).await, 1);
        let fields = [stand_in::field("plot", 1, EmbedQuantization::Float), stand_in::field("title", 1, EmbedQuantization::Float)];
        let mut documents: Vec<Document> =
            (0..1500).map(|i| doc! {"_id": i, "title": format!("t{}", i % 3), "plot": format!("p{i}")}).collect();
        documents.insert(700, doc! {"_id": "untitled"});
        let mut targets: Vec<&mut Document> = documents.iter_mut().collect();
        embedder.embed_into(&fields, &mut targets, Workload::CollectionScan).await.unwrap();
        let inputs = requests.inputs.lock().unwrap().clone();
        // The first bundle wants t0, t1, t2 and p0 to p999: more than one request holds.
        assert_eq!(inputs.iter().map(Vec::len).collect::<Vec<_>>(), [1000, 3, 503]);
        let mut sent: Vec<&String> = inputs.iter().flatten().collect();
        sent.sort();
        sent.dedup();
        assert_eq!(sent.len(), 1503);
        let embedded = |document: &Document, path: &str| get(document, &format!("{AUTO_EMBED_ROOT}.{path}")).is_some();
        assert!(
            documents
                .iter()
                .filter(|document| document.contains_key("title"))
                .all(|document| embedded(document, "title") && embedded(document, "plot"))
        );
        assert!(!embedded(&documents[700], "title"));
    }
}
