//! What a vector query needs to know of an index definition: its vector fields, the paths a
//! filter may use, the nested root and the stored source.

use bson::{Bson, Document};

use super::Vector;
use crate::bsonx::DocumentOr;
use crate::definition::{
    AUTO_EMBED_ROOT, AutoEmbed, EmbedQuantization, FieldType, HnswOptions, IndexDefinition, IndexingMethod, Quantization, StoredSource,
    VectorData, VectorField, VectorSimilarity, walk,
};

/// A field that holds vectors.
#[derive(Debug)]
pub struct Field {
    pub path: String,
    pub dimensions: usize,
    pub similarity: VectorSimilarity,
    pub quantization: Quantization,
    /// How the graph of the field is built; `None` for a field that is always scanned.
    pub graph: Option<GraphOptions>,
    /// The field lies below the nested root: a document has one vector per nested document.
    pub nested: bool,
    /// The vectors are embeddings of the text at the path, the form before autoEmbed.
    pub of_text: bool,
}

/// `hnswOptions`: the links of a row in the graph, and the beam that finds them.
#[derive(Debug, Clone, Copy)]
pub struct GraphOptions {
    pub links: usize,
    pub build_beam: usize,
}

impl GraphOptions {
    fn new(method: &IndexingMethod, options: Option<&HnswOptions>) -> Option<Self> {
        let given = |count: Option<i32>, default| count.and_then(|count| usize::try_from(count).ok()).unwrap_or(default);
        let links = given(options.and_then(|options| Some(options.max_edges.as_ref()?.0)), 16);
        let build_beam = given(options.and_then(|options| Some(options.num_edge_candidates.as_ref()?.0)), 100);
        (*method == IndexingMethod::Hnsw).then_some(Self { links, build_beam })
    }
}

/// The vectors and the stored fields of a document, read and ready to be added to an index.
#[derive(Debug)]
pub struct Row {
    /// The vectors of each field of the schema.
    pub vectors: Vec<Vec<Vector>>,
    pub stored: Option<Document>,
}

#[derive(Debug, Default)]
pub struct Schema {
    pub fields: Vec<Field>,
    pub nested_root: Option<String>,
    /// A search index: a filter needs a path indexed as the type of its value.
    pub typed_filters: bool,
    stored: Option<StoredSource>,
}

impl From<&IndexDefinition> for Schema {
    fn from(definition: &IndexDefinition) -> Self {
        let typed_filters = matches!(definition, IndexDefinition::Search(_));
        let mut schema = Self { typed_filters, ..Self::default() };
        let dimensions = |count: i32| usize::try_from(count).unwrap_or_default();
        match definition {
            IndexDefinition::Vector(vector) => {
                schema.nested_root.clone_from(&vector.nested_root);
                for field in &vector.fields.0 {
                    match &field.0 {
                        VectorField::Vector(data) => schema.fields.push(Field {
                            path: data.path.clone(),
                            dimensions: dimensions(data.num_dimensions.0),
                            similarity: data.similarity,
                            quantization: data.quantization,
                            graph: GraphOptions::new(&data.indexing_method, data.hnsw_options.as_ref()),
                            nested: schema.is_nested(&data.path),
                            of_text: false,
                        }),
                        VectorField::AutoEmbed(embed) => schema.fields.push(Field::embedded(embed)),
                        VectorField::Text(_) => {}
                        VectorField::Filter(_) | VectorField::EmbeddedDocuments(_) => {}
                    }
                }
                schema.fields.extend(definition.text_fields().iter().map(|text| Field { of_text: true, ..Field::embedded(text) }));
                schema.stored.clone_from(&vector.stored_source);
            }
            IndexDefinition::Search(search) => {
                walk(&search.mappings.fields, "", 0, &mut |path, field, _| {
                    schema.fields.extend(field.0.0.iter().filter_map(|kind| {
                        let (dimensions, similarity, quantization, graph) = match &kind.0 {
                            FieldType::KnnVector(knn) => {
                                (knn.dimensions.0, knn.similarity, Quantization::None, GraphOptions::new(&IndexingMethod::Hnsw, None))
                            }
                            FieldType::Vector(options) => {
                                let mut options = options.clone();
                                options.insert("path", path.as_str());
                                let data: VectorData = bson::deserialize_from_document(options).ok()?;
                                let graph = GraphOptions::new(&data.indexing_method, data.hnsw_options.as_ref());
                                (data.num_dimensions.0, data.similarity, data.quantization, graph)
                            }
                            FieldType::AutoEmbed(options) => return AutoEmbed::at(&path, options).as_ref().map(Field::embedded),
                            _ => return None,
                        };
                        let dimensions = usize::try_from(dimensions).unwrap_or_default();
                        Some(Field { path: path.clone(), dimensions, similarity, quantization, graph, nested: false, of_text: false })
                    }));
                });
                schema.stored.clone_from(&search.stored_source);
            }
        }
        schema
    }
}

