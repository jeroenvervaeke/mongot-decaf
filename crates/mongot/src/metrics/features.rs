//! The counts of the features that queries use (`QueryMetricsRecorder`): every feature that a
//! query uses adds one to `index.stats.query.feature` with its name, once per query. The names
//! come from the query as the client wrote it.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, LazyLock};

use bson::{Bson, Document};
use heck::ToLowerCamelCase;

use super::{Counter, counter};

const NAME: &str = "index.stats.query.feature";
#[rustfmt::skip]
const OPERATORS: [&str; 35] = [
    "allDocuments", "autocomplete", "compound", "embeddedDocument", "equals", "exists", "geoShape", "geoWithin",
    "hasAncestor", "hasRoot", "in", "knnBeta", "moreLikeThis", "near", "phrase", "queryString", "range", "regex",
    "search", "searchPhrase", "searchPhrasePrefix", "spanContains", "spanFirst", "spanNear", "spanOr", "spanSubtract",
    "spanTerm", "term", "termFuzzy", "termPrefix", "termRegex", "termWildcard", "text", "vectorSearch", "wildcard",
];
#[rustfmt::skip]
const OTHERS: [&str; 58] = [
    "valueBoost", "pathBoost", "constant", "dismax", "function", "embedded", "facet", "aggregation", "any", "all",
    "sort_noData_lowest", "sort_noData_highest", "exact", "approximate", "autoEmbedding",
    "vectorSearch_operator_lowerBound", "vectorSearch_operator_upperBound", "vectorSearch_operator_closedRange",
    "vectorSearch_operator_exists", "vectorSearch_operator_eq", "vectorSearch_operator_ne", "vectorSearch_operator_in",
    "vectorSearch_operator_nin", "vectorSearch_operator_not", "vectorSearch_queryVector_array",
    "vectorSearch_queryVector_binDataFloat32", "vectorSearch_queryVector_binDataFloat16",
    "vectorSearch_queryVector_binDataInt8", "vectorSearch_queryVector_binDataBit", "synonyms", "textSynonyms",
    "phraseSynonyms", "textSynonymsWithoutMatchCriteria", "fuzzy", "wildcardPaths", "highlighting",
    "highlightWithAutocomplete", "concurrent", "returnStoredSource", "scoreDetails", "sequenceToken", "sort",
    "tracking", "returnScope", "embeddedScopedFacet", "embeddedScopedSort", "explain", "requireSequenceTokens",
    "vectorSearch_filter", "query_collector_facet_drill_sideways_optimizable",
    "query_collector_facet_drill_sideways_generic", "aggregation_group_string", "aggregation_group_number",
    "aggregation_group_date", "aggregation_metric_count", "aggregation_metric_sum", "aggregation_metric_avg",
    "aggregation_metric_min",
];
const MORE_AGGREGATIONS: [&str; 3] = ["aggregation_metric_max", "aggregation_metric_first", "aggregation_metric_last"];

/// The counter of every feature, which the reference shows from the start. A query finds its
/// counters here, without the lock of the registry.
static FEATURES: LazyLock<HashMap<String, Arc<Counter>>> = LazyLock::new(|| {
    let filtered = OPERATORS.iter().flat_map(|operator| [format!("knn_beta_filter_{operator}"), format!("vectorSearch_filter_{operator}")]);
    let names = OPERATORS.iter().chain(&OTHERS).chain(&MORE_AGGREGATIONS).map(|name| (*name).to_owned()).chain(filtered);
    names.map(|name| (name.clone(), counter(NAME, &[("name", &name)]))).collect()
});

/// Shows every feature from the start.
pub fn register() {
    LazyLock::force(&FEATURES);
}

/// The features of one query, which are counted once it succeeded, as in the reference.
pub struct Features(BTreeSet<String>);

