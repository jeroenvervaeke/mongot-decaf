//! What a result row shows of a hit (`SearchResult`): its id or its stored source, highlights
//! and score details. Queries with `returnScope` show embedded documents.

use bson::{Document, doc};
use serde::Deserialize;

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

    /// The row of a hit up to its sort values.
    pub fn row(&self, hit: &Hit) -> Option<Document> {
        let source = if self.stored.is_some() || self.highlighter.is_some() { self.engine.element(hit.doc)? } else { Document::new() };
        let mut row = Document::new();
        if self.stored.is_none() {
            row.insert("_id", self.root_id(hit)?);
        }
        row.insert("$searchScore", f64::from(hit.score));
        row.extend(self.highlighter.as_ref().map(|highlighter| ("$searchHighlights".to_owned(), highlighter.of(&source).into())));
        row.extend(self.score_details.as_ref().map(|details| ("$searchScoreDetails".to_owned(), details.of(hit.doc).into())));
        row.extend(self.stored.as_ref().map(|stored| ("storedSource".to_owned(), stored.project(&source).into())));
        Some(row)
    }

    /// The last field of a row: the id of the root document of an embedded one.
    pub fn root(&self, hit: &Hit) -> Document {
        let id = self.root_id(hit).filter(|_| self.scope.is_some() && self.stored.is_some());
        id.map_or_else(Document::new, |id| doc! {"$searchRootDocumentId": id})
    }

    pub fn root_id(&self, hit: &Hit) -> Option<&'a bson::Bson> {
        self.engine.id_of(self.engine.root_of(hit.doc))
    }
}
