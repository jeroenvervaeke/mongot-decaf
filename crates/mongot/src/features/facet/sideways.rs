//! Drill-sideways counts: a facet is counted without the operators that name it in `doesNotAffect`
//! (`GenericDrillSidewaysFacetOperatorBuilder`, `DrillSidewaysInfoBuilder`).

use std::collections::BTreeSet;

use bson::{Bson, Document, doc};

use super::Facets;
use crate::bsonx::{Context, Parsed};
use crate::query::{Operator, parse_operator};

impl Facets {
    /// The operator without the parts that name `facet` in `doesNotAffect`, for drill-sideways
    /// counts (`GenericDrillSidewaysFacetOperatorBuilder`); `None` matches every document.
    pub fn operator_without(&self, facet: &str) -> Parsed<Option<Box<dyn Operator>>> {
        let remaining = without(&self.operator_document, facet, self.compounds_count().then_some(false));
        remaining.map(|operator| parse_operator(&Context::root(), &operator)).transpose()
    }

    /// Whether `doesNotAffect` of a compound counts for the operators in it. It does only when every
    /// operator that names facets, itself or through its compounds, is on the path of the one facet
    /// it names, and is required (`DrillSidewaysInfoBuilder`).
    fn compounds_count(&self) -> bool {
        let mut exclusions = Vec::new();
        let on_path = |(path, names): &(&str, BTreeSet<&str>)| {
            let mut facets = self.facets.iter().filter(|(_, facet)| facet.path == *path);
            facets.all(|(name, _)| names.len() == 1 && names.contains(name.as_str()))
        };
        exclude(&self.operator_document, &BTreeSet::new(), &mut exclusions) && exclusions.iter().all(on_path)
    }

    /// Whether an operator names a facet that it does not affect.
    pub fn drills_sideways(&self) -> bool {
        fn names_facet(value: &Bson) -> bool {
            match value {
                Bson::Document(document) => document.iter().any(|(key, value)| match (key.as_str(), value) {
                    ("doesNotAffect", Bson::Array(names)) => !names.is_empty(),
                    ("doesNotAffect", name) => *name != Bson::Null,
                    _ => names_facet(value),
                }),
                Bson::Array(values) => values.iter().any(names_facet),
                _ => false,
            }
        }
        self.operator_document.values().any(names_facet)
    }
}

/// The facets that an operator names in `doesNotAffect`.
fn named(options: &Document) -> impl Iterator<Item = &str> {
    let names = options.get("doesNotAffect");
    let several = names.and_then(Bson::as_array).into_iter().flatten();
    names.and_then(Bson::as_str).into_iter().chain(several.filter_map(Bson::as_str))
}

const CLAUSES: [&str; 4] = ["filter", "must", "mustNot", "should"];

/// The operators of a clause of a compound, given alone or in an array.
fn operators<'o>(options: &'o Document, clause: &str) -> &'o [Bson] {
    match options.get(clause) {
        Some(Bson::Array(operators)) => operators,
        one => one.map_or(&[], std::slice::from_ref),
    }
}

/// Gathers the operators that name facets, each with its path and with the facets that it and the
/// compounds around it name. `false` when one of them is in a `should` or `mustNot`.
fn exclude<'o>(operator: &'o Document, around: &BTreeSet<&'o str>, found: &mut Vec<(&'o str, BTreeSet<&'o str>)>) -> bool {
    let Some((name, options)) = operator.iter().find_map(|(name, options)| Some((name, options.as_document()?))) else {
        return true;
    };
    let names: BTreeSet<&str> = around.iter().copied().chain(named(options)).collect();
    match name.as_str() {
        "equals" | "in" | "range" => {
            let paths = operators(options, "path").iter().filter_map(Bson::as_str);
            found.extend(paths.filter(|_| !names.is_empty()).map(|path| (path, names.clone())));
            true
        }
        "embeddedDocument" => options.get_document("operator").map_or(true, |inner| exclude(inner, around, found)),
        "compound" => CLAUSES.into_iter().all(|clause| {
            let before = found.len();
            let mut inner = operators(options, clause).iter().filter_map(Bson::as_document);
            inner.all(|operator| exclude(operator, &names, found)) && (matches!(clause, "filter" | "must") || found.len() == before)
        }),
        _ => true,
    }
}

