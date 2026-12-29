//! The pipeline that mongos runs to merge the aggregation rows of the shards
//! (`ShardMergePipelineBuilder`, `ShardMergeAliasPlan`).

use bson::{Bson, Document, doc};

use super::facet::{Facet, Kind, Metric, Operation};

const RANK: &str = "__boundarySortRank";

/// The short names that facets and the parts of metrics have in rows and in the pipeline.
pub struct Aliases {
    facets: Vec<String>,
    metrics: Vec<String>,
}

impl Aliases {
    pub fn of(facets: &[(String, Facet)], sorted: bool) -> Self {
        let mut aliases = Self { facets: Vec::new(), metrics: Vec::new() };
        let add = |names: &mut Vec<String>, name: String| {
            if !names.contains(&name) {
                names.push(name);
            }
        };
        for (name, facet) in facets {
            add(&mut aliases.facets, name.clone());
            facet.levels().filter_map(Facet::nested).for_each(|(name, _)| add(&mut aliases.facets, name.clone()));
            for (name, metric) in facet.metrics() {
                metric.parts(sorted).for_each(|part| add(&mut aliases.metrics, format!("{part}_{name}")));
            }
        }
        aliases
    }

    pub fn facet(&self, name: &str) -> String {
        format!("f{}", position(&self.facets, name))
    }

    pub fn metric(&self, part: &str) -> String {
        format!("m{}", position(&self.metrics, part))
    }
}

/// The names come from the facets that the aliases were made of, so each one is there.
fn position(names: &[String], name: &str) -> usize {
    names.iter().take_while(|other| *other != name).count()
}

impl Metric {
    pub fn name(&self) -> &'static str {
        match self.operation {
            Operation::Avg => "avg",
            Operation::Count => "count",
            Operation::First => "first",
            Operation::Last => "last",
            Operation::Max => "max",
            Operation::Min => "min",
            Operation::Sum => "sum",
        }
    }

    /// The fields of a metric in a row, and in the merged row (`ShardMergeWireFields`).
    fn parts(&self, sorted: bool) -> impl Iterator<Item = String> {
        let (name, parts): (_, &[&str]) = match self.operation {
            Operation::Avg => ("avg", &["_sum", "_count"]),
            _ if !self.operation.reads_order() => (self.name(), &[""]),
            _ if sorted => (self.name(), &["_value", "_has", "_key", ""]),
            _ => (self.name(), &["_value", "_has", ""]),
        };
        parts.iter().map(move |part| format!("{name}{part}"))
    }
}

/// `directions` are those of the keys of the query's sort.
pub fn pipeline(facets: &[(String, Facet)], count_kind: &str, directions: &[i32]) -> Result<Vec<Document>, String> {
    let nested = facets.iter().flat_map(|(_, facet)| facet.levels()).filter_map(Facet::nested);
    if nested.into_iter().any(|(name, _)| name == "count") {
        return Err("Failed to build aggregation merge pipeline: Nested group name 'count' is reserved for internal use".to_owned());
    }
    let aliases = Aliases::of(facets, !directions.is_empty());
    let root = |name: &str| get_field(doc! {"$literal": name}, "$$ROOT");
    let mut group = doc! {"_id": {"group_name": root("$meta/group_name"), "keys": root("$meta/keys")}, "count_value": {"$sum": "$count"}};
    let (mut branches, mut buckets) = (Document::new(), Document::new());
    for (name, facet) in facets {
        let branch = Branch { facet, aliases: &aliases };
        group.extend(branch.accumulators(directions));
        let alias = aliases.facet(name);
        let group_name = get_field("group_name", "$_id");
        let mut stages = vec![doc! {"$match": {"$expr": {"$eq": [group_name, &alias]}}}];
        stages.extend(branch.stages());
        buckets.insert(name, doc! {"buckets": format!("${alias}")});
        branches.insert(alias, stages);
    }
    let no_group = doc! {"$ifNull": [get_field("group_name", "$_id"), null]};
    branches.insert("count", vec![doc! {"$match": {"$expr": {"$eq": [no_group, null]}}}]);
    let merged = doc! {"count": {count_kind: {"$first": "$count.count_value"}}, "facet": buckets};
    Ok(vec![doc! {"$group": group}, doc! {"$facet": branches}, doc! {"$replaceWith": merged}])
}

