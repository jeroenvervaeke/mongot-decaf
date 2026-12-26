//! The `vectorSearch` command (`server/command/search/VectorSearchCommand.java`): the nearest
//! vectors of an index, in one exhausted batch.

pub mod explain;

use std::sync::Arc;
use std::time::Instant;

use bson::{Bson, Document, doc};
use serde::Deserialize;

use crate::app::App;
use crate::bsonx::{self, Context, Parsed};
use crate::cursor::{Cursor, CursorOptions, Rows};
use crate::definition::IndexKind;
use crate::embedding::query::resolve_command;
use crate::engine::vector::{Hit, Search, Vector};
use crate::errors::{CommandError, INDEX_NOT_FOUND, MAX_TIME_MS_EXPIRED};
use crate::live::LiveIndex;
use crate::metrics::commands::{COMMANDS, Kind, QUERIES};
use crate::metrics::features::Features;
use crate::metrics::index::INDEXES;
use crate::metrics::{self, Held};
use crate::query::vector::VectorQuery;
use crate::query::vector_filter;
use crate::search::{self, Outcome, SOFT_LIMIT_BYTES, namespace};
use crate::stream::StreamContext;
use explain::Explained;

/// The first mongod that takes stored source from a vector index, and that takes a cursor
/// next to an explain.
const STORED_SOURCE_VERSION: [i32; 3] = [8, 2, 0];
const TIMEOUT: &str = "mongot.featureFlag.enableVectorSearchQueryTimeout";
/// The reference's text for a deadline that passed.
const EXPIRED: &str = "Query exceeded its deadline";

/// The fields of the command around the query. Other fields are ignored.
#[derive(Debug, Deserialize)]
#[serde(rename = "allowUnknownFields", rename_all = "camelCase")]
struct Envelope {
    #[serde(rename = "$db")]
    db: String,
    vector_search: String,
    #[serde(rename = "collectionUUID", deserialize_with = "bsonx::uuid")]
    collection_uuid: bson::Uuid,
    view_name: Option<String>,
    explain: Option<search::Explain>,
    deadline_timestamp_ms: Option<i64>,
    #[serde(default)]
    cursor_options: CursorOptions,
}

/// A parsed `vectorSearch`. A malformed query does not fail the parse: the envelope's own
/// errors come first, and the query's error is reported when the command runs.
#[derive(Debug)]
pub struct VectorCommand {
    envelope: Envelope,
    body: Document,
}

impl VectorCommand {
    pub fn parse(body: Document) -> Parsed<Self> {
        Ok(Self { envelope: bsonx::from_document(&Context::root(), &body)?, body })
    }
}

/// Runs a `vectorSearch`: every result comes in one batch.
pub async fn run(
    app: &Arc<App>,
    context: &StreamContext,
    VectorCommand { envelope, body }: VectorCommand,
) -> Result<Outcome, CommandError> {
    QUERIES.vector_searches.inc();
    envelope.deadline_timestamp_ms.iter().for_each(|_| QUERIES.vector_searches_with_deadline.inc());
    let mut query = VectorQuery::parse(&body)?;
    let _running = count_kind(&query, &body);
    let view = envelope.view_name.as_deref();
    let ns = namespace(&envelope.db, &envelope.vector_search, view);
    let found = search::resolve(app, &envelope.db, envelope.collection_uuid, view, &query.index).inspect_err(|error| {
        if matches!(error, CommandError::Unavailable(_)) {
            QUERIES.vector_searches_on_unavailable.inc();
        }
    })?;
    let Some(index) = found else {
        QUERIES.vector_searches_without_index.inc();
        // `DeprecatedVectorSearchCommand` answers a missing index through an empty cursor, which
        // the stream then owns.
        let cursor = Cursor::new(Rows::Ready(Vec::new().into_iter()), ns, CursorOptions::default(), false, None);
        let id = app.cursors.open(cursor);
        let limit = SOFT_LIMIT_BYTES.saturating_sub(search::BatchReply::envelope_bytes(None, None));
        let batch = app.cursors.next_batch(id, limit, CursorOptions::default(), None)?;
        return Ok((COMMANDS.vector_search.encode(&search::BatchReply::new(batch, None))?, vec![id]));
    };
    if index.stored.identity.view.is_some() {
        QUERIES.count_view(view.is_some());
    }
    if envelope.cursor_options.requires_search_sequence_token {
        return Err("Pagination is not supported with the 'vectorSearch' command. Use $skip and $limit stages instead.".into());
    }
    if !query.criteria.return_stored_source && envelope.cursor_options != CursorOptions::default() {
        return Err("cursor options are only supported for vector search when returnStoredSource is true".into());
    }
    if context.routed_from_another_shard {
        return Ok((COMMANDS.vector_search.encode(&doc! {"cursor": cursor(Vec::new(), &ns), "ok": 1})?, Vec::new()));
    }
    // `observeExpectedModelMismatch`: the router says which model it embedded the query with.
    let expected_model = body.get_str("expectedModel").ok().filter(|_| context.router_materialized);
    if index.stored.identity.kind == IndexKind::Search {
        INDEXES.vector_searches_over_search_indexes.inc();
    }
    resolve_command(app.embedder.as_deref(), &index, &mut query, expected_model).await?;
    let started = Instant::now();
    index.meters.queries.inc();
    let features = Features::of_vector_search(&body, envelope.explain.is_some());
    let stop = search::stop_for(context, envelope.deadline_timestamp_ms, TIMEOUT);
    let app = app.clone();
    crate::offload::run(move || {
        let meters = &index.meters;
        let reply = crate::stop::within(stop, || search(&app, &index, &envelope, &query, &ns));
        let reply = reply.map_err(|reason| search::stopped(&reason, EXPIRED)).and_then(|reply| reply);
        let reply = reply.inspect_err(|_| meters.count_failed_query())?;
        features.count();
        meters.vector_queries.inc();
        meters.vector_query_time.since(started);
        if crate::overrides::feature_flag("enableIndexSizeQuantizationMetrics") == Some(true) {
            record_by_index_size(&index, &query.criteria.path, started);
        }
        INDEXES.limits.record(query.criteria.limit.try_into().unwrap_or(u64::MAX));
        let encoded = COMMANDS.vector_search.encode(&reply)?;
        let results = reply.get_document("cursor").and_then(|cursor| cursor.get_array("nextBatch")).map_or(0, Vec::len);
        INDEXES.record_batch(results, encoded.as_bytes().len());
        Ok((encoded, Vec::new()))
    })
    .await
}

