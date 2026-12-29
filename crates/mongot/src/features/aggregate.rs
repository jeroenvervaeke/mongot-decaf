//! Search aggregation: facets with metrics and nested facets (`index/query/aggregation`,
//! `AggregationValidator`, `LuceneAggregationContextFieldResolver`).

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::BTreeMap;

use bson::{Bson, Document, doc};

use super::buckets::{Found, Grouping};
use super::facet::{Content, Facet, Kind, Metric, Operation};
use super::merge::Aliases;
use super::stored_source::{self, StoredSource};
use crate::engine::{DocId, Engine, FieldType, Value, mql_order};
use crate::overrides::dynamic_feature_flag;

const MAX_REQUESTED_BUCKETS: u64 = 100_000;
/// `LuceneConfig.aggregationMaxBuckets`.
const MAX_ESTIMATED_BUCKETS: usize = 1_000_000;

/// A matching document, with its place in the order of the query.
#[derive(Debug, Clone, Copy)]
pub struct Member {
    pub doc: DocId,
    pub rank: usize,
    /// Whether the document is in several buckets or has several values of a facet around the
    /// metric: `sum` and `avg` leave it out, so totals add up.
    pub multiple: bool,
}

/// What an aggregation reads.
pub struct Input<'a> {
    pub engine: &'a Engine,
    /// The index definition, for what it stores of the source documents.
    pub definition: &'a Document,
    pub return_stored_source: bool,
    /// The values the query sorts by, per rank; `None` without a sort.
    pub sort_values: Option<Vec<Vec<Bson>>>,
}

pub struct Bucket {
    key: Bson,
    pub members: Vec<Member>,
}

/// Fails when the facets ask for more buckets than the reference allows
/// (`TopAggregationSpec.MAX_REQUESTED_BUCKETS`).
pub fn check_requested_buckets(facets: &[(String, Facet)]) -> Result<(), String> {
    if !dynamic_feature_flag("mongot.featureFlag.enableSearchAggregationRequestedBucketLimit").unwrap_or(true) {
        return Ok(());
    }
    let requested = |facet: &Facet| {
        let per_level = facet.levels().map(|level| match level.kind {
            Kind::String => u64::from(level.num_buckets),
            _ => u64::try_from(level.range_keys().count()).unwrap_or(u64::MAX),
        });
        per_level.fold(1, u64::saturating_mul)
    };
    // Java's sum saturates as a `long`.
    let requested = facets.iter().map(|(_, facet)| requested(facet)).fold(0, u64::saturating_add).min(i64::MAX.unsigned_abs());
    if requested <= MAX_REQUESTED_BUCKETS {
        return Ok(());
    }
    Err(format!("The requested number of aggregation buckets must be within bounds [1..{MAX_REQUESTED_BUCKETS}] (is {requested})"))
}

