//! The `search` command: run a query on a live index and answer with the first batch. More
//! batches follow through `getMore` on the cursor the command leaves behind.

pub mod getmore;
pub mod plan;

use std::borrow::Cow;
use std::sync::Arc;

use bson::{Bson, Document, RawDocumentBuf, doc};
use heck::ToShoutySnakeCase;
use serde::{Deserialize, Serialize};

use crate::app::App;
use crate::bsonx::{self, Context, Parsed, encode};
use crate::cursor::{Batch, Cursor, CursorOptions, Rows};
use crate::definition::IndexKind;
use crate::embedding::query::resolve_operator;
use crate::errors::{CommandError, MAX_TIME_MS_EXPIRED};
use crate::features::explain::{self, Usage, Verbosity};
use crate::features::{Execution, RowOptions, SearchQuery, Summary};
use crate::journal::Quarantined;
use crate::live::LiveIndex;
use crate::metrics::Counter;
use crate::metrics::commands::{COMMANDS, QUERIES};
use crate::metrics::features::Features;
use crate::model::Status;
use crate::stop::{self, Reason, Stop};
use crate::stream::StreamContext;

/// The dynamic feature flag that makes the deadline of a `search` count.
const TIMEOUT: &str = "mongot.featureFlag.enableSearchQueryTimeout";
/// `DeadlineExceededException`.
const EXPIRED: &str = "operation exceeded time limit";

/// `CursorConfig.DEFAULT_BSON_SIZE_SOFT_LIMIT`: the bytes one reply may take.
pub const SOFT_LIMIT_BYTES: usize = 16_777_216;

/// `SearchCommandDefinition`, in the order the reference reads its fields.
#[derive(Debug, Deserialize)]
#[serde(rename = "allowUnknownFields", rename_all = "camelCase")]
pub struct Search {
    search: Option<String>,
    search_beta: Option<String>,
    #[serde(rename = "$db")]
    db: String,
    #[serde(rename = "collectionUUID", deserialize_with = "crate::bsonx::uuid")]
    collection_uuid: bson::Uuid,
    view_name: Option<String>,
    /// Taken out of the command by [`Search::parse`].
    #[serde(rename = "query", deserialize_with = "crate::bsonx::is_document")]
    _query: (),
    explain: Option<Explain>,
    intermediate: Option<i32>,
    #[serde(default)]
    cursor_options: CursorOptions,
    #[serde(default)]
    optimization_flags: Document,
    deadline_timestamp_ms: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Explain {
    pub verbosity: Verbosity,
}

impl Search {
    /// Reads a `search` command and takes its query out of it, so that the query is not copied.
    pub fn parse(mut body: Document) -> Parsed<(Self, Document)> {
        let search = bsonx::from_document(&Context::root(), &body)?;
        match body.remove("query") {
            Some(Bson::Document(query)) => Ok((search, query)),
            _ => Err(Context::root().child("query").error("must be a document")),
        }
    }

    fn explained(&self, verbosity: Verbosity, index: &str) -> explain::Request {
        let given = Some(self.cursor_options).filter(|options| *options != CursorOptions::default());
        explain::Request {
            verbosity,
            index: index.to_owned(),
            cursor_options: given.and_then(|options| bson::serialize_to_document(&options).ok()),
            optimization_flags: Some(self.optimization_flags.clone()).filter(|flags| !flags.is_empty()),
            started: (std::time::Instant::now(), Usage::now()),
        }
    }
}

/// `MongotCursorBatch`.
#[derive(Debug, Serialize)]
pub struct BatchReply<'a> {
    pub cursor: Batch,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vars: Option<Cow<'a, Document>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explain: Option<Document>,
    pub ok: i32,
}

