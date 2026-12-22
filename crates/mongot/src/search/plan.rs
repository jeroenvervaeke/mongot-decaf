//! `planShardedSearch`: the pipeline mongos runs to merge the meta results of the shards, and
//! the order to merge their results in (`ShardedSearchPlanner`). No index is read.

use bson::{Bson, Document, doc};
use serde::{Deserialize, Deserializer};

use crate::bsonx::{Context, ParseError, Parsed, from_document};
use crate::features::aggregate::check_requested_buckets;
use crate::features::facet::{Facet, Facets, Kind, Mode};
use crate::features::sort::Version;
use crate::features::{SearchQuery, merge};

/// `PlanShardedSearchCommandDefinition`, in the order the reference reads its fields.
#[derive(Debug, Deserialize)]
#[serde(rename = "allowUnknownFields", rename_all = "camelCase")]
struct Plan {
    #[serde(rename = "$db")]
    _db: String,
    #[serde(rename = "planShardedSearch")]
    _collection: String,
    #[serde(deserialize_with = "crate::bsonx::document")]
    query: Document,
    #[serde(default)]
    search_features: SearchFeatures,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename = "allowUnknownFields", rename_all = "camelCase")]
struct SearchFeatures {
    /// 1 when mongos can merge sorted results.
    #[serde(default, deserialize_with = "zero_or_one")]
    sharded_sort: i32,
}

fn zero_or_one<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i32, D::Error> {
    let flag = i32::deserialize(deserializer)?;
    let valid = (0..=1).contains(&flag).then_some(flag);
    valid.ok_or_else(|| serde::de::Error::custom("shardedSort must be set to 0 or 1"))
}

pub fn run(body: &Document) -> Parsed<Document> {
    let plan: Plan = from_document(&Context::root(), body)?;
    let query = SearchQuery::parse(&plan.query)?;
    query.validate(false).map_err(ParseError::plain)?;
    let directions = query.directions();
    let is_beta = query.sort.as_ref().is_some_and(|sort| sort.version == Version::BetaV1);
    let sort_spec = match directions.as_ref().filter(|_| !is_beta) {
        None => doc! {"$searchScore": -1},
        Some(_) if plan.search_features.sharded_sort == 0 => {
            return Err(ParseError::plain("Sharded sort is not supported for this MongoDB deployment"));
        }
        Some(orders) => (0..).zip(orders).map(|(at, order)| (format!("$searchSortValues._{at}"), Bson::from(*order))).collect(),
    };
    let pipeline = match &query.facets {
        Some(Facets { facets, mode: Mode::Aggregation, .. }) => {
            let directions = directions.unwrap_or_default();
            let pipeline = check_requested_buckets(facets).and_then(|()| merge::pipeline(facets, query.count.kind.key(), &directions));
            pipeline.map_err(ParseError::plain)?
        }
        facets => count_pipeline(&query, facets.as_ref().map_or(&[], |facets| &facets.facets)),
    };
    Ok(doc! {"ok": 1, "metaPipeline": pipeline, "sortSpec": sort_spec, "protocolVersion": 1})
}