impl Input<'_> {
    /// Checks the facets against the index definition.
    pub fn validate(&self, facets: &[(String, Facet)]) -> Result<(), String> {
        let levels = || facets.iter().flat_map(|(_, facet)| facet.levels());
        for level in levels().filter(|level| level.kind != Kind::String) {
            let legacy = self.engine.types(&level.path, None).iter().any(|kind| match level.kind {
                Kind::Number => matches!(kind, FieldType::NumberFacet(_)),
                _ => matches!(kind, FieldType::DateFacet),
            });
            if legacy && self.grouped_type(level).is_none() {
                return Err(format!(
                    "Cannot aggregate on field \"{}\" because it is indexed as a legacy \"numberFacet\" or \"dateFacet\" field. Search aggregation requires a \"number\" or \"date\" field.",
                    level.path
                ));
            }
        }
        let metrics = || facets.iter().flat_map(|(_, facet)| facet.metrics()).map(|(_, metric)| metric);
        let of = |operations: [Operation; 2]| metrics().filter(move |metric| operations.contains(&metric.operation));
        if let Some(metric) = of([Operation::Min, Operation::Max]).find(|metric| self.readable(&metric.path).next().is_none()) {
            return Err(format!(
                "Cannot use a min/max aggregation on field \"{}\" because it was not indexed as any of the following types: [BOOLEAN, DATE, NUMBER, OBJECT_ID, TOKEN, UUID].",
                metric.path
            ));
        }
        levels().try_for_each(|level| self.grouping(level).map(drop))?;
        let is_number = |path: &str| self.engine.types(path, None).iter().any(|kind| matches!(kind, FieldType::Number(_)));
        if let Some(metric) = of([Operation::Sum, Operation::Avg]).find(|metric| !is_number(&metric.path)) {
            return Err(format!("Cannot facet on field \"{}\" \"\" because it was not indexed as a \"number\" field.", metric.path));
        }
        of([Operation::First, Operation::Last]).try_for_each(|metric| self.check_ordered(&metric.path))?;
        check_requested_buckets(facets)?;
        self.check_estimated_buckets(facets)
    }

    /// `AggregationValidator.validateBucketLimit`: every value of every string field in a bucket
    /// of its own.
    fn check_estimated_buckets(&self, facets: &[(String, Facet)]) -> Result<(), String> {
        if !dynamic_feature_flag("mongot.featureFlag.enableSearchAggregationBucketLimit").unwrap_or(true) {
            return Ok(());
        }
        let branch = |facet: &Facet| {
            let levels = facet.levels().filter(|level| level.kind == Kind::String);
            let buckets = levels.scan(1_usize, |parents, level| {
                *parents = parents.saturating_mul(self.engine.reader(&level.path).cardinality());
                Some(*parents)
            });
            buckets.fold(0, usize::saturating_add)
        };
        if facets.iter().map(|(_, facet)| branch(facet)).fold(0, usize::saturating_add) <= MAX_ESTIMATED_BUCKETS {
            return Ok(());
        }
        Err(format!(
            "The facets query materializes over {MAX_ESTIMATED_BUCKETS} buckets, which is not supported. Reduce the total buckets by reducing nested facet depth or facet on fields with cardinality below {MAX_ESTIMATED_BUCKETS}."
        ))
    }

    /// The types at `path` whose values a metric can read.
    fn readable(&self, path: &str) -> impl Iterator<Item = &FieldType> {
        self.engine.types(path, None).iter().filter(|kind| {
            matches!(
                kind,
                FieldType::Boolean | FieldType::Date | FieldType::Number(_) | FieldType::ObjectId | FieldType::Token(_) | FieldType::Uuid
            )
        })
    }

    /// Whether the index keeps the source at `path` (`StoredSourceDefinition.isStored`).
    fn is_stored(&self, path: &str) -> bool {
        StoredSource::of(self.definition, None).is_some_and(|stored| stored.keeps(path))
    }

    /// `first` and `last` read the stored source when the query returns it, and typed values
    /// otherwise.
    fn check_ordered(&self, path: &str) -> Result<(), String> {
        let stored = self.is_stored(path);
        if (self.return_stored_source && stored) || self.readable(path).next().is_some() {
            return Ok(());
        }
        let remedy = if stored {
            ". Set \"returnStoredSource\" to read it from the index's storedSource instead."
        } else {
            ", and it is not covered by the index's storedSource."
        };
        Err(format!(
            "Cannot use a token-valued aggregation on field \"{path}\" because it is indexed with no type search aggregation can read from doc values{remedy}"
        ))
    }

    fn grouped_type(&self, facet: &Facet) -> Option<&FieldType> {
        self.engine.types(&facet.path, None).iter().find(|kind| match facet.kind {
            Kind::String => matches!(kind, FieldType::Token(_)),
            Kind::Number => matches!(kind, FieldType::Number(_)),
            Kind::Date => matches!(kind, FieldType::Date),
        })
    }

    /// How the facet groups documents; `None` for a string facet on a field without tokens, which
    /// has no buckets.
    fn grouping(&self, facet: &Facet) -> Result<Option<Grouping<'_>>, String> {
        let Some(kind) = self.grouped_type(facet) else {
            return match facet.kind {
                Kind::String => Ok(None),
                Kind::Number => Err("Numeric field is not indexed for faceting".to_owned()),
                Kind::Date => Err("Date field is not indexed for faceting".to_owned()),
            };
        };
        let grouping = Grouping::new(self.engine, facet, kind);
        let descent = grouping.edges().windows(2).position(|pair| matches!(pair, [low, high] if low >= high));
        match descent {
            Some(at) => Err(format!("boundaries must be strictly ascending in encoded space at index {}", at + 1)),
            None => Ok(Some(grouping)),
        }
    }

    pub fn buckets(&self, facet: &Facet, members: &[Member]) -> Result<Vec<Bucket>, String> {
        let Some(grouping) = self.grouping(facet)? else {
            return Ok(Vec::new());
        };
        let (mut buckets, mut outside) = (BTreeMap::<usize, Vec<Member>>::new(), Vec::new());
        let mut found = Found::default();
        for member in members {
            grouping.find(&[member.doc], &mut found);
            let member = Member { multiple: member.multiple || found.values > 1, ..*member };
            if found.buckets.is_empty() {
                outside.push(member);
            }
            found.buckets.iter().for_each(|bucket| buckets.entry(*bucket).or_default().push(member));
        }
        if facet.kind == Kind::String {
            // Every segment has numbers of its own for the strings.
            let mut terms: BTreeMap<&str, Vec<Member>> = BTreeMap::new();
            buckets.into_iter().for_each(|(bucket, members)| terms.entry(grouping.string(bucket)).or_default().extend(members));
            return Ok(terms.into_iter().map(|(term, members)| Bucket { key: term.into(), members }).collect());
        }
        let ranges = (0..grouping.len()).map(|range| buckets.remove(&range).unwrap_or_default());
        Ok(facet.range_keys().zip(ranges.chain([outside])).map(|(key, members)| Bucket { key, members }).collect())
    }

    /// `{name: {buckets: [..]}}`: the facets of a query that is not merged with other shards.
    pub fn to_document(&self, facets: &[(String, Facet)], members: &[Member]) -> Result<Document, String> {
        facets.iter().map(|(name, facet)| Ok((name.clone(), self.facet(facet, members)?.into()))).collect()
    }

    fn facet(&self, facet: &Facet, members: &[Member]) -> Result<Document, String> {
        let mut buckets = self.buckets(facet, members)?;
        if facet.kind == Kind::String {
            buckets.sort_by_key(|bucket| Reverse(bucket.members.len()));
            buckets.truncate(usize::try_from(facet.num_buckets).unwrap_or(usize::MAX));
        }
        let bucket = |Bucket { key, members }: Bucket| {
            let mut bucket = doc! {"_id": key};
            match &facet.content {
                Content::Metrics(metrics) => {
                    bucket.extend(metrics.iter().map(|(name, metric)| (name.clone(), self.metric(metric, &members))));
                }
                Content::Nested(nested) if nested.0 == "count" => return Err("Facet name 'count' is reserved".to_owned()),
                Content::Nested(nested) => {
                    bucket.insert("count", doc! {"total": long(members.len())});
                    bucket.insert(&nested.0, self.facet(&nested.1, &members)?);
                }
            }
            Ok(bucket)
        };
        Ok(doc! {"buckets": buckets.into_iter().map(bucket).collect::<Result<Vec<_>, _>>()?})
    }

    /// A row per bucket of the innermost facets, for mongos to merge with those of other shards
    /// (`AggregationResult.toIntermediateBson`).
    pub fn to_rows(&self, facets: &[(String, Facet)], members: &[Member]) -> Result<Vec<Document>, String> {
        let aliases = Aliases::of(facets, self.sort_values.is_some());
        let mut rows = Vec::new();
        for (name, facet) in facets {
            self.collect_rows(facet, members, &Document::new(), &mut |keys, members| {
                let mut row = doc! {"$meta/keys": keys, "count": long(members.len())};
                for (name, metric) in facet.metrics() {
                    let partials = self.partials(name, metric, members).into_iter();
                    row.extend(partials.map(|(partial, value)| (aliases.metric(&partial), value)));
                }
                row.insert("$meta/group_name", aliases.facet(name));
                rows.push(row);
            })?;
        }
        Ok(rows)
    }

    /// Whether a first or last metric takes a document in some bucket.
    pub fn takes_ordered(&self, facets: &[(String, Facet)], members: &[Member]) -> Result<bool, String> {
        let mut taken = false;
        for (_, facet) in facets {
            self.collect_rows(facet, members, &Document::new(), &mut |_, members| {
                let ordered = facet.metrics().iter().filter(|(_, metric)| metric.operation.reads_order());
                taken |= ordered.into_iter().any(|(_, metric)| winner(metric, members).is_some());
            })?;
        }
        Ok(taken)
    }

    fn collect_rows(
        &self,
        facet: &Facet,
        members: &[Member],
        keys: &Document,
        emit: &mut dyn FnMut(Document, &[Member]),
    ) -> Result<(), String> {
        for bucket in self.buckets(facet, members)? {
            let mut keys = keys.clone();
            keys.insert(format!("k{}", keys.len()), bucket.key);
            match facet.nested() {
                Some((_, nested)) => self.collect_rows(nested, &bucket.members, &keys, emit)?,
                None => emit(keys, &bucket.members),
            }
        }
        Ok(())
    }

    fn metric(&self, metric: &Metric, members: &[Member]) -> Bson {
        match metric.operation {
            Operation::Count => long(members.len()),
            Operation::Sum => self.numbers(metric, members).0.into(),
            Operation::Avg => match self.numbers(metric, members) {
                (_, 0) => Bson::Null,
                #[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "Java divides by the long as a double")]
                (sum, count) => (sum / count as f64).into(),
            },
            Operation::Min | Operation::Max => self.extreme(metric, members).unwrap_or(Bson::Null),
            Operation::First | Operation::Last => winner(metric, members).map_or(Bson::Null, |winner| self.value(metric, winner)),
        }
    }

    /// The parts of a metric that another shard's parts are merged with, under the names that
    /// [`Aliases`] shortens.
    fn partials(&self, name: &str, metric: &Metric, members: &[Member]) -> Vec<(String, Bson)> {
        let own = |value| vec![(format!("{}_{name}", metric.name()), value)];
        match metric.operation {
            Operation::Avg => {
                let (sum, count) = self.numbers(metric, members);
                vec![(format!("avg_sum_{name}"), sum.into()), (format!("avg_count_{name}"), count.into())]
            }
            Operation::Min | Operation::Max => {
                let encoded = |value| if value == Bson::Null { Bson::MinKey } else { value };
                self.extreme(metric, members).map(|value| own(encoded(value))).unwrap_or_default()
            }
            Operation::First | Operation::Last => {
                let partial = |part: &str, value| (format!("{}_{part}_{name}", metric.name()), value);
                let Some(winner) = winner(metric, members) else {
                    return vec![partial("has", false.into())];
                };
                let mut partials = vec![partial("has", true.into()), partial("value", self.value(metric, winner))];
                partials.extend(
                    self.sort_values
                        .iter()
                        .flat_map(|values| values.get(winner.rank))
                        .map(|values| partial("key", numbered(values).into())),
                );
                partials
            }
            _ => own(self.metric(metric, members)),
        }
    }

    /// The sum and the number of the single numbers of the documents.
    fn numbers(&self, metric: &Metric, members: &[Member]) -> (f64, i64) {
        let values = self.engine.reader(&metric.path);
        let single = |member: &Member| {
            let mut numbers = values.values(member.doc).filter_map(|value| value.number());
            numbers.next().filter(|_| numbers.next().is_none() && !member.multiple)
        };
        let numbers = members.iter().filter_map(single);
        numbers.fold((0.0, 0), |(sum, count), (_, number)| (sum + number, count + 1))
    }

    /// The lowest or highest value of any type; a null counts as the lowest value.
    fn extreme(&self, metric: &Metric, members: &[Member]) -> Option<Bson> {
        let reader = self.engine.reader(&metric.path);
        let values = members.iter().flat_map(|member| reader.values(member.doc));
        let by_value = |a: &Cow<'_, Value>, b: &Cow<'_, Value>| mql_order(a, b);
        let extreme = if metric.operation == Operation::Min { values.min_by(by_value) } else { values.max_by(by_value) };
        extreme.map(|value| value.as_ref().into())
    }

    /// The value of one document: null without one, and an array of several.
    fn value(&self, metric: &Metric, member: Member) -> Bson {
        if self.return_stored_source && self.is_stored(&metric.path) {
            let source = self.engine.element(member.doc);
            return source.and_then(|source| stored_source::value(&source, &metric.path)).unwrap_or(Bson::Null);
        }
        let mut values: Vec<_> = self.engine.reader(&metric.path).values(member.doc).collect();
        // Doc values are kept in order, and all but the numbers and dates once.
        values.sort_by(|a, b| mql_order(a, b));
        let mut values: Vec<Bson> = values.iter().map(|value| value.as_ref().into()).collect();
        values.dedup_by(|a, b| a == b && !matches!(a, Bson::Int64(_) | Bson::Double(_) | Bson::DateTime(_)));
        match values.len() {
            0 | 1 => values.pop().unwrap_or(Bson::Null),
            _ => values.into(),
        }
    }
}

/// The document that `first` or `last` reads its value from.
fn winner(metric: &Metric, members: &[Member]) -> Option<Member> {
    let by_rank = |member: &&Member| member.rank;
    let winner = if metric.operation == Operation::First { members.iter().min_by_key(by_rank) } else { members.iter().max_by_key(by_rank) };
    winner.copied()
}

/// `{_0: .., _1: ..}`.
pub fn numbered(values: &[Bson]) -> Document {
    (0..).zip(values).map(|(at, value)| (format!("_{at}"), value.clone())).collect()
}

fn long(count: usize) -> Bson {
    i64::try_from(count).unwrap_or(i64::MAX).into()
}

#[cfg(test)]
mod tests;