/// Counts the query by how it finds its results and by its vector, and shows it as running until
/// the guard is dropped.
fn count_kind(query: &VectorQuery, body: &Document) -> Held {
    let criteria = &query.criteria;
    if criteria.return_stored_source {
        QUERIES.stored_source.inc();
    }
    let kind = match (&criteria.text, criteria.candidates) {
        (Some(_), _) => Kind::Embedded,
        (None, None) => Kind::Exact,
        (None, Some(_)) => Kind::Approximate,
    };
    match (kind, &criteria.vector) {
        (Kind::Embedded, _) if matches!(body.get("query"), Some(Bson::Document(_))) => QUERIES.embedded_multi_modal.inc(),
        (Kind::Embedded, _) => QUERIES.embedded_text.inc(),
        (_, Vector::Float(_)) if matches!(body.get("queryVector"), Some(Bson::Binary(_))) => QUERIES.float_vectors.inc(),
        (_, Vector::Float(_)) => {}
        (_, Vector::Float16(_)) => QUERIES.float16_vectors.inc(),
        (_, Vector::Int8(_)) => QUERIES.byte_vectors.inc(),
        (_, Vector::Bit(_)) => QUERIES.bit_vectors.inc(),
    }
    QUERIES.start(kind)
}

/// The `cursor` of a reply whose results fit in one batch.
fn cursor(results: Vec<Document>, ns: &str) -> Document {
    doc! {"id": 0_i64, "nextBatch": results, "ns": ns}
}

/// Records the time of a `vectorSearch` by the size of its index.
fn record_by_index_size(index: &LiveIndex, path: &str, started: Instant) {
    let engine = index.searcher();
    let schema = &engine.vectors.schema;
    let field = schema.fields.iter().find(|field| field.path == path).filter(|_| index.stored.identity.kind == IndexKind::VectorSearch);
    metrics::commands::record_by_index_size(
        started,
        index.meters.stored_bytes(),
        field.map(|field| field.quantization),
        schema.is_nested(path),
    );
}

