//! `explain`: the Lucene plan of a query and what its execution took
//! (`index/lucene/explain/information/SearchExplainInformation`).

mod aggregation;

use std::collections::{BTreeSet, HashSet};
use std::time::Instant;

use bson::{Bson, Document, doc};
use serde::Deserialize;

use super::facet::{Facets, Mode};
use super::lucene::{self, Converter};
use super::present::{Presenter, Searched};
use super::sort::{Sort, Version};
use crate::bsonx::{self, Context};
use crate::engine::{Approximate, Engine, FieldType, Matches, Occur, Query, Value, Wrapper};
use crate::query::embedded::Scope;
use crate::vector_search::explain::Segments;

/// How much an explain tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Verbosity {
    QueryPlanner,
    ExecutionStats,
    AllPlansExecution,
}

/// `Explain.FIRST_VERSION_KILLS_CURSORS_EXPLAIN`.
const KILLS_CURSORS: [i32; 3] = [8, 1, 0];

impl Verbosity {
    /// `SearchCommand.determinePopulateCursor`: whether the reply also has the results. An older
    /// mongod would leave the cursor open.
    pub fn shows_results(self, mongod: Option<[i32; 3]>) -> bool {
        self.executes() && mongod.is_none_or(|version| version >= KILLS_CURSORS)
    }

    pub fn executes(self) -> bool {
        self != Self::QueryPlanner
    }
}

/// An explained request.
#[derive(Debug, Clone)]
pub struct Request {
    pub verbosity: Verbosity,
    /// The name of the index in the query.
    pub index: String,
    /// The options of the command that explain repeats.
    pub cursor_options: Option<Document>,
    pub optimization_flags: Option<Document>,
    /// When the query started, and what its thread had used by then.
    pub started: (Instant, Usage),
}

/// What a query answered.
pub struct Answer<'a> {
    /// The query document.
    pub source: &'a Document,
    /// `SEARCH_META`.
    pub meta: &'a Document,
    /// What [`Request::aggregated`] says.
    pub aggregated: Option<Document>,
    pub facets: Option<&'a Facets>,
    pub matched: Matched,
}

/// Whether a query matched documents: collectors and highlighters report only when they had work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Matched {
    Some,
    None,
}

/// What a thread used so far: page faults that did and did not read the disk, and the time it
/// ran itself and in the kernel, in milliseconds.
#[derive(Debug, Clone, Copy, Default)]
pub struct Usage([i64; 4]);

impl Usage {
    pub fn now() -> Self {
        let stat = std::fs::read_to_string("/proc/thread-self/stat").unwrap_or_default();
        // The fields after the name of the program, which can hold spaces.
        let fields: Vec<i64> = stat.rsplit(')').next().unwrap_or_default().split_whitespace().map(|f| f.parse().unwrap_or(0)).collect();
        let field = |at: usize| fields.get(at).copied().unwrap_or(0);
        const MILLIS_PER_TICK: i64 = 10;
        Self([field(9), field(7), field(11) * MILLIS_PER_TICK, field(12) * MILLIS_PER_TICK])
    }

    /// `ResourceUsageOutput`. A query runs on one thread, in the batch after the empty first one.
    fn since(self, earlier: Self) -> Document {
        let names = ["majorFaults", "minorFaults", "userTimeMs", "systemTimeMs"];
        let used =
            names.into_iter().zip(self.0.into_iter().zip(earlier.0)).map(|(name, (now, then))| (name.to_owned(), Bson::Int64(now - then)));
        used.chain([("maxReportingThreads".to_owned(), 1.into()), ("numBatches".to_owned(), 2.into())]).collect()
    }
}

impl Request {
    /// The `explain` of a query whose index does not exist.
    pub fn without_index(&self) -> Document {
        let mut explain = doc! {"metadata": self.metadata(None)};
        explain.extend(self.resource_usage());
        explain
    }