fn get_field(field: impl Into<Bson>, input: impl Into<Bson>) -> Document {
    doc! {"$getField": {"field": field.into(), "input": input.into()}}
}

fn key_of_id(level: usize) -> Document {
    get_field(format!("k{level}"), get_field("keys", "$_id"))
}

/// 1 for the default bucket, which comes after the ranges, and 0 for a range.
fn rank(key: String, default: &str) -> Document {
    doc! {"$cond": [{"$eq": [key, default]}, 1, 0]}
}

/// The stages that merge the rows of one facet.
struct Branch<'a> {
    facet: &'a Facet,
    aliases: &'a Aliases,
}

impl Branch<'_> {
    fn alias(&self, part: &str, name: &str) -> String {
        self.aliases.metric(&format!("{part}_{name}"))
    }

    /// How the parts of every metric are merged over the shards, by the name of the result.
    fn accumulators(&self, directions: &[i32]) -> Vec<(String, Bson)> {
        let merge = |(name, metric): &(String, Metric)| {
            let own = metric.name();
            let simple = |operator: &str, part: &str| {
                let alias = self.alias(part, name);
                let value = format!("${alias}");
                (alias, doc! {operator: value}.into())
            };
            match metric.operation {
                Operation::Count | Operation::Sum => vec![simple("$sum", own)],
                Operation::Avg => vec![simple("$sum", "avg_sum"), simple("$sum", "avg_count")],
                Operation::Min => vec![simple("$min", own)],
                Operation::Max => vec![simple("$max", own)],
                Operation::First | Operation::Last => {
                    let part = |part: &str| self.alias(&format!("{own}_{part}"), name);
                    let (operator, found) = if metric.operation == Operation::First { ("$top", -1) } else { ("$bottom", 1) };
                    let mut order = doc! {part("has"): found};
                    order.extend((0..).zip(directions).map(|(at, direction)| (format!("{}._{at}", part("key")), Bson::from(*direction))));
                    let value = format!("${}", part("value"));
                    let merged = doc! {operator: {"output": {"$ifNull": [value, null]}, "sortBy": order}};
                    vec![(self.alias(own, name), merged.into())]
                }
            }
        };
        self.facet.metrics().iter().flat_map(merge).collect()
    }

    /// The metrics of a bucket, read from the merged row at `row` (`$` or `$$row.`).
    fn metrics(&self, row: &str) -> Document {
        let metric = |(name, metric): &(String, Metric)| {
            let part = |part: &str| format!("{row}{}", self.alias(part, name));
            let value: Bson = match metric.operation {
                Operation::Avg => {
                    let (sum, count) = (part("avg_sum"), part("avg_count"));
                    doc! {"$cond": {"if": {"$eq": [&count, 0]}, "then": null, "else": {"$divide": [sum, count]}}}.into()
                }
                Operation::Min | Operation::Max => {
                    let value = part(metric.name());
                    doc! {"$cond": {"if": {"$eq": [{"$type": &value}, "minKey"]}, "then": null, "else": &value}}.into()
                }
                _ => part(metric.name()).into(),
            };
            (name.clone(), value)
        };
        self.facet.metrics().iter().map(metric).collect()
    }

    fn stages(&self) -> Vec<Document> {
        let last = self.facet.levels().count().saturating_sub(1);
        let Some((name, _)) = self.facet.nested() else {
            let mut stages = sort_stages(self.facet, "_id.keys.k0");
            let mut project = doc! {"_id": key_of_id(0)};
            project.extend(self.metrics("$"));
            stages.push(doc! {"$project": project});
            return stages;
        };
        let mut stages: Vec<Document> = (0..last).map(|stage| self.group_stage(stage, last)).collect();
        stages.extend(sort_stages(self.facet, "_id"));
        let buckets = self.nested_buckets(1, "$_rows".into(), "row");
        stages.push(doc! {"$project": {"_id": "$_id", "count": {"total": "$count_value"}, name: {"buckets": buckets}}});
        stages
    }

    /// Folds the innermost keys of the rows into arrays: one key per stage.
    fn group_stage(&self, stage: usize, last: usize) -> Document {
        // The keys that still tell the rows apart after this stage.
        let kept = last - stage;
        let key = |level: usize| -> Bson { if stage == 0 { key_of_id(level).into() } else { format!("$_id.k{level}").into() } };
        let id = match kept {
            1 => key(0),
            _ => (0..kept).map(|level| (format!("k{level}"), key(level))).collect::<Document>().into(),
        };
        let mut row = doc! {format!("k{kept}"): key(kept), "count_value": "$count_value"};
        if stage == 0 {
            row.extend(self.accumulators(&[]).into_iter().map(|(alias, _)| {
                let value = format!("${alias}");
                (alias, value.into())
            }));
        } else {
            row.insert("_leaf_rows", "$_rows");
        }
        doc! {"$group": {"_id": id, "count_value": {"$sum": "$count_value"}, "_rows": {"$push": row}}}
    }

    /// The buckets at a nesting level, from the array of rows `input`.
    fn nested_buckets(&self, level: usize, input: Bson, row: &str) -> Document {
        let Some(facet) = self.facet.levels().nth(level) else {
            return Document::new();
        };
        let key = format!("k{level}");
        let mut bucket = doc! {"_id": format!("$${row}.{key}")};
        match facet.nested() {
            Some((name, _)) => {
                let buckets = self.nested_buckets(level + 1, format!("$${row}._leaf_rows").into(), "leaf");
                bucket.insert("count", doc! {"total": format!("$${row}.count_value")});
                bucket.insert(name, doc! {"buckets": buckets});
            }
            None => bucket.extend(self.metrics(&format!("$${row}."))),
        }
        doc! {"$map": {"input": sorted_rows(facet, input, &key), "as": row, "in": bucket}}
    }
}