impl Features {
    /// The features of a `search` query. `requires_tokens` tells that the cursor asks for
    /// sequence tokens.
    pub fn of_search(query: &Document, is_explain: bool, requires_tokens: bool) -> Self {
        let mut names = search_features(query);
        names.extend(is_explain.then_some("explain".to_owned()));
        names.extend(requires_tokens.then_some("requireSequenceTokens".to_owned()));
        Self(names)
    }

    /// The features of a `vectorSearch` command, which runs concurrently unless it says not to.
    pub fn of_vector_search(body: &Document, is_explain: bool) -> Self {
        let mut names = BTreeSet::new();
        criteria(body, &mut names);
        names.extend((body.get_bool("concurrent").ok() != Some(false)).then_some("concurrent".to_owned()));
        names.extend(is_explain.then_some("explain".to_owned()));
        Self(names)
    }

    pub fn count(self) {
        for name in &self.0 {
            FEATURES.get(name).map_or_else(|| counter(NAME, &[("name", name)]), Arc::clone).inc();
        }
    }
}

/// Whether a key of a query names an operator.
fn is_operator(key: &str) -> bool {
    key == "span" || OPERATORS.contains(&key)
}

fn search_features(query: &Document) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    if let Ok(facet) = query.get_document("facet") {
        names.insert("facet".to_owned());
        operator_in(facet.get_document("operator").ok(), &mut names);
        let facets = facet.get_document("facets").into_iter().flat_map(Document::values);
        if facets.filter_map(Bson::as_document).any(|facet| facet.contains_key("embeddedDocument")) {
            names.insert("embeddedScopedFacet".to_owned());
        }
    } else {
        operator_in(Some(query), &mut names);
    }
    for (key, name) in [("concurrent", "concurrent"), ("returnStoredSource", "returnStoredSource"), ("scoreDetails", "scoreDetails")] {
        flag(query, key, name, &mut names);
    }
    if query.contains_key("searchAfter") || query.contains_key("searchBefore") {
        names.insert("sequenceToken".to_owned());
    }
    if let Ok(sort) = query.get_document("sort") {
        sort_features(sort, &mut names);
    }
    for (key, name) in [("tracking", "tracking"), ("returnScope", "returnScope")] {
        if query.contains_key(key) {
            names.insert(name.to_owned());
        }
    }
    if let Ok(highlight) = query.get_document("highlight") {
        names.insert("highlighting".to_owned());
        wildcard_paths(highlight.get("path"), &mut names);
        if names.contains("autocomplete") {
            names.insert("highlightWithAutocomplete".to_owned());
        }
    }
    names
}

/// The features of the operator of a query or a facet, which is the one key that names an operator.
fn operator_in(query: Option<&Document>, names: &mut BTreeSet<String>) {
    if let Some((key, body)) = query.and_then(find_operator) {
        operator(key, body, names);
    }
}

fn operator(key: &str, body: &Document, names: &mut BTreeSet<String>) {
    names.insert(operator_type(key, body));
    names.insert(score_type(body.get_document("score").ok()).to_owned());
    match key {
        "compound" => children(body).for_each(|(key, child)| operator(key, child, names)),
        "autocomplete" | "term" if body.contains_key("fuzzy") => {
            names.insert("fuzzy".to_owned());
        }
        "text" => text_features(body, names),
        "phrase" => {
            if body.contains_key("synonyms") {
                names.extend(["phraseSynonyms".to_owned(), "synonyms".to_owned()]);
            }
            wildcard_paths(body.get("path"), names);
        }
        "wildcard" | "regex" => wildcard_paths(body.get("path"), names),
        "vectorSearch" => criteria(body, names),
        "knnBeta" => {
            let filter = body.get_document("filter").ok();
            names.extend(leaves(filter).map(|(key, body)| format!("knn_beta_filter_{}", operator_type(key, body))));
        }
        _ => {}
    }
}