impl Field {
    /// The embeddings of a field. The index is built from the materialized view, which keeps the
    /// embedding of `path` at `_autoEmbed.<path>`.
    fn embedded(embed: &AutoEmbed) -> Self {
        Self {
            path: format!("{AUTO_EMBED_ROOT}.{}", embed.path),
            dimensions: usize::try_from(embed.num_dimensions.as_ref().map_or(0, |dimensions| dimensions.0)).unwrap_or_default(),
            similarity: embed.similarity.unwrap_or(VectorSimilarity::Cosine),
            quantization: match embed.quantization {
                Some(EmbedQuantization::Binary) => Quantization::Binary,
                _ => Quantization::None,
            },
            graph: GraphOptions::new(&embed.indexing_method, embed.hnsw_options.as_ref()),
            nested: false,
            of_text: false,
        }
    }
}

impl Schema {
    /// Reads what the index keeps of a document; nothing without an `_id` or a vector field.
    pub fn read(&self, document: &Document) -> Option<Row> {
        document.get("_id").filter(|_| !self.fields.is_empty())?;
        let vectors = |field: &Field| {
            let found = values_at(document, &field.path).into_iter().filter_map(|value| Vector::read(value)?.ok());
            found.take(if field.nested { usize::MAX } else { 1 }).collect()
        };
        Some(Row { vectors: self.fields.iter().map(vectors).collect(), stored: self.stored(document) })
    }

    /// How many Lucene documents of `document` have a vector: the root, and each document below
    /// the nested root (`AbstractDocumentWrapper.addIndexedVectorField`).
    pub fn documents_with_vectors(&self, document: &Document) -> usize {
        let has_vector = |document: &Document, nested: bool, path: &dyn Fn(&str) -> Option<String>| {
            let fields = self.fields.iter().filter(|field| field.nested == nested);
            let paths = fields.filter_map(|field| path(&field.path));
            paths
                .into_iter()
                .any(|path| values_at(document, &path).into_iter().any(|value| Vector::read(value).is_some_and(|read| read.is_ok())))
        };
        let root = usize::from(has_vector(document, false, &|path| Some(path.to_owned())));
        let Some(nested_root) = &self.nested_root else {
            return root;
        };
        let below = |path: &str| path.strip_prefix(nested_root.as_str())?.strip_prefix('.').map(str::to_owned);
        let values = values_at(document, nested_root).into_iter();
        let embedded = values.flat_map(|value| match value {
            Bson::Array(items) => items.iter().filter_map(Bson::as_document).collect(),
            other => other.as_document().into_iter().collect::<Vec<_>>(),
        });
        root + embedded.filter(|embedded| has_vector(embedded, true, &below)).count()
    }

    /// Whether a path lies below the nested root.
    pub fn is_nested(&self, path: &str) -> bool {
        let below = |root: &String| path.strip_prefix(root.as_str()).is_some_and(|rest| rest.starts_with('.'));
        self.nested_root.as_ref().is_some_and(below)
    }

    /// Whether the definition stores any part of the documents.
    pub fn stores_source(&self) -> bool {
        self.stored.as_ref().is_some_and(|stored| !matches!(stored.0, DocumentOr::Other(false)))
    }

    /// The part of a document that `returnStoredSource` returns.
    pub fn stored(&self, document: &Document) -> Option<Document> {
        match &self.stored.as_ref()?.0 {
            DocumentOr::Other(all) => all.then(|| document.clone()),
            DocumentOr::Document(paths) => {
                let listed = paths.include.as_ref().or(paths.exclude.as_ref());
                let mut listed: Vec<&str> = listed.iter().flat_map(|paths| &paths.0).map(|path| path.0.as_str()).collect();
                if paths.include.is_none() && self.fields.iter().any(|field| field.of_text) {
                    // Not in the collection: the index added it.
                    listed.push(AUTO_EMBED_ROOT);
                }
                Some(project(document, "", &listed, paths.include.is_some()))
            }
        }
    }
}