impl BatchReply<'_> {
    pub fn new(cursor: Batch, vars: Option<Document>) -> Self {
        Self { cursor, vars: vars.map(Cow::Owned), explain: None, ok: 1 }
    }

    /// `calculateEmptyBatchSize`: the bytes of a reply around its rows, measured with the
    /// largest id and namespace a reply can have.
    pub fn envelope_bytes(vars: Option<&Document>, kind: Option<&'static str>) -> usize {
        let ns = "\0".repeat(255);
        let cursor = Batch { id: i64::MAX, next_batch: Vec::new(), ns, kind };
        let reply = BatchReply { vars: vars.map(Cow::Borrowed), ..BatchReply::new(cursor, None) };
        encode(&reply).map_or(0, |reply| reply.as_bytes().len())
    }
}

/// `MongotIntermediateCursorBatch`: the meta cursor first, then the results cursor.
#[derive(Debug, Serialize)]
struct IntermediateReply {
    cursors: [BatchReply<'static>; 2],
    ok: i32,
}

/// A reply and the cursors the command created, which the stream then owns.
pub type Outcome = (RawDocumentBuf, Vec<i64>);

/// `NamespaceBuilder.build`: the view's name replaces the collection's.
pub fn namespace(db: &str, collection: &str, view: Option<&str>) -> String {
    format!("{db}.{}", view.unwrap_or(collection))
}

/// Runs a `search` or `searchBeta`.
pub async fn run(app: &Arc<App>, context: &StreamContext, request: Search, query: Document) -> Result<Outcome, CommandError> {
    QUERIES.searches.inc();
    request.deadline_timestamp_ms.iter().for_each(|_| QUERIES.searches_with_deadline.inc());
    let options = request.cursor_options;
    let collection = match (&request.search, &request.search_beta) {
        (Some(_), Some(_)) => return Err("only one of [search, searchBeta] may be present".into()),
        (name, beta) => name.as_deref().or(beta.as_deref()).unwrap_or_default(),
    };
    // `CursorOptionsDefinition` checks these in its constructor, so the errors name no path.
    if options.docs_requested.and(options.batch_size).is_some() {
        return Err("docsRequested and batchSize may not both be specified".into());
    } else if options.batch_size == Some(0) {
        return Err("batchSize must be positive but was 0".into());
    }
    if options.requires_search_sequence_token && query.contains_key("vectorSearch") {
        return Err("Pagination is not supported with the 'vectorSearch' operator. Use $skip and $limit stages instead.".into());
    }
    let mut query = SearchQuery::parse(query)?;
    query.validate(request.optimization_flags.get_bool("omitSearchDocumentResults").unwrap_or(false))?;
    let (db, view) = (&request.db, request.view_name.as_deref());
    let index = resolve(app, db, request.collection_uuid, view, &query.index)?;
    match &index {
        Some(index) if index.stored.identity.view.is_some() => QUERIES.count_view(view.is_some()),
        Some(_) => {}
        None => QUERIES.searches_without_index.inc(),
    }
    let index = index.filter(|_| !context.routed_from_another_shard);
    let stop = stop_for(context, request.deadline_timestamp_ms, TIMEOUT);
    if request.intermediate.is_some_and(|version| version != 1) {
        return Err("Only protocolVersion 1 is currently implemented.".into());
    }
    let explained = request.explain.as_ref().map(|explain| request.explained(explain.verbosity, &query.index));
    let started = std::time::Instant::now();
    let ns = namespace(db, collection, view);
    if let Some(index) = &index {
        check_kind(index, &query.index, request.intermediate.is_some())?;
        let vector = vector_searches(index, query.source());
        // Counted before the query is embedded, so that a failure to embed counts too.
        if let Some((queries, _)) = vector {
            queries.inc();
        }
        if let Some(operator) = query.operator_mut() {
            resolve_operator(app.embedder.as_deref(), index, operator).await.inspect_err(|_| count_vector_failure(vector))?;
        }
    }
    let (app, prepared) = (app.clone(), Prepared { index, query, stop, explained, started, ns });
    crate::offload::run(move || answer(&app, &request, prepared)).await
}

/// What a `search` has when its query is ready to run.
struct Prepared {
    index: Option<Arc<LiveIndex>>,
    query: SearchQuery,
    stop: Stop,
    explained: Option<explain::Request>,
    started: std::time::Instant,
    ns: String,
}

/// The counters of the `vectorSearch` operators of a query on a search index, if it has one.
fn vector_searches<'a>(index: &'a LiveIndex, query: &Document) -> Option<&'a (Arc<Counter>, Arc<Counter>)> {
    index.meters.search_vector_searches.as_ref().filter(|_| query.contains_key("vectorSearch"))
}

