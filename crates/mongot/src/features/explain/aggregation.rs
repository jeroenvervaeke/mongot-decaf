//! The `aggregation` section of an explain: the tree of facets and metrics with what each of
//! them collected (`AggregationStats`, `AggregationNodeStats`).

use bson::{Bson, Document, doc};

use super::Matched;
use crate::engine::{DocId, Engine, FieldType};
use crate::features::aggregate::{Input, Member};
use crate::features::facet::{Content, Facet, Kind, Metric, Operation};

/// The documents of one bucket, and whether the reply keeps the bucket.
type Parent = (Vec<Member>, bool);

/// What the nodes add up to.
#[derive(Default)]
struct Totals {
    nodes: Document,
    depth: i32,
    buckets: usize,
    members: usize,
}

/// Explains the facets over the matching documents. The cursor id is filled in once there is one.
pub fn explain(
    facets: &[(String, Facet)],
    engine: &Engine,
    definition: &Document,
    docs: Vec<DocId>,
    partitions: usize,
    matched: Matched,
) -> Result<Document, String> {
    let input = Input { engine, definition, return_stored_source: false, sort_values: None };
    let all = docs.into_iter().map(|doc| Member { doc, rank: 0, multiple: false }).collect();
    let (parents, mut totals) = ([(all, true)], Totals::default());
    let children = facets.iter().map(|(name, facet)| grouping(&input, name, facet, &parents, 2, &mut totals));
    let children = children.collect::<Result<Vec<_>, _>>()?;
    let area = |name: &str| doc! {"millisElapsed": 0.0, "invocationCounts": {name: 1_i64}};
    let mut explain = doc! {"collect": area("aggregationCollect")};
    // The accumulators report their time once a segment has a scorer.
    if matched == Matched::Some {
        explain.insert("accumulatorCollect", area("collect"));
    }
    explain.extend(doc! {
        "query": {
            "cursorId": 0_i64,
            "partitionCount": i32::try_from(partitions).unwrap_or(i32::MAX),
            "treeDepth": totals.depth,
            "nodeCountsByType": totals.nodes,
            "observedBuckets": long(totals.buckets),
            "observedHeapBytes": long(totals.members * size_of::<Member>()),
        },
        "tree": {"name": "_top", "observedBuckets": 0_i64, "collectInvocations": 0_i64, "children": children},
    });
    Ok(explain)
}

/// The node of a facet, with the nodes below it.
fn grouping(input: &Input<'_>, name: &str, facet: &Facet, parents: &[Parent], depth: i32, totals: &mut Totals) -> Result<Document, String> {
    // Only string facets leave buckets out of the reply.
    let (kind, requested, limit) = match facet.kind {
        Kind::String => ("terms", facet.num_buckets, usize::try_from(facet.num_buckets).unwrap_or(usize::MAX)),
        _ => ("boundary", u32::try_from(facet.range_keys().count()).unwrap_or(u32::MAX), usize::MAX),
    };
    let (mut observed, mut buckets) = (0, Vec::new());
    for (members, kept) in parents {
        let mut found = input.buckets(facet, members)?;
        if facet.kind == Kind::String {
            found.sort_by_key(|bucket| std::cmp::Reverse(bucket.members.len()));
        }
        // Every bucket of a parent counts, also of one that the reply leaves out.
        observed += found.len();
        buckets.extend(found.into_iter().enumerate().map(|(at, bucket)| (bucket.members, *kept && at < limit)));
    }
    let invocations = buckets.iter().map(|(members, _)| members.len()).sum();
    totals.add(kind, depth);
    totals.buckets += observed;
    totals.members += invocations;
    let children: Vec<Document> = match &facet.content {
        Content::Nested(nested) => vec![grouping(input, &nested.0, &nested.1, &buckets, depth + 1, totals)?],
        Content::Metrics(metrics) => {
            metrics.iter().for_each(|_| totals.add("metric", depth + 1));
            metrics.iter().map(|(name, metric)| metric_node(input.engine, name, metric, invocations)).collect()
        }
    };
    let mut node = doc! {"name": name, "type": kind, "path": &facet.path, "requestedBuckets": i32::try_from(requested).unwrap_or(i32::MAX)};
    node.extend(doc! {"observedBuckets": long(observed), "collectInvocations": long(invocations)});
    node.extend((!children.is_empty()).then(|| ("children".to_owned(), children.into())));
    Ok(node)
}

fn metric_node(engine: &Engine, name: &str, metric: &Metric, invocations: usize) -> Document {
    let int64 = |kind: &FieldType| matches!(kind, FieldType::Number(number) if number.is_int64());
    let path = match metric.operation {
        Operation::Count => None,
        // These read the field that holds the numbers of the path.
        Operation::Sum | Operation::Avg => {
            let kind = if engine.types(&metric.path, None).iter().any(int64) { "int64V2" } else { "doubleV2" };
            Some(format!("$type:{kind}/{}", metric.path))
        }
        _ => Some(metric.path.clone()),
    };
    let mut node = doc! {"name": name, "type": "metric"};
    node.extend(path.map(|path| ("path".to_owned(), path.into())));
    node.extend(doc! {"observedBuckets": 0_i64, "collectInvocations": long(invocations)});
    node
}

impl Totals {
    fn add(&mut self, kind: &str, depth: i32) {
        let count = self.nodes.get_i64(kind).unwrap_or(0);
        self.nodes.insert(kind, count + 1);
        self.depth = self.depth.max(depth);
    }
}

fn long(count: usize) -> Bson {
    i64::try_from(count).unwrap_or(i64::MAX).into()
}
