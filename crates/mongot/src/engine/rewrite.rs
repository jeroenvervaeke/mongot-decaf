//! Lucene's `Query.rewrite`: the rules of every query class, in the order Lucene applies them.
//! What they leave decides how scores are summed, and explain and score details show it.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};

use bson::Document;

use super::{Label, Leaf, MultiTerm, Occur, OrElse, Query, Wrapper};

type Clauses = Vec<(Occur, Query)>;

/// What one pass over a query gives: another query, or the same one as an error.
type Step = Result<Query, Query>;

impl Query {
    /// `IndexSearcher.rewrite`: rewrites until nothing changes.
    pub fn rewrite(mut self) -> Self {
        loop {
            self = match self.step() {
                Ok(next) => next,
                Err(same) => return same,
            };
        }
    }

    fn step(self) -> Step {
        match self {
            Self::Labeled(Label::Leaf(leaf), query) => match *leaf {
                Leaf { rewritten: Some(rewritten), .. } => Ok(rewritten),
                leaf => Err(Self::Labeled(Label::Leaf(Box::new(leaf)), query)),
            },
            // Lucene has no query for the clause of a `compound`, so this is not a step of its own.
            Self::Labeled(Label::Clause(_), query) => Ok(parts(query.step()).0),
            // Multi-term queries stay as they are; a `FuzzyQuery` becomes its terms.
            Self::Labeled(Label::Automaton | Label::Equals | Label::Pattern(MultiTerm::Fuzzy(..), ..), query) => Ok(*query),
            Self::Labeled(Label::Pattern(..) | Label::Wrapper(Wrapper::Blended), _) => Err(self),
            Self::Labeled(Label::Wrapper(wrapper), query) => inside(*query, |query| Self::Labeled(Label::Wrapper(wrapper), query)),
            Self::Labeled(Label::OrElse(kind, other), query) => {
                let ((query, changed), (other, other_changed)) = (parts(query.step()), parts(other.step()));
                match (query, other) {
                    (all, _) | (_, all) if all.is_all_docs() => Ok(all),
                    (none, _) | (_, none) if none.is_no_docs() => Ok(none),
                    (_, other) if kind == OrElse::IndexSort && matches!(other, Self::Labeled(Label::Leaf(_), _)) => Ok(other),
                    (query, other) => step(query.labeled(Label::OrElse(kind, Box::new(other))), changed || other_changed),
                }
            }
            Self::Constant(query) => {
                let (query, changed) = parts(query.step());
                let (query, changed) = match query.into_clauses() {
                    Ok((minimum, clauses)) => {
                        let (query, simplified) = unscored(minimum, clauses);
                        (query, changed || simplified)
                    }
                    Err(Self::Boost(query, _) | Self::Constant(query)) => (*query, true),
                    Err(other) => (other, changed),
                };
                if query.is_no_docs() { Ok(query) } else { step(Self::Constant(Box::new(query)), changed) }
            }
            Self::Boost(query, boost) => match parts(query.step()) {
                (query, _) if boost == 1.0 || query.is_no_docs() => Ok(query),
                (Self::Boost(query, inner), _) => Ok(query.boosted(boost * inner)),
                (query, changed) if boost == 0.0 => {
                    let changed = changed || !matches!(query, Self::Constant(_));
                    step(query.constant().boosted(0.0), changed)
                }
                (query, changed) => step(query.boosted(boost), changed),
            },
            Self::Function(query, expression) => inside(*query, |query| Self::Function(query, expression)),
            Self::Embedded(path, query, aggregate) => inside(*query, |query| Self::Embedded(path, query, aggregate)),
            Self::Descendants(path, query) => inside(*query, |query| Self::Descendants(path, query)),
            Self::DisMax(mut queries, tie_breaker) => match queries.pop() {
                None => Ok(Self::no_docs("empty DisjunctionMaxQuery")),
                Some(only) if queries.is_empty() => Ok(only),
                last => {
                    queries.extend(last);
                    if tie_breaker == 1.0 {
                        return Ok(Self::compose(queries, Occur::Should));
                    }
                    let (queries, changed): (Vec<Self>, Vec<bool>) = queries.into_iter().map(|query| parts(query.step())).unzip();
                    step(Self::DisMax(queries, tie_breaker), changed.contains(&true))
                }
            },
            Self::Boolean(clauses) => boolean(0, clauses),
            Self::AtLeast(minimum, clauses) => boolean(minimum, clauses),
            // A phrase of one position is a disjunction of its terms.
            Self::Phrase(field, positions, _) if positions.len() == 1 => {
                let terms = positions.iter().flat_map(|(_, terms)| terms);
                Ok(Self::compose(terms.map(|term| Self::term(&field, term)).collect(), Occur::Should))
            }
            leaf => Err(leaf),
        }
    }