/// The name of the operator type, which for some operators depends on their options.
fn operator_type(key: &str, body: &Document) -> String {
    let is_set = |option: &str| body.get_bool(option).unwrap_or(false);
    let name = match key {
        "term" if body.contains_key("fuzzy") => "termFuzzy",
        "term" if is_set("prefix") => "termPrefix",
        "term" if is_set("regex") => "termRegex",
        "term" if is_set("wildcard") => "termWildcard",
        "search" => match body.get_document("phrase") {
            Ok(phrase) if phrase.get_bool("prefix").unwrap_or(false) => "searchPhrasePrefix",
            Ok(_) => "searchPhrase",
            Err(_) => "search",
        },
        "span" => {
            return body
                .keys()
                .find(|key| *key != "score")
                .map_or_else(|| "span".to_owned(), |kind| format!("span_{kind}").to_lower_camel_case());
        }
        other => other,
    };
    name.to_owned()
}

fn score_type(score: Option<&Document>) -> &'static str {
    let Some(score) = score else { return "valueBoost" };
    match score.keys().next().map(String::as_str) {
        Some("boost") if score.get_document("boost").is_ok_and(|boost| boost.contains_key("path")) => "pathBoost",
        Some("constant") => "constant",
        Some("function") => "function",
        Some("embedded") => "embedded",
        Some("dismax") => "dismax",
        _ => "valueBoost",
    }
}

fn text_features(body: &Document, names: &mut BTreeSet<String>) {
    let has_synonyms = body.contains_key("synonyms");
    let criteria = match body.get_str("matchCriteria") {
        Ok(criteria) => Some(criteria),
        Err(_) => has_synonyms.then_some("textSynonymsWithoutMatchCriteria"),
    };
    names.extend(criteria.map(str::to_owned));
    if body.contains_key("fuzzy") {
        names.insert("fuzzy".to_owned());
    }
    if has_synonyms {
        names.extend(["textSynonyms".to_owned(), "synonyms".to_owned()]);
    }
    wildcard_paths(body.get("path"), names);
}

/// What `$vectorSearch` and the `vectorSearch` operator count of their criteria.
fn criteria(body: &Document, names: &mut BTreeSet<String>) {
    let kind = match (body.contains_key("query"), body.get_bool("exact").unwrap_or(false)) {
        (true, _) => "autoEmbedding",
        (false, true) => "exact",
        (false, false) => "approximate",
    };
    names.insert(kind.to_owned());
    let encoding = match body.get("queryVector") {
        Some(Bson::Array(_)) => Some("array"),
        Some(Bson::Binary(binary)) => match binary.bytes.first() {
            Some(0x27) => Some("binDataFloat32"),
            Some(0x25) => Some("binDataFloat16"),
            Some(0x03) => Some("binDataInt8"),
            Some(0x10) => Some("binDataBit"),
            _ => None,
        },
        _ => None,
    };
    names.extend(encoding.map(|encoding| format!("vectorSearch_queryVector_{encoding}")));
    let Ok(filter) = body.get_document("filter") else { return };
    names.insert("vectorSearch_filter".to_owned());
    match find_operator(filter) {
        // A filter of `$search.vectorSearch` can be an operator.
        Some(_) => names.extend(leaves(Some(filter)).map(|(key, body)| format!("vectorSearch_filter_{}", operator_type(key, body)))),
        None => clause(filter, names),
    }
}

/// The categories of the comparisons in an MQL filter. A lower and an upper bound of one path
/// become one range, as the reference's optimizer merges them first.
fn clause(filter: &Document, names: &mut BTreeSet<String>) {
    for (key, value) in filter {
        match (key.as_str(), value) {
            ("$and" | "$or" | "$nor", Bson::Array(clauses)) => clauses.iter().filter_map(Bson::as_document).for_each(|c| clause(c, names)),
            (_, Bson::Document(comparisons)) if comparisons.keys().all(|key| key.starts_with('$')) => comparison(comparisons, names),
            _ => {
                names.insert("vectorSearch_operator_eq".to_owned());
            }
        }
    }
}

fn comparison(comparisons: &Document, names: &mut BTreeSet<String>) {
    names.extend(categories(comparisons).into_iter().map(|name| format!("vectorSearch_operator_{name}")));
}

