//! Synonym mappings: Lucene's `SynonymMap` with `SynonymGraphFilter`.

use std::collections::HashMap;
use std::sync::Arc;

use bson::Document;
use serde::Deserialize;

use crate::analysis::Analyzer;
use crate::bsonx::{self, Context};
use crate::definition::{NonEmptyList, NotBlank};
use crate::model::{Detail, SynonymStatus};

/// A document of a synonym source collection (`SynonymDocument`). With `explicit`, each input
/// stands for all synonyms; with `equivalent`, each synonym stands for all of them. Other fields
/// are ignored.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SynonymDocument {
    mapping_type: MappingType,
    synonyms: NonEmptyList<NotBlank>,
    input: Option<NonEmptyList<NotBlank>>,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
enum MappingType {
    Equivalent,
    Explicit,
}

/// The state of one synonym mapping, with its synonyms once its collection was read.
#[derive(Debug, Clone)]
pub struct Synonyms {
    pub status: Detail<SynonymStatus>,
    pub mapping: Option<SynonymMapping>,
}

/// A synonym mapping of an index, built from the documents of its source collection.
#[derive(Debug, Clone)]
pub struct SynonymMapping {
    /// The analyzer of the mapping. It only applies to fields searched with the same analyzer.
    pub analyzer: Analyzer,
    /// The synonyms of a sequence of terms, without duplicates, in the order the documents give
    /// them (Lucene's `SynonymMap`).
    outputs: Arc<HashMap<Vec<String>, Vec<Vec<String>>>>,
}

/// A stretch of a query between two points every reading of it passes (the articulation points
/// of Lucene's token graph): the alternative term sequences, the original one last.
#[derive(Debug, PartialEq)]
pub struct Stretch {
    pub position_increment: u32,
    pub paths: Vec<Vec<String>>,
}

/// The term sequences of the inputs and of the synonyms of a synonym document.
type Entry = (Vec<Vec<String>>, Vec<Vec<String>>);

impl SynonymMapping {
    /// The mapping of the documents of a source collection, or why the first invalid one makes
    /// it invalid.
    pub fn new(analyzer: Analyzer, documents: &[Document]) -> Result<Self, String> {
        let mut outputs: HashMap<Vec<String>, Vec<Vec<String>>> = HashMap::new();
        for document in documents {
            let (inputs, synonyms) = entry(&analyzer, document)?;
            for input in inputs {
                let known = outputs.entry(input).or_default();
                for synonym in &synonyms {
                    if !known.contains(synonym) {
                        known.push(synonym.clone());
                    }
                }
            }
        }
        Ok(Self { analyzer, outputs: Arc::new(outputs) })
    }

    /// The graph of `text` (`SynonymGraphFilter`): at each term the longest run of terms that has
    /// synonyms is replaced by its synonyms and itself.
    pub fn analyze(&self, text: &str) -> Vec<Stretch> {
        let tokens = self.analyzer.analyze(text);
        let longest = self.outputs.keys().map(Vec::len).max().unwrap_or(0);
        let mut segments = Vec::new();
        let mut rest = tokens.as_slice();
        while let Some(first) = rest.first() {
            let run = |length: usize| Some(rest.get(..length)?.iter().map(|token| token.term.clone()).collect::<Vec<_>>());
            let matched = (1..=longest).rev().filter_map(run).find_map(|run| Some((self.outputs.get(&run)?, run)));
            let (synonyms, run) = matched.map_or_else(|| (&[][..], vec![first.term.clone()]), |(synonyms, run)| (synonyms.as_slice(), run));
            rest = rest.get(run.len()..).unwrap_or_default();
            let paths = synonyms.iter().cloned().chain([run]).collect();
            // The filter forgets the words removed before one that has synonyms.
            let position_increment = if synonyms.is_empty() { first.position_increment } else { 1 };
            segments.push(Stretch { position_increment, paths });
        }
        segments
    }
}

/// `SynonymDocument.fromBson`, then `LuceneSynonymMapBuilder`: the fields are checked first,
/// then the inputs are analyzed, then the synonyms.
fn entry(analyzer: &Analyzer, document: &Document) -> Result<Entry, String> {
    // The message has no `_id`: the feature flag for that is off (`Feature.LOGGABLE_DOCUMENT_ID`).
    let invalid = |problem: String| format!("failed to analyze string in synonym document: {problem}");
    let all = |texts: &NonEmptyList<NotBlank>| {
        texts.0.iter().map(|NotBlank(text)| terms(analyzer, text).map_err(&invalid)).collect::<Result<Vec<_>, _>>()
    };
    // An equivalent mapping has no input, whatever the field holds.
    let known: &[&str] = match document.get_str("mappingType") {
        Ok("equivalent") => &["mappingType", "synonyms"],
        _ => &["mappingType", "synonyms", "input"],
    };
    let fields = document.iter().filter(|(key, _)| known.contains(&key.as_str()));
    let fields: Document = fields.map(|(key, value)| (key.clone(), value.clone())).collect();
    let parsed: SynonymDocument = bsonx::from_document(&Context::root(), &fields).map_err(|e| invalid(e.to_string()))?;
    let inputs = match (&parsed.mapping_type, &parsed.input) {
        (MappingType::Equivalent, _) => None,
        (MappingType::Explicit, Some(input)) => Some(all(input)?),
        (MappingType::Explicit, None) => return Err(invalid("\"input\" is required".to_owned())),
    };
    let synonyms = all(&parsed.synonyms)?;
    Ok((inputs.unwrap_or_else(|| synonyms.clone()), synonyms))
}