    pub fn no_docs(reason: &str) -> Self {
        Self::NONE.leaf("MatchNoDocsQuery", Some(Document::new()), format!("MatchNoDocsQuery(\"{reason}\")"))
    }

    fn is_no_docs(&self) -> bool {
        self.is("MatchNoDocsQuery") || matches!(self, Self::Boolean(clauses) if clauses.is_empty())
    }

    fn is_all_docs(&self) -> bool {
        matches!(self, Self::MatchAll)
    }
}

fn step(query: Query, changed: bool) -> Step {
    if changed { Ok(query) } else { Err(query) }
}

/// The query of a step, and whether it changed.
fn parts(step: Step) -> (Query, bool) {
    match step {
        Ok(query) => (query, true),
        Err(query) => (query, false),
    }
}

fn inside(query: Query, around: impl FnOnce(Box<Query>) -> Query) -> Step {
    let (query, changed) = parts(query.step());
    step(around(Box::new(query)), changed)
}

/// `BooleanQuery.rewriteNoScoring`, and whether it changed anything.
fn unscored(minimum: u32, clauses: Clauses) -> (Query, bool) {
    let keep_optional = minimum > 0 || count(&clauses, Occur::Must) + count(&clauses, Occur::Filter) == 0;
    let (mut kept, mut changed) = (Vec::with_capacity(clauses.len()), false);
    for (occur, query) in clauses {
        if occur == Occur::Should && !keep_optional {
            changed = true;
            continue;
        }
        let (query, boosted) = if let Query::Boost(query, _) = query { (*query, true) } else { (query, false) };
        let (query, constant) = if let Query::Constant(query) = query { (*query, true) } else { (query, false) };
        let (query, simplified) = match query.into_clauses() {
            Ok((minimum, clauses)) => unscored(minimum, clauses),
            Err(query) => (query, false),
        };
        changed |= boosted || constant || simplified || occur == Occur::Must;
        kept.push((if occur == Occur::Must { Occur::Filter } else { occur }, query));
    }
    (Query::at_least(minimum, kept), changed)
}

/// `BooleanQuery.rewrite`: the first rule that changes the query.
fn boolean(minimum: u32, mut clauses: Clauses) -> Step {
    if clauses.is_empty() {
        return Ok(Query::no_docs("empty BooleanQuery"));
    }
    if count(&clauses, Occur::MustNot) == clauses.len() {
        return Ok(Query::no_docs("pure negative BooleanQuery"));
    }
    match clauses.pop() {
        Some((Occur::Should, query)) if clauses.is_empty() && minimum <= 1 => return Ok(query),
        Some((Occur::Must, query)) if clauses.is_empty() && minimum == 0 => return Ok(query),
        Some((Occur::Filter, query)) if clauses.is_empty() && minimum == 0 => {
            return Ok(Query::Constant(Box::new(query)).boosted(0.0));
        }
        last => clauses.extend(last),
    }
    let (mut rewritten, mut changed) = (Vec::with_capacity(clauses.len()), false);
    for (occur, query) in clauses {
        let (query, is_new) = match occur {
            Occur::Filter | Occur::MustNot => match parts(Query::Constant(Box::new(query)).step()) {
                (Query::Constant(query), is_new) => (*query, is_new),
                other => other,
            },
            Occur::Must | Occur::Should => parts(query.step()),
        };
        match (query.is_no_docs(), occur) {
            (true, Occur::Must | Occur::Filter) => return Ok(query),
            (true, _) => changed = true,
            (false, _) => {
                changed |= is_new;
                rewritten.push((occur, query));
            }
        }
    }
    if changed { Ok(Query::at_least(minimum, rewritten)) } else { simplify(minimum, rewritten) }
}

