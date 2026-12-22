//! The explanations of the leaves of a query: terms, phrases, ranges and distances.

use super::{Boost, Explanation, ScoreDetails, constant, part, similarity};
use crate::engine::{DocId, FieldName, Leaf, Predicate, Query, Similarity, Value, scored_as};
use crate::java;
use crate::query::vector::EXACT;

impl ScoreDetails<'_> {
    pub(super) fn leaf(&self, leaf: &Leaf, query: &Query, doc: DocId, boost: Boost) -> Explanation {
        // The text of a query on distances leaves the path out.
        let path = if let Query::Typed(path, _) = query { path.clone() } else { String::new() };
        let found = |frequencies: bool| {
            let mut matches = self.matches.borrow_mut();
            let find = || if frequencies { query.frequencies(self.engine) } else { query.everywhere(self.engine) };
            let matches = matches.entry((path, leaf.text.clone())).or_insert_with(find);
            matches.binary_search_by_key(&doc, |found| found.0).ok().and_then(|at| matches.get(at)).map(|found| found.1)
        };
        let (base, own) = self.engine.lucene_doc(doc);
        let weigh = |explained: Explanation| {
            let description = format!("weight({} in {own}) [{}], result of:", leaf.text, self.similarity);
            Explanation::hit(explained.value, description, vec![explained])
        };
        match (query, boost.scored()) {
            _ if leaf.class == "MatchNoDocsQuery" => {
                let reason = leaf.text.trim_start_matches("MatchNoDocsQuery(\"").trim_end_matches("\")");
                Explanation::miss(reason, Vec::new())
            }
            (Query::Nearest(_, searched, _), _) => match found(false) {
                Some(score) if leaf.text.starts_with(EXACT) => {
                    Explanation::hit(score, leaf.text.clone(), vec![part(1.0, self.searched(&leaf.text, *searched))])
                }
                Some(score) => part(score * boost.value, format!("within top {searched} docs")),
                None => Explanation::miss("not in top docs", Vec::new()),
            },
            (Query::Graph(..), _) => match found(false) {
                Some(score) => part(score, leaf.text.clone()),
                None => Explanation::miss(leaf.text.clone(), Vec::new()),
            },
            (Query::Terms(field, terms, doc_freq), boost) if matches!(leaf.class, "TermQuery" | "SynonymQuery") => {
                let Some(freq) = self.engine.term_freq(field, terms, doc) else {
                    return Explanation::miss("no matching term", Vec::new());
                };
                let Some(boost) = boost else {
                    let freq = part(1.0, "freq, occurrences of term within document");
                    return weigh(Explanation::hit(0.0, "score(freq=1.0), with freq of:", vec![freq]));
                };
                let known = self.engine.known(field, terms.iter().map(String::as_str)).into_iter().map(|(_, count)| count).max();
                let term = (scored_as(terms), doc_freq.0.or(known).unwrap_or_default());
                let description = match terms.as_slice() {
                    [_] => "freq, occurrences of term within document".to_owned(),
                    _ => format!("termFreq={}", java::number(freq)),
                };
                weigh(self.term(field, &[term], (freq, description), doc, boost))
            }
            (Query::Phrase(field, positions, _), boost) => {
                let Some(freq) = found(true) else {
                    let all = positions.iter().all(|(_, terms)| self.engine.term_freq(field, terms, doc).is_some());
                    return Explanation::miss(if all { "no matching phrase" } else { "no matching terms" }, Vec::new());
                };
                let terms = positions.iter().flat_map(|(_, terms)| terms).map(String::as_str);
                weigh(self.phrase(field, terms, freq, doc, boost))
            }
            (Query::Span(span), boost) => {
                let mut terms = std::collections::BTreeSet::new();
                span.terms(&mut terms);
                let (Some(freq), Some((field, _))) = (found(true), terms.first()) else {
                    return Explanation::miss("no matching term", Vec::new());
                };
                if boost.is_none() {
                    return part(0.0, format!("match {} in {} without score", leaf.text, base + own));
                }
                weigh(self.phrase(field, terms.iter().map(|(_, term)| *term), freq, doc, boost))
            }
            (Query::Typed(path, Predicate::Near(origin, pivot)), Some(boost)) => match found(false) {
                Some(score) => self.near(path, origin, *pivot, score * boost, doc, boost),
                None => Explanation::miss(format!("Document {doc} doesn't have a value for field {path}"), Vec::new()),
            },
            _ => constant(found(false).is_some(), leaf.text.clone(), boost.value, doc),
        }
    }

    /// The query that finds the documents for an exact vector search without a filter, which has
    /// `found` of them.
    fn searched(&self, search: &str, found: usize) -> String {
        let field = search.trim_start_matches(EXACT).trim_start_matches(':').rsplit_once('[').map_or("", |(field, _)| field);
        if u64::try_from(found) == Ok(self.engine.num_docs()) && !self.engine.has_embedded() {
            "*:*".to_owned()
        } else {
            format!("FieldExistsQuery [field={field}]")
        }
    }

    fn phrase<'t>(
        &self,
        field: &FieldName,
        terms: impl Iterator<Item = &'t str>,
        freq: f32,
        doc: DocId,
        boost: Option<f32>,
    ) -> Explanation {
        let description = format!("phraseFreq={}", java::number(freq));
        match boost {
            Some(boost) => self.term(field, &self.engine.known(field, terms), (freq, description), doc, boost),
            None => Explanation::hit(1.0, format!("score(freq={}), with freq of:", java::number(freq)), vec![part(freq, description)]),
        }
    }

    /// `SimScorer.explain` of the similarity of the field, for terms each with the number of
    /// documents it is in.
    fn term(&self, field: &FieldName, terms: &[(&str, usize)], (freq, description): (f32, String), doc: DocId, boost: f32) -> Explanation {
        let Some(statistics) = self.engine.statistics(field) else {
            return Explanation::miss("no matching term", Vec::new());
        };
        let length = self.engine.length(field, doc);
        let freq = (freq, part(freq, description));
        match statistics.similarity {
            Similarity::Bm25 => similarity::bm25(&statistics, terms, freq, length, boost),
            Similarity::Boolean => Explanation::hit(boost, "score(BooleanWeight), computed from:", vec![part(boost, "boost, query boost")]),
            Similarity::StableTfl => similarity::stable_tfl(terms, freq, length, boost),
        }
    }

    /// `LongDistanceFeatureQuery` and `LatLonPointDistanceFeatureQuery`.
    #[expect(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::as_conversions, reason = "Java's long casts")]
    fn near(&self, path: &str, origin: &Value, pivot: f64, score: f32, doc: DocId, boost: f32) -> Explanation {
        let points = [false, true].into_iter().flat_map(|multiple| self.engine.column(path, multiple));
        let own: Vec<_> = points.filter(|(other, _)| *other == doc).map(|(_, value)| value).collect();
        let mut details = vec![part(boost, "weight"), part(pivot, "pivotDistance")];
        if let Value::Point(lat, lon) = origin {
            details.extend([part(*lat, "originLat"), part(*lon, "originLon")]);
            let measured = own.iter().filter_map(|value| Some((value.meters(origin)?, value.as_ref())));
            // The nearest point of the document scores it.
            if let Some((distance, Value::Point(lat, lon))) = measured.min_by(|a, b| a.0.total_cmp(&b.0)) {
                details.extend([part(*lat, "current lat"), part(*lon, "current lon"), part(distance, "distance")]);
            }
            let description = "Distance score, computed as weight * pivotDistance / (pivotDistance + abs(distance)) from:";
            return Explanation::hit(score, description, details);
        }
        let number = |value: &Value| match value {
            Value::Date(value) | Value::Long(value) => Some(*value as f64),
            Value::Double(value) => Some(*value),
            _ => None,
        };
        let current = own.iter().find_map(|value| Some((number(value)?, value.as_ref())));
        // A document of an int64 field is scored by the long query, which got Java's long casts.
        if let (Value::Double(origin), Some((_, Value::Long(_)))) = (origin, current) {
            let truncated = |value: f64| value as i64 as f64;
            details = vec![part(boost, "weight"), part(truncated(pivot), "pivotDistance"), part(truncated(*origin), "origin")];
        } else {
            details.extend(number(origin).map(|origin| part(origin, "origin")));
        }
        details.extend(current.map(|(value, _)| part(value, "current value")));
        let description = "Distance score, computed as weight * pivotDistance / (pivotDistance + abs(value - origin)) from:";
        Explanation::hit(score, description, details)
    }
}