/// The categories of the comparisons of one path.
fn categories(comparisons: &Document) -> Vec<&'static str> {
    let has = |operators: [&str; 2]| operators.iter().any(|operator| comparisons.contains_key(*operator));
    let range = match (has(["$gt", "$gte"]), has(["$lt", "$lte"])) {
        (true, true) => Some("closedRange"),
        (true, false) => Some("lowerBound"),
        (false, true) => Some("upperBound"),
        (false, false) => None,
    };
    let others = comparisons.iter().flat_map(|(key, value)| match (key.as_str(), value) {
        ("$eq", _) => vec!["eq"],
        ("$ne", _) => vec!["ne"],
        ("$in", _) => vec!["in"],
        ("$nin", _) => vec!["nin"],
        ("$exists", _) => vec!["exists"],
        ("$not", Bson::Document(negated)) => [categories(negated), vec!["not"]].concat(),
        ("$not", _) => vec!["not"],
        _ => Vec::new(),
    });
    range.into_iter().chain(others).collect()
}

/// The operators of a filter, with those of compound operators in their place.
fn leaves(filter: Option<&Document>) -> Box<dyn Iterator<Item = (&str, &Document)> + '_> {
    match filter.and_then(find_operator) {
        Some(("compound", body)) => Box::new(children(body).flat_map(|(key, child)| leaves_of(key, child))),
        Some(found) => Box::new(std::iter::once(found)),
        None => Box::new(std::iter::empty()),
    }
}

fn leaves_of<'a>(key: &'a str, body: &'a Document) -> Box<dyn Iterator<Item = (&'a str, &'a Document)> + 'a> {
    if key == "compound" {
        Box::new(children(body).flat_map(|(key, child)| leaves_of(key, child)))
    } else {
        Box::new(std::iter::once((key, body)))
    }
}

/// The one key of a document that names an operator, with the operator's body.
fn find_operator(document: &Document) -> Option<(&str, &Document)> {
    let (key, body) = document.iter().find(|(key, _)| is_operator(key))?;
    Some((key.as_str(), body.as_document()?))
}

/// The operators in the clauses of a compound operator.
fn children(compound: &Document) -> impl Iterator<Item = (&str, &Document)> {
    let clauses = ["must", "mustNot", "should", "filter"].into_iter().filter_map(|clause| compound.get(clause));
    let operators = clauses.flat_map(|clause| match clause {
        Bson::Array(operators) => operators.iter().filter_map(Bson::as_document).collect::<Vec<_>>(),
        Bson::Document(operator) => vec![operator],
        _ => Vec::new(),
    });
    operators.filter_map(find_operator)
}

fn sort_features(sort: &Document, names: &mut BTreeSet<String>) {
    names.insert("sort".to_owned());
    for value in sort.values() {
        let position = match value {
            Bson::Document(options) if options.contains_key("$meta") => continue,
            Bson::Document(options) => {
                if options.contains_key("embeddedDocument") {
                    names.insert("embeddedScopedSort".to_owned());
                }
                options.get_str("noData").unwrap_or("lowest")
            }
            _ => "lowest",
        };
        names.insert(format!("sort_noData_{position}"));
    }
}

fn wildcard_paths(path: Option<&Bson>, names: &mut BTreeSet<String>) {
    let is_wildcard = |path: &Bson| path.as_document().is_some_and(|path| path.contains_key("wildcard"));
    let any = match path {
        Some(Bson::Array(paths)) => paths.iter().any(is_wildcard),
        Some(path) => is_wildcard(path),
        None => false,
    };
    if any {
        names.insert("wildcardPaths".to_owned());
    }
}

fn flag(query: &Document, key: &str, name: &str, names: &mut BTreeSet<String>) {
    if query.get_bool(key).unwrap_or(false) {
        names.insert(name.to_owned());
    }
}

#[cfg(test)]
mod tests;