/// The values at a dotted path; arrays of documents on the way are searched in every element.
fn values_at<'a>(document: &'a Document, path: &str) -> Vec<&'a Bson> {
    fn descend<'a>(value: &'a Bson, path: &[&str], found: &mut Vec<&'a Bson>) {
        match (value, path) {
            (leaf, []) => found.push(leaf),
            (Bson::Array(items), _) => items.iter().for_each(|item| descend(item, path, found)),
            (Bson::Document(inner), [key, rest @ ..]) => inner.get(*key).into_iter().for_each(|value| descend(value, rest, found)),
            _ => {}
        }
    }
    let keys: Vec<&str> = path.split('.').collect();
    let mut found = Vec::new();
    if let [first, rest @ ..] = keys.as_slice() {
        document.get(*first).into_iter().for_each(|value| descend(value, rest, &mut found));
    }
    found
}

/// The document with only the listed paths (and `_id`), or without them.
fn project(document: &Document, prefix: &str, paths: &[&str], include: bool) -> Document {
    let kept = |(key, value): (&String, &Bson)| {
        let path = format!("{prefix}{key}");
        let below = format!("{path}.");
        let value = match value {
            _ if paths.contains(&path.as_str()) || path == "_id" => (include || path == "_id").then(|| value.clone()),
            Bson::Document(inner) if paths.iter().any(|listed| listed.starts_with(&below)) => {
                Some(project(inner, &below, paths, include).into())
            }
            _ => (!include).then(|| value.clone()),
        };
        Some((key.clone(), value?))
    };
    document.iter().filter_map(kept).collect()
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;

    #[rstest::rstest]
    #[case::two_sections_with_vectors(bson::doc! {"_id": 1, "sections": [{"v": [1.0, 0.0]}, {"v": [0.0, 1.0]}, {"x": 1}]}, 2)]
    #[case::the_root_and_a_section(bson::doc! {"_id": 1, "top": [1.0, 0.0], "sections": [{"v": [1.0, 0.0], "w": [0.0, 1.0]}]}, 2)]
    #[case::one_section_document(bson::doc! {"_id": 1, "sections": {"v": [1.0, 0.0]}}, 1)]
    #[case::no_vector(bson::doc! {"_id": 1, "sections": [{"v": "text"}]}, 0)]
    fn each_lucene_document_with_a_vector_counts_once(#[case] document: Document, #[case] expected: usize) {
        let fields = bson::bson!([
            {"type": "vector", "path": "top", "numDimensions": 2, "similarity": "euclidean"},
            {"type": "vector", "path": "sections.v", "numDimensions": 2, "similarity": "euclidean"},
            {"type": "vector", "path": "sections.w", "numDimensions": 2, "similarity": "euclidean"},
        ]);
        let definition = doc! {"fields": fields, "nestedRoot": "sections"};
        let schema = Schema::from(&crate::definition::parse_stored(crate::definition::IndexKind::VectorSearch, &definition).unwrap());
        assert_eq!(schema.documents_with_vectors(&document), expected);
    }

    #[test]
    fn values_are_found_through_documents_and_arrays_of_documents() {
        let document = doc! {"a": [{"v": [1, 2]}, {"v": 3}], "b": {"c": 4}};
        assert_eq!(values_at(&document, "a.v"), [&bson::bson!([1, 2]), &Bson::Int32(3)]);
        assert_eq!(values_at(&document, "b.c"), [&Bson::Int32(4)]);
        assert!(values_at(&document, "b.x").is_empty());
    }

    #[test]
    fn a_projection_keeps_or_drops_the_listed_paths() {
        let document = doc! {"_id": 1, "a": {"b": 1, "c": 2}, "d": 3};
        let paths = ["a.b"];
        assert_eq!(project(&document, "", &paths, true), doc! {"_id": 1, "a": {"b": 1}});
        assert_eq!(project(&document, "", &paths, false), doc! {"_id": 1, "a": {"c": 2}, "d": 3});
    }
}