/// Sums the counts the shards report per bucket, splits them by facet, and shapes the result as
/// `SEARCH_META`.
fn count_pipeline(query: &SearchQuery, facets: &[(String, Facet)]) -> Vec<Document> {
    let mut branches = doc! {"count": [{"$match": {"_id.type": {"$eq": "count"}}}]};
    let mut buckets = Document::new();
    for (name, facet) in facets {
        let mut branch = vec![doc! {"$match": {"_id.type": {"$eq": "facet"}, "_id.tag": {"$eq": name}}}];
        branch.extend(match facet.kind {
            Kind::String => vec![doc! {"$sort": {"value": -1, "_id": 1}}, doc! {"$limit": facet.num_buckets}],
            Kind::Number => vec![doc! {"$sort": {"_id.bucket": 1}}],
            // A default bucket has a string for a key and comes last.
            Kind::Date => {
                let key = doc! {"$convert": {"input": "$_id.bucket", "to": "long", "onError": "$_id.bucket"}};
                vec![doc! {"$addFields": {"sortField": key}}, doc! {"$sort": {"sortField": 1}}]
            }
        });
        branches.insert(name, branch);
        let counts = doc! {"_id": "$$bucket._id.bucket", "count": "$$bucket.value"};
        let map = doc! {"input": format!("${name}"), "as": "bucket", "in": counts};
        buckets.insert(name, doc! {"buckets": {"$map": map}});
    }
    let mut replacement = doc! {"count": {query.count.kind.key(): {"$first": "$count.value"}}};
    if !buckets.is_empty() {
        replacement.insert("facet", buckets);
    }
    let group = doc! {"_id": {"type": "$type", "tag": "$tag", "bucket": "$bucket"}, "value": {"$sum": "$count"}};
    vec![doc! {"$group": group}, doc! {"$facet": branches}, doc! {"$replaceWith": replacement}]
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn plan(query: Document, features: Document) -> Parsed<Document> {
        let mut command = doc! {"planShardedSearch": "movies", "$db": "test", "query": query};
        command.extend(features);
        run(&command)
    }

    #[test]
    fn an_operator_query_merges_only_the_count() {
        let query = doc! {"exists": {"path": "a"}, "count": {"type": "total"}};
        let reply = plan(query, doc! {}).unwrap();
        assert_eq!(reply.get_document("sortSpec").unwrap(), &doc! {"$searchScore": -1});
        assert_eq!(
            reply.get_array("metaPipeline").unwrap().last(),
            Some(&Bson::Document(doc! {"$replaceWith": {"count": {"total": {"$first": "$count.value"}}}}))
        );
    }

    #[test]
    fn facets_come_in_the_order_of_the_reference() {
        let facets: Document =
            ["f0", "genres", "years"].map(|name| (name.to_owned(), doc! {"type": "string", "path": "a"}.into())).into_iter().collect();
        let reply = plan(doc! {"facet": {"facets": facets}}, doc! {}).unwrap();
        let branches = reply.get_array("metaPipeline").unwrap()[1].as_document().unwrap().get_document("$facet").unwrap();
        assert_eq!(branches.keys().collect::<Vec<_>>(), ["count", "genres", "f0", "years"]);
    }

    #[test]
    fn a_sort_becomes_sort_value_keys_when_mongos_supports_it() {
        let query = doc! {"exists": {"path": "a"}, "sort": {"year": -1, "title": 1}};
        let reply = plan(query, doc! {"searchFeatures": {"shardedSort": 1}}).unwrap();
        assert_eq!(reply.get_document("sortSpec").unwrap(), &doc! {"$searchSortValues._0": -1, "$searchSortValues._1": 1});
    }

    #[rstest]
    #[case(
        doc! {"exists": {"path": "a"}, "sort": {"year": -1}},
        doc! {},
        "Sharded sort is not supported for this MongoDB deployment"
    )]
    #[case(
        doc! {"exists": {"path": "a"}},
        doc! {"searchFeatures": {"shardedSort": 2}},
        "\"searchFeatures.shardedSort\" shardedSort must be set to 0 or 1"
    )]
    #[case(doc! {"exists": {"path": "a"}}, doc! {"query": null}, "\"query\" is required")]
    fn rejects(#[case] query: Document, #[case] features: Document, #[case] message: &str) {
        assert_eq!(plan(query, features).unwrap_err().to_string(), message);
    }

    #[test]
    fn a_string_facet_gets_its_own_branch_and_bucket_map() {
        let query = doc! {"facet": {
            "operator": {"exists": {"path": "a"}},
            "facets": {"genres": {"type": "string", "path": "genre"}},
        }};
        let reply = plan(query, doc! {}).unwrap();
        let pipeline = reply.get_array("metaPipeline").unwrap();
        let facet = pipeline[1].as_document().unwrap().get_document("$facet").unwrap();
        assert_eq!(facet.get_array("genres").unwrap().last(), Some(&Bson::Document(doc! {"$limit": 10})));
    }

    /// The pipelines that the reference builds for the aggregations of this scenario.
    #[test]
    fn aggregations_are_merged_with_the_recorded_pipelines() {
        let read = |file: &str| std::fs::read_to_string(format!("{}/../../conformance/{file}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let scenarios: serde_json::Value = serde_norway::from_str(&read("scenarios/07e-query-coverage.yaml")).unwrap();
        let golden: serde_json::Value = serde_json::from_str(&read("goldens/query.agg.plan.metrics-and-nesting.json")).unwrap();
        let mut scenarios = scenarios["scenarios"].as_array().unwrap().iter();
        let scenario = scenarios.find(|scenario| scenario["id"] == "query.agg.plan.metrics-and-nesting").unwrap();
        for (at, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
            let command = Document::try_from(step["client"]["send"].as_object().unwrap().clone()).unwrap();
            let expected = Bson::try_from(golden["steps"][at.to_string()]["reply.metaPipeline"].clone()).unwrap();
            assert_eq!(run(&command).unwrap().get("metaPipeline"), Some(&expected), "step {at}");
        }
    }
}