fn count_vector_failure(counters: Option<&(Arc<Counter>, Arc<Counter>)>) {
    counters.iter().for_each(|(_, failed)| failed.inc());
}

/// Runs the query of a `search`, opens its cursor and answers with the first batch.
fn answer(app: &App, request: &Search, Prepared { index, query, stop, explained, started, ns }: Prepared) -> Result<Outcome, CommandError> {
    let options = request.cursor_options;
    let stored_source = query.return_stored_source;
    let (Summary { meta, meta_rows, mut explain }, rows) = match &index {
        Some(index) => {
            index.meters.queries.inc();
            let features = Features::of_search(query.source(), request.explain.is_some(), options.requires_search_sequence_token);
            let vector = vector_searches(index, query.source());
            let executed = stop::within(stop.clone(), || execute(app, index, query, request, explained));
            let executed = executed.map_err(|reason| stopped(&reason, EXPIRED)).and_then(|executed| executed);
            let executed = executed.inspect_err(|_| {
                index.meters.count_failed_query();
                count_vector_failure(vector);
            })?;
            features.count();
            executed
        }
        None => {
            let explain = explained.map(|explained| explained.without_index());
            let meta_rows = vec![doc! {"type": "count", "count": 0_i64}];
            (Summary { meta: doc! {"count": {"total": 0_i64}}, meta_rows, explain }, Rows::Ready(Vec::new().into_iter()))
        }
    };
    if request.explain.as_ref().is_some_and(|explain| !explain.verbosity.shows_results(app.mongod_version)) {
        let reply = doc! {"explain": explain, "ok": 1};
        let reply = if request.intermediate.is_some() {
            doc! {"cursors": [reply.clone(), reply], "ok": 1}
        } else {
            reply
        };
        return Ok((COMMANDS.search.encode(&reply)?, Vec::new()));
    }
    let spent = started.elapsed();
    let open = |rows, options, stored_source| {
        let mut cursor = Cursor::new(rows, ns.clone(), options, stored_source, index.clone());
        cursor.spent = spent;
        app.cursors.open(cursor)
    };
    let results = open(rows, options, stored_source);
    explain.iter_mut().for_each(|explain| explain::set_cursor(explain, results));
    if request.intermediate.is_none() {
        let vars = Some(doc! {"SEARCH_META": meta});
        let limit = SOFT_LIMIT_BYTES.saturating_sub(BatchReply::envelope_bytes(vars.as_ref(), None));
        let cursor = first_batch(app, &stop, results, limit, options, None)?;
        return Ok((COMMANDS.search.encode(&BatchReply { explain, ..BatchReply::new(cursor, vars) })?, vec![results]));
    }
    // Only its size limits a batch of meta rows.
    let unlimited = CursorOptions { batch_size: Some(u32::MAX), ..CursorOptions::default() };
    let meta_rows: Vec<RawDocumentBuf> = meta_rows.iter().map(encode).collect::<Result<_, _>>()?;
    let meta = open(Rows::Ready(meta_rows.into_iter()), unlimited, false);
    let cursor = app.cursors.next_batch(meta, SOFT_LIMIT_BYTES, unlimited, Some("meta"))?;
    let meta_batch = BatchReply { explain: explain.clone(), ..BatchReply::new(cursor, None) };
    // The results share the reply with the meta batch and the two envelopes.
    let envelopes = 2 * BatchReply::envelope_bytes(None, Some("results")) + 32;
    let limit = SOFT_LIMIT_BYTES.saturating_sub(encode(&meta_batch)?.as_bytes().len() + envelopes);
    let cursor = first_batch(app, &stop, results, limit, options, Some("results"))?;
    let cursors = [meta_batch, BatchReply { explain, ..BatchReply::new(cursor, None) }];
    Ok((COMMANDS.search.encode(&IntermediateReply { cursors, ok: 1 })?, vec![results, meta]))
}

