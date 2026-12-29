//! What a result row shows of a hit (`SearchResult`): its id or its stored source, highlights
//! and score details. Queries with `returnScope` show embedded documents.

use bson::{Bson, Document};
use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;

use super::Hit;
use super::highlight::{Highlight, Highlighter};
use super::score_details::ScoreDetails;
use super::stored_source::StoredSource;
use crate::engine::{Engine, Query};

/// The fields of a query that say what its rows show.
#[derive(Debug, Default, Deserialize)]
#[serde(rename = "allowUnknownFields", rename_all = "camelCase")]
pub struct Presentation {
    highlight: Option<Highlight>,
    #[serde(default)]
    score_details: bool,
    #[serde(rename = "tracking")]
    _tracking: Option<Tracking>,
    #[serde(default)]
    return_stored_source: bool,
    #[serde(rename = "searchNodePreference")]
    _search_node_preference: Option<NodePreference>,
}

/// The terms a user searched for, kept for analytics of the hosted service.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Tracking {
    #[serde(rename = "searchTerms")]
    _search_terms: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename = "allowUnknownFields")]
struct NodePreference {
    #[serde(rename = "key")]
    _key: crate::query::options::NonEmpty,
}

/// A result row, with its fields in the order of the reply.
#[skip_serializing_none]
#[derive(Serialize)]
pub struct Row {
    #[serde(rename = "_id")]
    id: Option<Bson>,
    #[serde(rename = "$searchScore")]
    score: f64,
    #[serde(rename = "$searchHighlights")]
    highlights: Option<Vec<Document>>,
    #[serde(rename = "$searchScoreDetails")]
    score_details: Option<Document>,
    #[serde(rename = "storedSource")]
    stored_source: Option<Document>,
    #[serde(rename = "$searchSortValues")]
    pub sort_values: Option<Document>,
    #[serde(rename = "$searchSequenceToken")]
    pub sequence_token: Option<String>,
    #[serde(rename = "$searchRootDocumentId")]
    root_id: Option<Bson>,
}

/// Makes the rows of one query.
pub struct Presenter<'a> {
    engine: &'a Engine,
    pub highlighter: Option<Highlighter<'a>>,
    score_details: Option<ScoreDetails<'a>>,
    stored: Option<StoredSource>,
    scope: Option<&'a str>,
}

/// The query whose hits are shown: its operator as a document and what that builds.
#[derive(Clone, Copy)]
pub struct Searched<'a> {
    pub operator: &'a Document,
    pub query: &'a Query,
    pub definition: &'a Document,
    /// The embedded documents to return in place of root documents.
    pub scope: Option<&'a str>,
    pub explained: bool,
    /// How many rewrites of the optimizer are in the query.
    pub fired: usize,
}

impl<'a> Presenter<'a> {
    /// The error is what the index cannot show.
    pub fn new(presentation: &Presentation, engine: &'a Engine, searched: Searched<'a>, omit_rows: bool) -> Result<Self, String> {
        let Searched { operator, query, definition, scope, explained, .. } = searched;
        let stored = if presentation.return_stored_source { StoredSource::of(definition, scope) } else { None };
        let highlight = presentation.highlight.as_ref().filter(|_| !omit_rows);
        let highlighter = highlight.map(|highlight| Highlighter::new(highlight, engine, operator, query, scope, explained)).transpose()?;
        let details = presentation.score_details && !omit_rows;
        let score_details = details.then(|| ScoreDetails::new(engine, definition, query, scope));
        Ok(Self { engine, highlighter, score_details, stored, scope })
    }

    /// The row of a hit without its sort values and sequence token.
    pub fn row(&self, hit: &Hit) -> Option<Row> {
        let source = if self.stored.is_some() || self.highlighter.is_some() { self.engine.element(hit.doc)? } else { Document::new() };
        Some(Row {
            id: if self.stored.is_none() { Some(self.root_id(hit)?) } else { None },
            score: f64::from(hit.score),
            highlights: self.highlighter.as_ref().map(|highlighter| highlighter.of(&source)),
            score_details: self.score_details.as_ref().map(|details| details.of(hit.doc)),
            stored_source: self.stored.as_ref().map(|stored| stored.project(&source)),
            sort_values: None,
            sequence_token: None,
            // The id of the root document of an embedded one.
            root_id: (self.scope.is_some() && self.stored.is_some()).then(|| self.root_id(hit)).flatten(),
        })
    }

    pub fn root_id(&self, hit: &Hit) -> Option<bson::Bson> {
        self.engine.id_of(self.engine.root_of(hit.doc))
    }
}