    /// The `explain` of a query that ran.
    pub fn explain(&self, engine: &Engine, searched: Searched<'_>, presenter: &Presenter<'_>, answer: Answer<'_>) -> Document {
        let Answer { source, meta, aggregated, facets: collector, matched } = answer;
        let converter = Converter::new(engine, searched.definition, true);
        converter.flag("enableSearchQueryTimeout", false);
        if converter.flag("queryOptimizer", false) {
            // Once for each of its rules, two of which are for `vectorSearch`.
            for _rule in 0..3 {
                converter.flag("rangeBoundsMergeOptimization", false);
            }
        }
        let segments = segments(engine);
        let mut plan = converter.convert(searched.query, searched.scope);
        if self.optimization_flags.as_ref().is_some_and(|flags| flags.get_bool("omitSearchDocumentResults").unwrap_or(false)) {
            plan = plan.constant();
        }
        let sort = source.get_document("sort").or_else(|_| source.get_document("sortBetaV1")).ok();
        let sort = sort.map(|sort| self.sort(sort, engine, searched.definition, &converter));
        if sort.is_some() && converter.flag("disableBulkScorerQueryForSort", true) {
            plan = Query::wrapped(Wrapper::DisableBulkScorer, plan);
        }
        if ranks_without_score(source) {
            plan = plan.constant();
        }
        match collector.map(|facets| (facets.mode, facets.drills_sideways())) {
            Some((Mode::Counts, sideways)) => {
                let apart = converter.flag("enableDrillSidewaysFaceting", false) && sideways;
                // Counts with drill sideways are made without looking at this flag.
                let _enabled = !apart && converter.flag("enableEmbeddedScopedFacet", true);
            }
            Some((Mode::Aggregation, _)) => {
                converter.flag("enableSearchAggregationRequestedBucketLimit", true);
                if !converter.flag("enableSearchAggregationBucketLimit", true) {
                    converter.flag("enableHighCardinalityAggMetric", false);
                }
            }
            None => {}
        }
        let millis = self.started.0.elapsed().as_secs_f64() * 1000.0;
        let mut elapsed = millis;
        let mut stats = || {
            let counts = doc! {"createWeight": 1_i64, "createScorer": i64::from(segments)};
            // The whole tree runs as one: its time is reported at the top.
            let matching = std::mem::take(&mut elapsed);
            self.verbosity.executes().then(|| {
                doc! {
                    "context": {"millisElapsed": 0.0, "invocationCounts": counts},
                    "match": {"millisElapsed": matching},
                    "score": {"millisElapsed": 0.0},
                }
            })
        };
        let mut explain = doc! {"query": plan.rewrite().explain(&mut stats, None, true)};
        let mut collectors = Document::new();
        if self.verbosity.executes() && matched == Matched::Some {
            collectors.insert("allCollectorStats", doc! {"millisElapsed": 0.0});
        }
        let counted = collector.filter(|facets| facets.mode == Mode::Counts);
        collectors.extend(
            counted.and_then(|_| facets(source, engine, meta, self.verbosity, matched)).map(|facet| ("facet".to_owned(), facet.into())),
        );
        collectors.extend(sort.map(|sort| ("sort".to_owned(), sort.into())));
        if !collectors.is_empty() {
            explain.insert("collectors", collectors);
        }
        if let Some(highlighter) = &presenter.highlighter {
            // The first batch is highlighted, even without rows: Lucene picks an offset source for
            // every field before it looks at a document.
            let mut highlight = highlighter.explain();
            if self.verbosity.executes() {
                let sources = highlight.remove("offsetSources");
                highlight
                    .insert("stats", doc! {"millisElapsed": 0.0, "invocationCounts": {"executeHighlight": 1_i64, "setupHighlight": 1_i64}});
                highlight.extend(sources.map(|sources| ("offsetSources".to_owned(), sources)));
            }
            explain.insert("highlight", highlight);
        }
        if self.verbosity.executes() {
            explain.insert(
                "resultMaterialization",
                doc! {"stats": {"millisElapsed": 0.0, "invocationCounts": {"retrieveAndSerialize": 1_i64}}},
            );
        }
        // `numPartitions` splits an index; every part reports the plan of its own.
        let partitions = partitions(searched.definition);
        let merges = partitions > 1 && aggregated.is_some();
        explain.extend(aggregated.map(|aggregated| ("aggregation".to_owned(), aggregated.into())));
        let partitioned = (partitions > 1).then(|| vec![std::mem::take(&mut explain); partitions]);
        let lucene = doc! {"totalSegments": segments, "totalDocs": i32::try_from(engine.max_doc()).unwrap_or(i32::MAX)};
        if merges {
            let merge = doc! {"millisElapsed": 0.0, "invocationCounts": {"aggregationMerge": 1_i64}};
            explain.insert("aggregation", doc! {"partitionMerge": merge});
        }
        explain.insert("metadata", self.metadata(Some(lucene).filter(|_| partitions == 1)));
        explain.extend(self.resource_usage());
        if self.verbosity.executes() {
            explain
                .extend(vector_segments(engine, searched.query, millis).map(|stats| ("luceneVectorSegmentStats".to_owned(), stats.into())));
        }
        explain.extend(partitioned.map(|parts| ("indexPartitionExplain".to_owned(), parts.into())));
        explain.insert("featureFlags", converter.evaluated_flags());
        if searched.fired > 0 {
            explain.insert("optimizerRulesFired", vec!["RangeBoundsMergeOperatorRule"; searched.fired]);
        }
        explain
    }