/// The live index a query names, unless it has nothing to answer with. `DefaultIndexCatalog`
/// keys indexes by name, database and collection; a view name in the query must be the index's.
pub fn resolve(
    app: &App,
    db: &str,
    collection_uuid: bson::Uuid,
    view: Option<&str>,
    name: &str,
) -> Result<Option<Arc<LiveIndex>>, CommandError> {
    let found = app.indexes.find(collection_uuid, name).filter(|index| {
        let identity = &index.stored.identity;
        let index_view = identity.view.as_ref().map(|view| view.name.as_str());
        identity.database == db && view.is_none_or(|view| index_view == Some(view))
    });
    match found.as_ref().map(|index| index.detail().status_code) {
        None => {
            let uuid = collection_uuid.to_string();
            let is_it = |index: &&Quarantined| (&*index.database, &*index.collection_uuid, &*index.name) == (db, &*uuid, name);
            match app.server_state.quarantined.iter().find(is_it) {
                Some(Quarantined { error, .. }) => {
                    Err(CommandError::Quarantined(format!("Index '{name}' is unavailable: its definition cannot be parsed ({error}).")))
                }
                None => Ok(None),
            }
        }
        Some(Status::DoesNotExist) => Ok(None),
        Some(status) if status.can_service_queries() => Ok(found),
        Some(status) => {
            let state = format!("{status:?}").to_shouty_snake_case();
            // `found` has the status that is matched.
            let identity = found.as_ref().map(|index| &index.stored.identity);
            let kind = if identity.is_some_and(|identity| identity.kind == IndexKind::VectorSearch) { "vector" } else { "search" };
            let shown = identity.map_or_else(|| name.to_owned(), ToString::to_string);
            Err(CommandError::Unavailable(format!("cannot query {kind} index {shown} while in state {state}")))
        }
    }
}

fn check_kind(index: &LiveIndex, name: &str, intermediate: bool) -> Result<(), CommandError> {
    if index.stored.identity.kind == IndexKind::Search {
        return Ok(());
    }
    let action = if intermediate { "create intermediate cursors" } else { "execute $search" };
    Err(format!("Cannot {action} over vectorSearch index '{name}'").into())
}

/// The batch of the cursor `id` that the command answers with. A cursor whose batch stopped
/// before it was done is closed, since it may have skipped rows.
fn first_batch(
    app: &App,
    stop: &Stop,
    id: i64,
    limit: usize,
    options: CursorOptions,
    kind: Option<&'static str>,
) -> Result<Batch, CommandError> {
    app.cursors.next_batch_within(stop.clone(), id, limit, options, kind).unwrap_or_else(|reason| Err(stopped(&reason, EXPIRED)))
}

/// What a query on the stream of `context` stops for: a cancel of the stream, and its deadline
/// if the dynamic `flag` that makes deadlines count is on.
pub fn stop_for(context: &StreamContext, deadline: Option<i64>, flag: &str) -> Stop {
    let counts = crate::overrides::dynamic_feature_flag(flag).unwrap_or(false);
    Stop::new(context.cancelled.clone(), deadline.filter(|_| counts))
}

/// The error of a query that stopped before it was done; `expired` is the reference's text for a
/// deadline that passed. Nobody reads the error of a cancelled stream.
pub fn stopped(reason: &Reason, expired: &str) -> CommandError {
    match reason {
        Reason::Expired => CommandError::Coded(MAX_TIME_MS_EXPIRED, expired.to_owned()),
        Reason::Cancelled => "the stream of the command was cancelled".into(),
    }
}

/// Whether the deadline of a command has passed, if the `flag` that makes deadlines count is on.
pub fn is_expired(deadline: Option<i64>, flag: &str) -> bool {
    let counts = crate::overrides::dynamic_feature_flag(flag).unwrap_or(false);
    counts && deadline.is_some_and(|deadline| deadline <= bson::DateTime::now().timestamp_millis())
}