/// The rules of `BooleanQuery.rewrite` on clauses that do not change by themselves.
fn simplify(minimum: u32, clauses: Clauses) -> Step {
    let numbers = numbered(clauses.iter().map(|(_, query)| query));
    let mut present = HashSet::new();
    let repeated = clauses.iter().zip(&numbers).map(|((occur, _), number)| {
        let is_new = present.insert((*occur, *number));
        !is_new && matches!(occur, Occur::Filter | Occur::MustNot)
    });
    let repeated: Vec<bool> = repeated.collect();
    if repeated.contains(&true) {
        let mut kept: Clauses = clauses.into_iter().zip(repeated).filter(|(_, repeated)| !repeated).map(|(clause, _)| clause).collect();
        kept.sort_by_key(|(occur, _)| [Occur::Must, Occur::Filter, Occur::Should, Occur::MustNot].iter().position(|own| own == occur));
        return Ok(Query::at_least(minimum, kept));
    }
    let has = |occur: Occur, number: usize| present.contains(&(occur, number));
    let mut excluded = clauses.iter().zip(&numbers).filter(|((occur, _), _)| *occur == Occur::MustNot);
    if excluded.clone().any(|(_, number)| has(Occur::Must, *number) || has(Occur::Filter, *number)) {
        return Ok(Query::no_docs("FILTER or MUST clause also in MUST_NOT"));
    }
    if excluded.any(|((_, query), _)| query.is_all_docs()) {
        return Ok(Query::no_docs("MUST_NOT clause is MatchAllDocsQuery"));
    }
    let [filters, musts, shoulds] = [Occur::Filter, Occur::Must, Occur::Should].map(|occur| count(&clauses, occur));
    let is_redundant = |((occur, query), number): (&(Occur, Query), &usize)| {
        *occur == Occur::Filter && (has(Occur::Must, *number) || (query.is_all_docs() && (filters > 1 || musts > 0)))
    };
    let redundant: Vec<bool> = clauses.iter().zip(&numbers).map(is_redundant).collect();
    if redundant.contains(&true) {
        let kept = clauses.into_iter().zip(redundant).filter(|(_, redundant)| !redundant).map(|(clause, _)| clause);
        return Ok(Query::at_least(minimum, kept.collect()));
    }
    let both: Vec<bool> = numbers.iter().map(|number| has(Occur::Filter, *number) && has(Occur::Should, *number)).collect();
    if both.contains(&true) {
        let required = clauses.iter().zip(&both).filter(|((occur, _), both)| **both && *occur == Occur::Should).count();
        let kept = clauses.into_iter().zip(both).filter_map(|((occur, query), both)| match occur {
            Occur::Should if both => Some((Occur::Must, query)),
            Occur::Filter if both => None,
            _ => Some((occur, query)),
        });
        return Ok(Query::at_least(minimum.saturating_sub(u32::try_from(required).unwrap_or(u32::MAX)), kept.collect()));
    }
    let clauses = match merged(clauses, Occur::Should, minimum <= 1).and_then(|clauses| merged(clauses, Occur::Must, true)) {
        Ok(clauses) => clauses,
        Err(merged) => return Ok(Query::at_least(minimum, merged)),
    };
    let must = || clauses.iter().find(|(occur, _)| *occur == Occur::Must).map(|(_, query)| query);
    if let (1, 1.., Some(must)) = (musts, filters, must()) {
        let (boost, must) = if let Query::Boost(query, boost) = must { (*boost, query.as_ref()) } else { (1.0, must) };
        if must.is_all_docs() {
            let (optional, rest): (Clauses, Clauses) =
                clauses.into_iter().filter(|(occur, _)| *occur != Occur::Must).partition(|(occur, _)| *occur == Occur::Should);
            let constant = Query::Boolean(rest).constant();
            let scored = if boost == 1.0 { constant } else { constant.boosted(boost) };
            return Ok(Query::at_least(minimum, std::iter::once((Occur::Must, scored)).chain(optional).collect()));
        }
    }
    if clauses.iter().any(|clause| is_flat(minimum, clause)) {
        return Ok(Query::at_least(minimum, clauses.into_iter().flat_map(|clause| flattened(minimum, clause)).collect()));
    }
    let optional = u32::try_from(shoulds).unwrap_or(u32::MAX);
    if optional < minimum {
        return Ok(Query::no_docs("SHOULD clause count less than minimumNumberShouldMatch"));
    }
    if optional > 0 && optional == minimum {
        let required = |(occur, query)| (if occur == Occur::Should { Occur::Must } else { occur }, query);
        return Ok(Query::Boolean(clauses.into_iter().map(required).collect()));
    }
    let disjunction = must().and_then(Query::clauses).filter(|(_, optional)| count(optional, Occur::Should) == optional.len());
    if let (0, 1, Some((inner, _))) = (shoulds, musts, disjunction) {
        let (must, others): (Clauses, Clauses) = clauses.into_iter().partition(|(occur, _)| *occur == Occur::Must);
        let optional = must.into_iter().filter_map(|(_, query)| query.into_clauses().ok()).flat_map(|(_, clauses)| clauses);
        return Ok(Query::at_least(inner.max(1), others.into_iter().chain(optional).collect()));
    }
    Err(Query::at_least(minimum, clauses))
}