fn search(app: &App, index: &LiveIndex, envelope: &Envelope, query: &VectorQuery, ns: &str) -> Result<Document, CommandError> {
    let engine = index.searcher();
    let vectors = &engine.vectors;
    let older_than = |version: [i32; 3]| app.mongod_version.filter(|mongod| *mongod < version);
    if query.criteria.return_stored_source {
        if let Some([major, minor, patch]) = older_than(STORED_SOURCE_VERSION) {
            return Err(CommandError::from(format!(
                "The returnStoredSource setting requires MongoDB server version 8.2.0 or higher for vector indexes but got version \
                 {major}.{minor}.{patch} instead."
            )));
        }
        if !vectors.schema.stores_source() {
            return Err("storedSource is not configured for this index.".into());
        }
    }
    if query.has_index_namespace {
        return Err("index is not defined with indexNamespace".into());
    }
    if search::is_expired(envelope.deadline_timestamp_ms, TIMEOUT) {
        return Err(CommandError::Coded(MAX_TIME_MS_EXPIRED, EXPIRED.to_owned()));
    }
    let nested_enabled = crate::overrides::feature_flag("nestedVector").unwrap_or(true);
    let target = query.target(&engine, nested_enabled, envelope.explain.is_some())?;
    if vectors.schema.is_nested(&query.criteria.path) {
        QUERIES.nested.inc();
    }
    let search = Search {
        field: target.field,
        vector: &target.vector,
        candidates: target.candidates,
        limit: query.criteria.limit,
        filter: target.filter.as_ref(),
        average: query.criteria.average == Some(true),
    };
    let executes = envelope.explain.as_ref().is_none_or(|explain| explain.verbosity.executes());
    if let (true, Some(candidates), Some(field)) = (executes, target.candidates, vectors.schema.fields.get(target.field)) {
        INDEXES.record_candidates(field.quantization, candidates, query.criteria.candidates == Some(None));
    }
    let started = Instant::now();
    let found = executes.then(|| engine.nearest(&search));
    if executes {
        INDEXES.nearest.since(started);
    }
    let mut reply = Document::new();
    let shows = envelope.explain.as_ref().is_none_or(|explain| explain.verbosity.shows_results(app.mongod_version));
    if let (Some(found), true) = (&found, shows) {
        let result = |(score, doc): &Hit| {
            let mut result = doc! {"_id": engine.id_of(*doc)?, "$vectorSearchScore": f64::from(*score)};
            if query.criteria.return_stored_source {
                result.insert("storedSource", engine.stored(*doc)?);
            }
            Some(result)
        };
        reply.insert("cursor", cursor(found.iter().take(query.criteria.limit).filter_map(result).collect(), ns));
        if query.criteria.return_stored_source {
            reply.insert("vars", doc! {"SEARCH_META": {"count": {"total": 0_i64}}});
        }
    }
    if envelope.explain.is_some() {
        let explained = Explained { query, target: &target, search: &search, engine: &engine, found: found.as_deref() };
        reply.insert("explain", explained.document(started.elapsed().as_secs_f64() * 1000.0));
    }
    reply.insert("ok", 1);
    Ok(reply)
}

#[derive(Debug, Deserialize)]
#[serde(rename = "allowUnknownFields", rename_all = "camelCase")]
struct Materialize {
    #[serde(rename = "$db")]
    db: String,
    materialize_vector_search: String,
    view_name: Option<String>,
    deadline_timestamp_ms: Option<i64>,
}

/// `materializeVectorSearch`: the `vectorSearch` command that a router sends to every shard, with
/// the text of the query resolved into a vector (`MaterializeVectorSearchCommand`).
pub async fn materialize(app: &App, body: &Document) -> Result<Document, CommandError> {
    let request: Materialize = bsonx::from_document(&Context::root(), body)?;
    let Materialize { db, materialize_vector_search: collection, view_name, deadline_timestamp_ms } = &request;
    let mut query = VectorQuery::parse(body)?;
    if search::is_expired(*deadline_timestamp_ms, TIMEOUT) {
        return Err(CommandError::Coded(MAX_TIME_MS_EXPIRED, "operation exceeded time limit before embedding".to_owned()));
    }
    // The command carries no collection UUID, so the index is found by the collection's name. An
    // index that does not serve queries has what is needed too.
    let is_it = |index: &std::sync::Arc<LiveIndex>| {
        let identity = &index.stored.identity;
        let view = identity.view.as_ref().map(|view| &view.name);
        (&identity.name, &identity.database, &identity.collection) == (&query.index, db, collection)
            && view_name.as_ref().is_none_or(|name| view == Some(name))
    };
    let Some(index) = app.indexes.serving().into_iter().filter(is_it).max_by_key(|index| index.entry.index_id) else {
        let message = format!("Index '{}' not found for collection '{db}.{collection}'", query.index);
        return Err(CommandError::Coded(INDEX_NOT_FOUND, message));
    };
    if query.has_index_namespace {
        return Err("index is not defined with indexNamespace".into());
    }
    let model = resolve_command(app.embedder.as_deref(), &index, &mut query, None).await?;
    let criteria = &query.criteria;
    let mut command = doc! {"vectorSearch": collection, "$db": db};
    let copy = |command: &mut Document, key: &str| command.extend(body.get(key).map(|value| (key.to_owned(), value.clone())));
    ["viewName", "deadlineTimestampMs", "index", "path"].iter().for_each(|key| copy(&mut command, key));
    command.insert("returnStoredSource", criteria.return_stored_source);
    ["concurrent", "indexNamespace"].iter().for_each(|key| copy(&mut command, key));
    command.insert("limit", i32::try_from(criteria.limit).unwrap_or(i32::MAX));
    command.insert("exact", criteria.candidates.is_none());
    copy(&mut command, "numCandidates");
    command.insert("queryVector", Bson::from(&criteria.vector));
    ["explainOptions", "nestedOptions"].iter().for_each(|key| copy(&mut command, key));
    for key in ["filter", "parentFilter"] {
        command.extend(body.get_document(key).ok().map(|filter| (key.to_owned(), vector_filter::canonical(filter).into())));
    }
    let mut reply = doc! {"ok": 1, "command": command};
    reply.extend(model.map(|model| ("model".to_owned(), model.into())));
    Ok(reply)
}