    /// The `aggregation` section, for facets that aggregate over all hits.
    pub fn aggregated(&self, facets: &Facets, engine: &Engine, matches: &Matches, matched: Matched) -> Option<Document> {
        let facets = Some(facets).filter(|facets| self.verbosity.executes() && facets.mode == Mode::Aggregation)?;
        let docs = matches.iter().map(|(doc, _)| *doc).collect();
        let definition = engine.definition();
        aggregation::explain(&facets.facets, engine, definition, docs, partitions(definition), matched).ok()
    }

    fn metadata(&self, lucene: Option<Document>) -> Document {
        let mut metadata = doc! {"mongotVersion": "1.80.0", "mongotHostName": "mongot-community", "indexName": &self.index};
        let options = [("cursorOptions", &self.cursor_options), ("optimizationFlags", &self.optimization_flags), ("lucene", &lucene)];
        metadata.extend(options.into_iter().filter_map(|(name, options)| Some((name.to_owned(), options.clone()?.into()))));
        metadata
    }

    fn resource_usage(&self) -> Option<(String, Bson)> {
        self.verbosity.executes().then(|| ("resourceUsage".to_owned(), Usage::now().since(self.started.1).into()))
    }

    /// `SortStats`.
    fn sort(&self, sort: &Document, engine: &Engine, definition: &Document, converter: &Converter<'_>) -> Document {
        let kinds = |path: &str| -> BTreeSet<&str> {
            let values = [false, true].into_iter().flat_map(|multiple| engine.column(path, multiple));
            values.filter_map(|(_, value)| sortable(&value)).collect()
        };
        let types = |path: &String| {
            let kinds = kinds(path);
            (!kinds.is_empty()).then(|| (path.clone(), kinds.into_iter().collect::<Vec<_>>().into()))
        };
        let mut stats = doc! {"fieldInfos": sort.keys().filter_map(types).collect::<Document>()};
        if self.verbosity.executes() {
            stats.insert("stats", doc! {"prunedResultIterator": {"millisElapsed": 0.0}, "comparator": {"millisElapsed": 0.0}});
        }
        if let Some(index) = definition.get("sort") {
            let parse = |sort: &Bson| Sort::parse(&Context::root(), sort, Version::Sort).ok();
            // An index sort is made for the types of the mapping, a query sort for those of the values.
            let same_types = |path: &str| (kinds(path).len() == 1) == (Sort::types(engine, path).count() == 1);
            let uses = parse(&sort.clone().into()).zip(parse(index)).is_some_and(|(sort, index)| sort.starts(&index, same_types));
            stats.insert("usesIndexSort", uses);
        }
        let scopes = sort.iter().filter_map(|(path, options)| Some((path, options.as_document()?.get_document("embeddedDocument").ok()?)));
        let scopes: Vec<_> = scopes.collect();
        if !scopes.is_empty() {
            converter.flag("enableEmbeddedScopedSort", true);
        }
        let scoped = scopes.into_iter().filter_map(|(path, scope)| {
            let parsed: Scope = bsonx::from_document(&Context::root(), scope).ok()?;
            let query = parsed.query(engine).ok()?;
            let plan = converter.convert(&query, Some(&parsed.path)).explain(&mut || None, None, false);
            Some((path.clone(), doc! {"path": &parsed.path, "query": plan}.into()))
        });
        let scoped: Document = scoped.collect();
        if !scoped.is_empty() {
            stats.insert("embeddedDocuments", scoped);
        }
        stats
    }
}

/// Whether a sort never reads the scores: `IndexSearcher.rewrite` makes the query constant then.
fn ranks_without_score(source: &Document) -> bool {
    let parsed = |name, version| Sort::parse(&Context::root(), source.get(name)?, version).ok();
    let sort = parsed("sort", Version::Sort).or_else(|| parsed("sortBetaV1", Version::BetaV1));
    sort.is_some_and(|sort| !sort.uses_score())
}

fn partitions(definition: &Document) -> usize {
    definition.get_i32("numPartitions").ok().and_then(|parts| usize::try_from(parts).ok()).unwrap_or(1)
}

/// Fills in the id of the cursor of the results, wherever an explain tells about aggregations.
pub fn set_cursor(explain: &mut Document, cursor: i64) {
    if let Ok(query) = explain.get_document_mut("aggregation").and_then(|aggregation| aggregation.get_document_mut("query")) {
        query.insert("cursorId", cursor);
    }
    let parts = explain.get_array_mut("indexPartitionExplain").into_iter().flatten();
    parts.filter_map(Bson::as_document_mut).for_each(|part| set_cursor(part, cursor));
}

