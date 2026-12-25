//! Runs a query on a snapshot of the index, and makes its rows as a cursor asks for them.

use bson::{Bson, Document, RawDocumentBuf, doc};

use super::explain::{self, Answer, Matched};
use super::facet::Mode;
use super::lucene::Converter;
use super::paginate::{Direction, Order, Token};
use super::present::{Presenter, Searched};
use super::sort::{Cell, Sort, Version};
use super::stored_source::StoredSource;
use super::{CountKind, ReturnScope, SearchQuery, aggregate, built, optimizer};
use crate::bsonx::Context;
use crate::bsonx::encode;
use crate::engine::{Bulk, Collection, DocId, Engine, Matches, Query, Scores};
use crate::query::parse_operator;

/// What the client asked of the results.
#[derive(Debug, Clone, Copy)]
pub struct RowOptions {
    pub sequence_tokens: bool,
    /// The results go to mongos, which merges them with those of other shards.
    pub intermediate: bool,
    pub omit_rows: bool,
    pub explained: bool,
}

/// A match on its way to a row, with the values that the results are ordered by.
#[derive(Debug)]
pub struct Hit {
    pub doc: DocId,
    pub score: f32,
    pub sort_values: Vec<Bson>,
}

/// What a query answers next to its rows.
pub struct Summary {
    /// `SEARCH_META`.
    pub meta: Document,
    /// The rows of the meta cursor of an intermediate query, which mongos merges into `SEARCH_META`.
    pub meta_rows: Vec<Document>,
    pub explain: Option<Document>,
}

/// How many more hits than asked for are looked for, once a cursor goes past its first batch.
const LOOKAHEAD: usize = 4;

/// Fails when the query has more clauses than the server allows. Lucene counts those of the query
/// after its rewrite, and allows one more than the limit.
fn check_clauses(query: &Query, index: &Engine, scope: Option<&str>, most: usize) -> Result<(), String> {
    // An operator is at most a few Lucene queries, so a small query need not be converted.
    if query.count_leaves(most)? <= most / 8 {
        return Ok(());
    }
    let lucene = Converter::new(index, index.definition(), false).convert(query, scope).rewrite();
    if lucene.count_leaves(most)? <= most + 1 {
        return Ok(());
    }
    Err(format!("Query contains too many nested clauses; maxClauseCount is set to {most}"))
}

/// A query on the index as it was when the query came. It makes its rows when they are asked for.
pub struct Execution {
    query: SearchQuery,
    engine: Engine,
    built: Query,
    /// How many rewrites of the optimizer are in `built`.
    fired: usize,
    options: RowOptions,
    /// The next hits, and how many hits were found so far.
    hits: std::vec::IntoIter<Hit>,
    found: usize,
    /// No hits follow `hits`.
    complete: bool,
    /// Per key of the sort, whether the reference sorts by a nullness field before it.
    nullness: Vec<bool>,
}

impl Execution {
    /// Builds the query for the index in `searcher`, with at most `most` clauses. Only this needs
    /// the index itself, for its vectors.
    pub fn new(query: SearchQuery, searcher: &Engine, options: RowOptions, most: usize) -> Result<Self, String> {
        if let Some(ReturnScope { path }) = &query.return_scope {
            query.check_return_scope(path, searcher.definition())?;
        }
        if query.return_stored_source && query.scope().is_none() && StoredSource::of(searcher.definition(), None).is_none() {
            let problem = "storedSource is not configured for this index. For queries on 'embeddedDocument' fields with 'storedSource', \
                           the 'returnScope' option must be populated";
            return Err(problem.to_owned());
        }
        let (built, fired) = match optimizer::optimized(query.operator_source()) {
            Some((merged, fired)) => {
                let merged = parse_operator(&Context::root(), &merged).map_err(|e| e.to_string())?;
                (built(Some(merged.as_ref()), searcher, query.scope())?, fired)
            }
            None => (built(query.searched(), searcher, query.scope())?, 0),
        };
        check_clauses(&built, searcher, query.scope(), most)?;
        Ok(Self {
            engine: searcher.snapshot(),
            built,
            fired,
            options,
            hits: Vec::new().into_iter(),
            found: 0,
            complete: options.omit_rows,
            nullness: query.sort.as_ref().map(|sort| sort.nullness_keys(searcher)).unwrap_or_default(),
            query,
        })
    }