/// A number per query that only equal queries share.
fn numbered<'q>(queries: impl Iterator<Item = &'q Query>) -> Vec<usize> {
    let mut known: HashMap<u64, Vec<(usize, &Query)>> = HashMap::new();
    let number = |(at, query): (usize, &'q Query)| {
        let alike = known.entry(rough_hash(query)).or_default();
        alike.iter().find(|(_, other)| *other == query).map(|(number, _)| *number).unwrap_or_else(|| {
            alike.push((at, query));
            at
        })
    };
    queries.enumerate().map(number).collect()
}

/// Tells most different queries apart without looking at all of them.
fn rough_hash(query: &Query) -> u64 {
    let mut hasher = DefaultHasher::new();
    match query {
        Query::Terms(field, terms, _) => (field, terms).hash(&mut hasher),
        Query::Labeled(Label::Leaf(leaf), _) => leaf.text.hash(&mut hasher),
        Query::Boost(query, _) | Query::Constant(query) => return rough_hash(query).wrapping_add(1),
        other => std::mem::discriminant(other).hash(&mut hasher),
    }
    hasher.finish()
}

fn count(clauses: &[(Occur, Query)], wanted: Occur) -> usize {
    clauses.iter().filter(|(occur, _)| *occur == wanted).count()
}

/// The clauses as they are, or as an error with equal ones made one that has the sum of their boosts.
fn merged(clauses: Clauses, wanted: Occur, allowed: bool) -> Result<Clauses, Clauses> {
    // The operator a clause comes from is what explain says of it, not part of the query.
    fn bare(query: &Query) -> &Query {
        match query {
            Query::Boost(query, _) | Query::Labeled(Label::Clause(_) | Label::Wrapper(Wrapper::Operator(_)), query) => bare(query),
            query => query,
        }
    }
    let numbers = numbered(clauses.iter().filter(|(occur, _)| *occur == wanted).map(|(_, query)| bare(query)));
    if !allowed || numbers.iter().enumerate().all(|(at, number)| at == *number) {
        return Ok(clauses);
    }
    let (equal, others): (Clauses, Clauses) = clauses.into_iter().partition(|(occur, _)| *occur == wanted);
    let mut sums: Vec<(usize, Query, f64)> = Vec::new();
    for ((_, mut query), number) in equal.into_iter().zip(numbers) {
        let mut boost = 1.0;
        while let Query::Boost(inner, own) = query {
            (query, boost) = (*inner, boost * f64::from(own));
        }
        match sums.binary_search_by_key(&number, |(number, ..)| *number).ok().and_then(|at| sums.get_mut(at)) {
            Some((.., sum)) => *sum += boost,
            None => sums.push((number, query, boost)),
        }
    }
    #[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "Lucene sums boosts in double and narrows to float")]
    let boosted = |(_, query, boost): (usize, Query, f64)| if boost as f32 == 1.0 { query } else { query.boosted(boost as f32) };
    Err(sums.into_iter().map(|sum| (wanted, boosted(sum))).chain(others).collect())
}

/// Whether the clauses of a nested query can stand in the place of the clause it is.
fn is_flat(minimum: u32, (outer, query): &(Occur, Query)) -> bool {
    query.clauses().is_some_and(|(inner, clauses)| match outer {
        Occur::Should => minimum <= 1 && inner <= 1 && count(clauses, Occur::Should) == clauses.len(),
        Occur::Must | Occur::Filter => inner == 0 && count(clauses, Occur::Should) == 0,
        Occur::MustNot => false,
    })
}