/// The type a value sorts as (`FieldToSortableTypesMapping`). The names order as their types do.
fn sortable(value: &Value) -> Option<&'static str> {
    Some(match value {
        Value::Boolean(_) => "boolean",
        Value::Date(_) => "dateV2",
        Value::Null => "null",
        Value::Double(_) => "numberDoubleV2",
        Value::Long(_) | Value::NanInteger => "numberInt64V2",
        Value::ObjectId(_) => "objectId",
        Value::Token(_) => "token",
        Value::Uuid(_) => "uuid",
        Value::Present | Value::Point(..) | Value::Shape(_) => return None,
    })
}

/// `FacetStats`: per string facet the buckets returned and the distinct values of its path.
fn facets(source: &Document, engine: &Engine, meta: &Document, verbosity: Verbosity, matched: Matched) -> Option<Document> {
    let facets = source.get_document("facet").ok()?.get_document("facets").ok()?;
    let string = facets.iter().filter_map(|(name, facet)| Some((name, facet.as_document()?)));
    let string = string.filter(|(_, facet)| facet.get_str("type").is_ok_and(|kind| kind == "string"));
    let cardinalities = string.filter_map(|(name, facet)| {
        let path = facet.get_str("path").ok()?;
        let buckets = meta.get_document("facet").ok()?.get_document(name).ok()?.get_array("buckets").ok()?;
        let queried = i32::try_from(buckets.len()).ok()?;
        // The values the facet reads: those of a `stringFacet` field before those of a `token` one.
        let types = engine.types(path, None);
        let facet = types.iter().find(|kind| matches!(kind, FieldType::StringFacet));
        let column = facet.or_else(|| types.iter().find(|kind| matches!(kind, FieldType::Token(_))))?.column(path);
        let values = [false, true].into_iter().flat_map(|multiple| engine.column(&column, multiple));
        // A `stringFacet` field has no ordinal for an empty string; a `token` field has one.
        let values: BTreeSet<String> = values
            .filter_map(|(_, value)| if let Value::Token(text) = value.as_ref() { Some(text.clone()) } else { None })
            .filter(|text| facet.is_none() || !text.is_empty())
            .collect();
        Some((name.clone(), doc! {"queried": queried, "total": i32::try_from(values.len()).ok()?}.into()))
    });
    let cardinalities: Document = cardinalities.collect();
    let mut stats = Document::new();
    if verbosity.executes() && matched == Matched::Some {
        stats.insert("collectorStats", doc! {"millisElapsed": 0.0});
    }
    if verbosity.executes() {
        stats.insert("createCountsStats", doc! {"millisElapsed": 0.0});
    }
    if !cardinalities.is_empty() {
        stats.insert("stringFacetCardinalities", cardinalities);
    }
    (!stats.is_empty()).then_some(stats)
}

/// The segment stats of the approximate search of a `vectorSearch` operator.
fn vector_segments(engine: &Engine, query: &Query, millis: f64) -> Option<Vec<Document>> {
    let knn = lucene::knn(query)?;
    let Approximate { candidates, found } = knn.approximate.as_ref()?;
    let accepted = knn.filter.as_ref().map(|filter| {
        let filter = Query::compose(vec![filter.as_ref().clone(), Query::Exists(knn.path.clone())], Occur::Filter);
        filter.run(engine).into_iter().map(|(doc, _)| doc).collect::<HashSet<_>>()
    });
    let segments = Segments { engine, candidates: *candidates, millis };
    Some(segments.documents(&found.iter().copied().collect(), accepted.as_ref()))
}

/// The segments of an index right after its documents came in: each indexing thread that had
/// work flushes one.
fn segments(engine: &Engine) -> i32 {
    let writers = std::thread::available_parallelism().map_or(1, usize::from);
    i32::try_from(engine.max_doc().min(writers)).unwrap_or(i32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case(Verbosity::QueryPlanner, None, false)]
    #[case(Verbosity::QueryPlanner, Some([8, 2, 0]), false)]
    #[case(Verbosity::ExecutionStats, None, true)]
    #[case(Verbosity::ExecutionStats, Some([8, 0, 9]), false)]
    #[case(Verbosity::AllPlansExecution, Some([8, 1, 0]), true)]
    fn results_are_shown_to_a_mongod_that_closes_their_cursor(
        #[case] verbosity: Verbosity,
        #[case] mongod: Option<[i32; 3]>,
        #[case] expected: bool,
    ) {
        assert_eq!(verbosity.shows_results(mongod), expected);
    }
}