/// Sorts the buckets of an outermost facet, and cuts a string facet to its size.
fn sort_stages(facet: &Facet, key: &str) -> Vec<Document> {
    match (facet.kind, &facet.default) {
        (Kind::String, _) => vec![doc! {"$sort": {"count_value": -1, key: 1}}, doc! {"$limit": size(facet)}],
        (_, None) => vec![doc! {"$sort": {key: 1}}],
        (_, Some(default)) => {
            vec![doc! {"$addFields": {RANK: rank(format!("${key}"), default)}}, doc! {"$sort": {RANK: 1, key: 1}}, doc! {"$unset": RANK}]
        }
    }
}

/// [`sort_stages`] for rows in an array.
fn sorted_rows(facet: &Facet, input: Bson, key: &str) -> Document {
    match (facet.kind, &facet.default) {
        (Kind::String, _) => doc! {"$slice": [{"$sortArray": {"input": input, "sortBy": {"count_value": -1, key: 1}}}, size(facet)]},
        (_, None) => doc! {"$sortArray": {"input": input, "sortBy": {key: 1}}},
        (_, Some(default)) => {
            let ranked = doc! {"$mergeObjects": ["$$row", {RANK: rank(format!("$$row.{key}"), default)}]};
            let ranked = doc! {"$map": {"input": input, "as": "row", "in": ranked}};
            let sorted = doc! {"$sortArray": {"input": ranked, "sortBy": {RANK: 1, key: 1}}};
            let fields = doc! {"$filter": {"input": {"$objectToArray": "$$row"}, "as": "entry", "cond": {"$ne": ["$$entry.k", RANK]}}};
            doc! {"$map": {"input": sorted, "as": "row", "in": {"$arrayToObject": fields}}}
        }
    }
}

fn size(facet: &Facet) -> i32 {
    i32::try_from(facet.num_buckets).unwrap_or(i32::MAX)
}