fn execute(
    app: &App,
    index: &LiveIndex,
    query: SearchQuery,
    request: &Search,
    explain: Option<explain::Request>,
) -> Result<(Summary, Rows), CommandError> {
    if is_expired(request.deadline_timestamp_ms, "mongot.featureFlag.enableSearchQueryTimeout") {
        return Err(CommandError::Coded(MAX_TIME_MS_EXPIRED, EXPIRED.to_owned()));
    }
    let options = RowOptions {
        sequence_tokens: request.cursor_options.requires_search_sequence_token,
        intermediate: request.intermediate.is_some(),
        omit_rows: request.optimization_flags.get_bool("omitSearchDocumentResults").unwrap_or(false),
        explained: explain.is_some(),
    };
    let first = usize::try_from(request.cursor_options.first_batch(query.return_stored_source)).unwrap_or(usize::MAX);
    // The index is locked only while the query is built.
    let mut execution = Execution::new(query, &index.searcher(), options, app.config.max_clause_count())?;
    let summary = execution.start(first, explain)?;
    Ok((summary, Rows::Query(Box::new(execution))))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    /// Without the flag only a cancel of the stream stops a query, as in Java; a deadline that
    /// passed long ago does not.
    #[rstest]
    #[case::running(false, Ok(false))]
    #[case::cancelled(true, Err(Reason::Cancelled))]
    fn a_cancel_stops_a_query_without_the_deadline_flag(#[case] cancelled: bool, #[case] outcome: Result<bool, Reason>) {
        let context = StreamContext::default();
        context.cancelled.store(cancelled, std::sync::atomic::Ordering::Relaxed);
        let stop = stop_for(&context, Some(1), "mongot.featureFlag.notSet");
        assert_eq!(stop::within(stop, stop::requested), outcome);
    }

    #[rstest]
    #[case(doc! {"$db": null}, "\"$db\" is required")]
    #[case(doc! {"collectionUUID": "not-a-uuid"}, "\"collectionUUID\" Invalid UUID string: not-a-uuid")]
    #[case(doc! {"collectionUUID": null}, "\"collectionUUID\" is required")]
    #[case(doc! {"query": "text"}, "\"query\" must be a document")]
    #[case(doc! {"intermediate": "1"}, "\"intermediate\" must be a integer")]
    #[case(doc! {"deadlineTimestampMs": "soon"}, "\"deadlineTimestampMs\" must be a number")]
    #[case(doc! {"explain": {}}, "\"explain.verbosity\" is required")]
    #[case(
        doc! {"explain": {"verbosity": "queryPlanner", "foo": 1}},
        "\"explain\" unrecognized field \"foo\". Expected fields are: verbosity"
    )]
    #[case(
        doc! {"explain": {"verbosity": "everything"}},
        "\"explain.verbosity\" must be one of [allPlansExecution, executionStats, queryPlanner]"
    )]
    #[case(
        doc! {"cursorOptions": {"batchSize": -1}},
        "\"cursorOptions.batchSize\" cannot be negative"
    )]
    fn rejects_a_malformed_search(#[case] change: Document, #[case] message: &str) {
        let mut body = doc! {
            "search": "movies",
            "$db": "test",
            "collectionUUID": "c0ffee00-0000-4000-8000-000000000001",
            "query": {},
            "cursorOptions": {"somethingNew": 1},
            "futureField": true,
        };
        Search::parse(body.clone()).unwrap();
        body.extend(change);
        let error = Search::parse(body).unwrap_err();
        assert_eq!(error.to_string(), message);
    }

    #[test]
    fn the_envelope_is_measured_with_a_255_byte_namespace() {
        // cursor: id 12, nextBatch 16, ns 264, document 5; cursor key 8, ok 8, document 5.
        assert_eq!(BatchReply::envelope_bytes(None, None), 318);
    }
}