    /// Runs the query and finds the hits of the `first` batch.
    pub fn start(&mut self, first: usize, explain: Option<explain::Request>) -> Result<Summary, String> {
        let first = self.batch(first);
        let searched = self.searched();
        let presenter = self.presenter(searched)?;
        let facets = self.query.facets.as_ref();
        // Facets and sorts read every match; the best hits are found faster without, and a sort
        // without the score finds them in the matches without their scores. Facet counts take
        // only the matching documents, so the best hits by score are found as without facets.
        let counted = facets.is_some_and(|facets| facets.mode == Mode::Counts) && self.ranks_by_score();
        let all = (facets.is_some() && !counted || !(self.ranks_by_score() || self.sorts_without_scores())).then(|| self.matches());
        let found = counted.then(|| self.ranked().found_in(&self.engine, self.query.scope()));
        let ordered = match (&self.query.sort, facets, &all) {
            (Some(sort), Some(facets), Some(all)) => {
                let limit = if facets.mode == Mode::Aggregation { usize::MAX } else { 0 };
                sort.first(&self.engine, self.query.scope(), all, self.is_reversed(), |_, _| true, limit)?
            }
            _ => Vec::new(),
        };
        let collected = match (facets, &all, &found) {
            (Some(facets), Some(all), _) => {
                Some(self.query.collect(facets, &self.engine, self.engine.definition(), all, ordered, self.options.intermediate)?)
            }
            (Some(facets), None, Some(found)) => Some(self.query.count_facets(facets, &self.engine, found, self.options.intermediate)?),
            _ => None,
        };
        let wanted = if self.options.omit_rows { 0 } else { first };
        let (hits, total) = self.top_docs(wanted, all.as_ref(), self.query.count.enough(first, self.query.counts_all()))?;
        // The collectors of an explain have work once a segment has a scorer.
        let any = match (&all, &found) {
            (Some(all), _) => !all.is_empty(),
            (None, Some(found)) => !found.is_empty(),
            (None, None) if self.sorts_without_scores() => total > 0,
            (None, None) => !hits.is_empty(),
        } || (explain.is_some() && self.ranked().has_scorer(&self.engine, self.scores(), self.collection()));
        let matched = if any { Matched::Some } else { Matched::None };
        let total = self.query.count.shown(total, first, self.query.counts_all());
        let mut meta = doc! {"count": {self.query.count.kind.key(): total}};
        let mut meta_rows = vec![doc! {"type": "count", "count": total}];
        if let Some((document, rows)) = collected {
            meta.insert("facet", document);
            meta_rows.extend(rows);
        }
        let aggregated = explain.as_ref().and_then(|request| request.aggregated(facets?, &self.engine, all.as_ref()?, matched));
        let explain = explain.map(|request| {
            let answer = Answer { source: &self.query.source, meta: &meta, aggregated, facets, matched };
            request.explain(&self.engine, searched, &presenter, answer)
        });
        self.keep(hits, 0, wanted);
        Ok(Summary { meta, meta_rows, explain })
    }

    /// The next rows, at most `count`; fewer when no more follow.
    pub fn rows(&mut self, count: usize) -> Result<Vec<RawDocumentBuf>, String> {
        let count = self.batch(count);
        if self.hits.len() < count && !self.complete {
            let limit = LOOKAHEAD * (self.found + count);
            let (hits, _) = self.top_docs(limit, None, 0)?;
            self.keep(hits, self.found - self.hits.len(), limit);
        }
        let hits: Vec<Hit> = self.hits.by_ref().take(count).collect();
        let presenter = self.presenter(self.searched())?;
        let sort_values = self.is_reversed() || self.query.sort.as_ref().is_some_and(|sort| sort.version == Version::Sort);
        let relevance = Sort::relevance();
        let order = match (&self.query.sort, self.is_reversed()) {
            (Some(sort), _) => Order::Fields(sort, &self.nullness),
            (None, true) => Order::Fields(&relevance, &[]),
            (None, false) => Order::Relevance,
        };
        let token = self.options.sequence_tokens.then_some(order);
        let rows = hits.iter().take_while(|_| !crate::stop::requested());
        Ok(rows.filter_map(|hit| row(&presenter, hit, sort_values, token)).collect())
    }

    /// The size of a batch of which the client asked for `count` rows.
    fn batch(&self, count: usize) -> usize {
        self.query.operator.as_ref().and_then(|operator| operator.limit()).unwrap_or(count)
    }

    /// Keeps the first hits, of which there are fewer than `limit` when no others follow. The
    /// client already has the first `known` ones.
    fn keep(&mut self, mut hits: Vec<Hit>, known: usize, limit: usize) {
        self.found = hits.len();
        self.complete |= self.found < limit;
        hits.drain(..known.min(hits.len()));
        self.hits = hits.into_iter();
    }

    /// The first `limit` hits, and the number of all matches, which are in `all` if known, or of
    /// at least `enough` of them.
    /// `best`, timed as Lucene's search for top documents (`MeteredLuceneSearchManager`).
    fn top_docs(&self, limit: usize, all: Option<&Matches>, enough: usize) -> Result<(Vec<Hit>, usize), String> {
        let started = std::time::Instant::now();
        let best = self.best(limit, all, enough);
        crate::metrics::index::INDEXES.top_docs.since(started);
        best
    }