fn flattened(minimum: u32, clause: (Occur, Query)) -> Clauses {
    if !is_flat(minimum, &clause) {
        return vec![clause];
    }
    let (outer, query) = clause;
    let occur = |inner| if (outer, inner) == (Occur::Filter, Occur::Must) { Occur::Filter } else { inner };
    let clauses = query.into_clauses().map(|(_, clauses)| clauses).unwrap_or_default();
    clauses.into_iter().map(|(inner, query)| (occur(inner), query)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{DocFreq, FieldName, Predicate, Value};

    fn term(text: &str) -> Query {
        Query::term(&FieldName::path("f"), text).leaf("TermQuery", None, text.to_owned())
    }

    fn boolean(minimum: u32, clauses: &[(Occur, &str)]) -> Query {
        Query::at_least(minimum, clauses.iter().map(|(occur, text)| (*occur, term(text))).collect())
    }

    #[rstest::rstest]
    #[case::a_nested_disjunction_is_flattened(
        Query::compose(vec![boolean(0, &[(Occur::Should, "a"), (Occur::Should, "b")]), term("c")], Occur::Should),
        "a b c"
    )]
    #[case::an_optional_clause_next_to_the_same_filter_is_required(
        boolean(0, &[(Occur::Filter, "a"), (Occur::Should, "a"), (Occur::Should, "b")]),
        "+a b"
    )]
    #[case::equal_optional_clauses_add_up(boolean(0, &[(Occur::Should, "a"), (Occur::Should, "a"), (Occur::Should, "b")]), "(a)^2.0 b")]
    #[case::equal_clauses_of_different_operators_add_up(
        Query::Boolean(["should[0]", "should[1]"].map(|clause| (Occur::Should, term("a").labeled(Label::Clause(clause.to_owned())))).into()),
        "(a)^2.0"
    )]
    #[case::equal_operators_in_explain_add_up(
        Query::Boolean(["should[0]", "should[1]"].map(|path| (Occur::Should, Query::wrapped(Wrapper::Operator(Some(path.to_owned())), term("a")))).into()),
        "((Wrapped (a))^2.0"
    )]
    #[case::optional_clauses_that_are_all_needed_are_required(boolean(2, &[(Occur::Should, "a"), (Occur::Should, "b")]), "+a +b")]
    #[case::a_lone_filter_scores_zero(boolean(0, &[(Occur::Filter, "a")]), "(ConstantScore(a))^0.0")]
    #[case::only_exclusions_match_nothing(boolean(0, &[(Occur::MustNot, "a")]), "MatchNoDocsQuery(\"pure negative BooleanQuery\")")]
    #[case::a_constant_score_does_not_need_the_scores_below(
        boolean(0, &[(Occur::Must, "a"), (Occur::Should, "b"), (Occur::MustNot, "c")]).constant(),
        "ConstantScore(#a -c)"
    )]
    #[case::an_operator_keeps_its_own_clauses(
        Query::compose(vec![Query::wrapped(Wrapper::Operator(None), boolean(0, &[(Occur::Should, "a"), (Occur::Should, "b")])), term("c")], Occur::Should),
        "(Wrapped (a b) c"
    )]
    fn rewrites(#[case] query: Query, #[case] expected: &str) {
        assert_eq!(query.rewrite().text(), expected);
    }

    #[test]
    fn a_query_with_a_nan_is_rewritten_too() {
        let nan = Predicate::In(vec![Value::Double(f64::NAN)]);
        let nested = Query::compose(
            vec![Query::compose(vec![Query::Typed("n".to_owned(), nan), term("a")], Occur::Should), term("b")],
            Occur::Should,
        );
        assert_eq!(nested.rewrite().clauses().map(|(_, clauses)| clauses.len()), Some(3));
    }

    #[test]
    fn equal_ranges_up_to_nan_add_up() {
        let range =
            || Query::MatchAll.leaf("PointRangeQuery", Some(bson::doc! {"lte": f64::NAN}), "n:[1 TO 9223372036854775807]".to_owned());
        assert_eq!(Query::compose(vec![range(), range()], Occur::Should).rewrite(), range().boosted(2.0));
    }

    #[test]
    fn a_phrase_of_one_position_is_a_disjunction_of_its_terms() {
        let field = FieldName::path("f");
        let phrase = Query::Phrase(field.clone(), vec![(0, vec!["a".into(), "b".into()])], 0);
        assert_eq!(phrase.rewrite(), Query::compose(["a", "b"].map(|term| Query::term(&field, term)).to_vec(), Occur::Should));
    }

    #[test]
    fn a_term_is_the_same_query_whatever_statistics_score_it() {
        let blended = Query::Terms(FieldName::path("f"), vec!["a".into()], DocFreq(Some(7)));
        let both = Query::compose(vec![blended.clone(), Query::term(&FieldName::path("f"), "a")], Occur::Should);
        assert_eq!(both.rewrite(), blended.boosted(2.0));
    }
}