/// The terms of a synonym, as `SynonymMap.Parser.analyze` accepts them.
fn terms(analyzer: &Analyzer, text: &str) -> Result<Vec<String>, String> {
    let tokens = analyzer.analyze(text);
    if let Some(token) = tokens.iter().find(|token| token.term.is_empty() || token.position_increment != 1) {
        if token.term.is_empty() {
            return Err(format!("term: {text} analyzed to a zero-length token"));
        }
        let (term, increment) = (&token.term, token.position_increment);
        return Err(format!("term: {text} analyzed to a token ({term}) with position increment != 1 (got: {increment})"));
    }
    if tokens.is_empty() {
        return Err(format!("term: {text} was completely eliminated by analyzer"));
    }
    Ok(tokens.into_iter().map(|token| token.term).collect())
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;

    fn mapping(documents: &[Document]) -> Result<SynonymMapping, String> {
        SynonymMapping::new(Analyzer::stock("lucene.english").unwrap(), documents)
    }

    /// Each stretch as its position increment and its paths, the words of a path joined by `+`.
    #[rstest::rstest]
    #[case("red car", "1:red 1:car|automobil|car")]
    #[case("a vehicle", "1:car|truck|big+rig|vehicl")]
    #[case("truck", "1:truck")]
    #[case("my big rig rolls", "1:my 1:lorri|big+rig 1:roll")]
    #[case("big deal", "1:big 1:deal")]
    #[case("lake", "1:lake|pond|lake")]
    fn the_longest_run_with_synonyms_becomes_alternative_paths(#[case] text: &str, #[case] expected: &str) {
        let documents = [
            doc! {"_id": 1, "mappingType": "equivalent", "synonyms": ["Car", "automobile"], "note": "ignored"},
            doc! {"mappingType": "explicit", "input": ["vehicle"], "synonyms": ["car", "truck", "big rig"]},
            doc! {"mappingType": "explicit", "input": ["big rig"], "synonyms": ["lorry"]},
            doc! {"mappingType": "equivalent", "synonyms": ["lake", "pond", "lakes"]},
        ];
        let paths = |segment: &Stretch| segment.paths.iter().map(|path| path.join("+")).collect::<Vec<_>>().join("|");
        let graph = mapping(&documents).unwrap().analyze(text);
        let graph: Vec<String> = graph.iter().map(|segment| format!("{}:{}", segment.position_increment, paths(segment))).collect();
        assert_eq!(graph.join(" "), expected);
    }

    #[test]
    fn the_input_of_an_equivalent_mapping_is_not_read() {
        assert!(mapping(&[doc! {"mappingType": "equivalent", "synonyms": ["a1", "b1"], "input": []}]).is_ok());
    }

    #[rstest::rstest]
    #[case(doc! {"synonyms": ["a"]}, "\"mappingType\" is required")]
    #[case(doc! {"_id": bson::oid::ObjectId::new(), "mappingType": null, "synonyms": ["a1"]}, "\"mappingType\" is required")]
    #[case(doc! {"mappingType": "explicit", "synonyms": ["a1"], "input": [5]}, "\"input[0]\" must be a string")]
    #[case(doc! {"mappingType": "explicit", "synonyms": [""], "input": []}, "\"synonyms[0]\" cannot be blank")]
    #[case(doc! {"mappingType": "explicit", "synonyms": ["the"], "input": ["a"]}, "term: a was completely eliminated by analyzer")]
    #[case(doc! {"mappingType": "both", "synonyms": ["a"]}, "\"mappingType\" must be one of [equivalent, explicit]")]
    #[case(doc! {"mappingType": "explicit", "synonyms": ["a"]}, "\"input\" is required")]
    #[case(doc! {"mappingType": "equivalent", "synonyms": []}, "\"synonyms\" cannot be empty")]
    #[case(doc! {"mappingType": "equivalent", "synonyms": ["a", " "]}, "\"synonyms[1]\" cannot be blank")]
    #[case(doc! {"mappingType": "equivalent", "synonyms": "a"}, "\"synonyms\" must be a array")]
    #[case(doc! {"mappingType": "equivalent", "synonyms": ["car", "the"]}, "term: the was completely eliminated by analyzer")]
    #[case(doc! {"mappingType": "equivalent", "synonyms": ["out of order"]}, "term: out of order analyzed to a token (order) with position increment != 1 (got: 2)")]
    fn an_invalid_document_fails_the_mapping(#[case] document: Document, #[case] problem: &str) {
        let expected = format!("failed to analyze string in synonym document: {problem}");
        assert_eq!(mapping(&[document]).map(|_| ()), Err(expected));
    }
}