    fn best(&self, limit: usize, all: Option<&Matches>, enough: usize) -> Result<(Vec<Hit>, usize), String> {
        let relevance = Sort::relevance();
        let (sort, reversed, scope) = (self.query.sort.as_ref().unwrap_or(&relevance), self.is_reversed(), self.query.scope());
        let after = self.query.after.as_ref().map(|(token, _)| token.position(sort, &self.nullness)).transpose()?;
        let is_at = |doc: DocId| after.as_ref().is_some_and(|after| after.is_at(&self.engine, doc));
        if self.ranks_by_score() && all.is_none() {
            let place = after.as_ref().map(|after| (after.score, after.doc));
            let top = self.ranked().top(&self.engine, scope, place, limit + usize::from(place.is_some()), enough);
            let hit = |(doc, score): (DocId, f32)| Hit { doc, score, sort_values: vec![Bson::Double(f64::from(score))] };
            return Ok((top.hits.into_iter().filter(|(doc, _)| !is_at(*doc)).take(limit).map(hit).collect(), top.count));
        }
        let keep =
            |doc: DocId, cells: &[Cell<'_>]| after.as_ref().is_none_or(|after| after.precedes(sort, reversed, doc, cells)) && !is_at(doc);
        if all.is_none() && self.sorts_without_scores() {
            let found = self.ranked().found_in(&self.engine, scope);
            let mut hits = sort.first_found(&self.engine, scope, &found, reversed, keep, limit)?;
            let mut docs: Vec<DocId> = hits.iter().map(|hit| hit.doc).collect();
            docs.sort_unstable();
            let scores = self.ranked().scores_in(&self.engine, scope, &docs);
            for hit in &mut hits {
                let at = scores.binary_search_by_key(&hit.doc, |(doc, _)| *doc).ok();
                hit.score = at.and_then(|at| scores.get(at)).map_or(hit.score, |(_, score)| *score);
            }
            return Ok((hits, found.len()));
        }
        let own = if all.is_none() { self.matches() } else { Matches::new() };
        let matches = all.unwrap_or(&own);
        Ok((sort.first(&self.engine, scope, matches, reversed, keep, limit)?, matches.len()))
    }

    /// A sort that does not use the score, without facets: its matches are collected without
    /// scores, and only its hits are scored (`TopFieldCollector.populateScores`).
    fn sorts_without_scores(&self) -> bool {
        self.query.facets.is_none() && self.query.sort.as_ref().is_some_and(|sort| !sort.uses_score())
    }

    /// The query with the scores of the reference.
    fn ranked(&self) -> Query {
        let built = self.built.clone();
        if self.query.searched().is_none() && self.engine.has_embedded() {
            built.boosted(self.engine.marker_score(self.query.scope()))
        } else {
            built
        }
    }

    fn matches(&self) -> Matches {
        self.ranked().run_in(&self.engine, self.query.scope())
    }

    /// Best score first, as without a sort.
    /// Whether the collectors want the score of a match.
    fn scores(&self) -> Scores {
        if self.query.sort.as_ref().is_none_or(Sort::uses_score) { Scores::Needed } else { Scores::Unneeded }
    }

    /// How the collectors take the matches: facets and a total count take every one, unless a
    /// sorted query is kept from bulk scoring (`disableBulkScorerQueryForSort`).
    fn collection(&self) -> Collection {
        let every = self.query.facets.is_some() || self.query.count.kind == CountKind::Total;
        let collection = if every { Collection::Every } else { Collection::Best };
        let disabled = crate::overrides::dynamic_feature_flag("mongot.featureFlag.disableBulkScorerQueryForSort").unwrap_or(true);
        collection.scored(if self.query.sort.is_some() && disabled { Bulk::Disabled } else { Bulk::Allowed })
    }

    fn ranks_by_score(&self) -> bool {
        self.query.sort.is_none() && !self.is_reversed()
    }

    /// `searchBefore` runs the reversed sort, by score when there is none, and shows its values.
    fn is_reversed(&self) -> bool {
        matches!(self.query.after, Some((_, Direction::Before)))
    }

    fn searched(&self) -> Searched<'_> {
        Searched {
            operator: self.query.operator_source(),
            query: &self.built,
            definition: self.engine.definition(),
            scope: self.query.scope(),
            explained: self.options.explained,
            fired: self.fired,
        }
    }

    fn presenter<'a>(&'a self, searched: Searched<'a>) -> Result<Presenter<'a>, String> {
        Presenter::new(&self.query.presentation, &self.engine, searched, self.options.omit_rows)
    }
}

/// `SearchResult.toBson`, with a sequence token for results in `token` order.
fn row(presenter: &Presenter<'_>, hit: &Hit, sort_values: bool, token: Option<Order<'_>>) -> Option<RawDocumentBuf> {
    let mut row = presenter.row(hit)?;
    if sort_values {
        row.insert("$searchSortValues", aggregate::numbered(&hit.sort_values));
    }
    if let Some(order) = token {
        row.insert("$searchSequenceToken", Token::of(hit, &presenter.root_id(hit)?, order));
    }
    row.extend(presenter.root(hit));
    encode(&row).ok()
}

#[cfg(test)]
mod latency;
#[cfg(test)]
mod tests;