/// The operator without the parts that do not affect `facet`. `in_named` says whether a compound
/// around it names the facet; it is `None` when the names of compounds do not count.
fn without(operator: &Document, facet: &str, in_named: Option<bool>) -> Option<Document> {
    let (name, options) = operator.iter().find_map(|(name, options)| Some((name, options.as_document()?)))?;
    let mut options = options.clone();
    let names_facet = named(&options).any(|name| name == facet);
    match name.as_str() {
        "equals" | "in" | "range" if names_facet || in_named == Some(true) => return None,
        "embeddedDocument" => {
            let inner = without(options.get_document("operator").ok()?, facet, in_named)?;
            options.insert("operator", inner);
        }
        "compound" => {
            let in_named = in_named.map(|around| around || names_facet);
            for clause in CLAUSES {
                let left = operators(&options, clause).iter().filter_map(|operator| without(operator.as_document()?, facet, in_named));
                let left: Vec<Document> = left.collect();
                options.remove(clause);
                let (minimum, count) = (options.get_i32("minimumShouldMatch"), i32::try_from(left.len()));
                if let ("should", Ok(minimum), Ok(count)) = (clause, minimum, count) {
                    options.insert("minimumShouldMatch", minimum.min(count));
                }
                if !left.is_empty() {
                    options.insert(clause, left);
                }
            }
            if options.get("minimumShouldMatch") == Some(&Bson::Int32(0)) {
                options.remove("minimumShouldMatch");
            }
            if !CLAUSES.iter().any(|clause| options.contains_key(*clause)) {
                return None;
            }
        }
        _ => {}
    }
    Some(doc! {name: options})
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("g", Some(doc! {"compound": {"must": [{"exists": {"path": "a"}}]}}))]
    #[case("t", Some(doc! {"compound": {"must": [{"exists": {"path": "a"}}], "should": [{"equals": {"path": "g", "value": 1, "doesNotAffect": "g"}}], "minimumShouldMatch": 1}}))]
    fn drops_the_operators_that_do_not_affect_a_facet(#[case] facet: &str, #[case] expected: Option<Document>) {
        let equals = doc! {"equals": {"path": "g", "value": 1, "doesNotAffect": "g"}};
        let operator = doc! {"compound": {"must": {"exists": {"path": "a"}}, "should": [equals], "minimumShouldMatch": 1}};
        let found = without(&operator, facet, None);
        let sorted = |document: Option<Document>| {
            document.map(|d| {
                d.get_document("compound")
                    .unwrap()
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect::<std::collections::BTreeMap<_, _>>()
            })
        };
        assert_eq!(sorted(found), sorted(expected));
    }

    #[rstest]
    #[case::on_the_path_of_its_facet(doc! {"filter": [{"equals": {"path": "g", "value": 1}}, {"exists": {"path": "a"}}]}, &["exists"])]
    #[case::on_another_path(doc! {"filter": [{"equals": {"path": "x", "value": 1}}, {"equals": {"path": "t", "value": 1}}]}, &["equals", "equals"])]
    #[case::optional(doc! {"should": [{"equals": {"path": "g", "value": 1}}, {"exists": {"path": "a"}}]}, &["equals", "exists"])]
    fn the_names_of_a_compound_count_for_operators_on_the_path_of_the_facet(#[case] clauses: Document, #[case] left: &[&str]) {
        let mut compound = doc! {"doesNotAffect": "g"};
        compound.extend(clauses);
        let facets = doc! {"g": {"type": "string", "path": "g"}, "t": {"type": "string", "path": "t"}};
        let collector = doc! {"operator": {"compound": compound}, "facets": facets};
        let facets = Facets::parse(&Context::root(), &collector).unwrap();
        let found = without(&facets.operator_document, "g", facets.compounds_count().then_some(false)).unwrap();
        let options = found.get_document("compound").unwrap();
        let operators = CLAUSES.iter().flat_map(|clause| operators(options, clause)).map(|operator| operator.as_document().unwrap());
        assert_eq!(operators.flat_map(Document::keys).collect::<Vec<_>>(), left);
    }
}
