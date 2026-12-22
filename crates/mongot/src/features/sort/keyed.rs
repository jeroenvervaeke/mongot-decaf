//! [`Sort::first`] for a sort on one key that orders as a number: the score, or a field whose
//! values are all longs or all doubles. A number per match replaces a [`Cell`] per match, which
//! is what makes a sort of many matches slow.

use std::collections::BinaryHeap;

use super::{Cell, Hit, Key, NoData, Sort, Source};
use crate::engine::{DocId, Engine, Found, Matches, double_key};

/// The no-data ends of the order, around every number.
const LOWEST: u128 = 0;
const HIGHEST: u128 = u128::MAX;

impl Sort {
    /// What [`Sort::first`] gives, or `None` when the sort has another kind of key, or when `keep`
    /// drops one of the first hits; the slower way then finds them.
    pub(super) fn first_by_keys(
        &self,
        sources: &[Source<'_>],
        matches: &Matches,
        reversed: bool,
        keep: &impl Fn(DocId, &[Cell<'_>]) -> bool,
        limit: usize,
    ) -> Option<Vec<Hit>> {
        let ([key], [source]) = (self.keys.as_slice(), sources) else {
            return None;
        };
        let flip = key.ascending == reversed;
        let row_of = |doc: DocId| matches.binary_search_by_key(&doc, |(doc, _)| *doc).ok();
        let rows = match key.walk(source, row_of, matches.len() / WALK, flip, limit) {
            Some(rows) => rows,
            None => {
                let rank = key.rank(source)?;
                lowest(matches.iter().map(|(doc, score)| rank(*doc, *score)).map(|rank| if flip { !rank } else { rank }).zip(0..), limit)
            }
        };
        key.hits(source, rows, |row| matches.get(row).copied(), keep, limit)
    }

    /// [`Sort::first`] of matches without scores, each hit with a score of 0. A walk in the order
    /// of the values finds the first hits of many matches; otherwise every match is ranked, or for
    /// a sort that has no rank, given its cells.
    pub fn first_found(
        &self,
        engine: &Engine,
        root: Option<&str>,
        found: &Found,
        reversed: bool,
        keep: impl Fn(DocId, &[Cell<'_>]) -> bool,
        limit: usize,
    ) -> Result<Vec<Hit>, String> {
        if found.is_empty() {
            return Ok(Vec::new());
        }
        let sources: Vec<Source> = self.keys.iter().map(|key| key.source(engine, root, self.version)).collect::<Result<_, _>>()?;
        if let ([key], [source]) = (self.keys.as_slice(), sources.as_slice()) {
            let flip = key.ascending == reversed;
            let row_of = |doc: DocId| found.contains(doc).then(|| usize::try_from(doc).ok()).flatten();
            let rows = key.walk(source, row_of, found.len() / FOUND_WALK, flip, limit).or_else(|| {
                if let Some(ranked) = key.rank_dense(source, found) {
                    return Some(lowest(ranked.map(|(rank, row)| (if flip { !rank } else { rank }, row)), limit));
                }
                let rank = key.rank(source)?;
                let ranked = found.docs().filter_map(|doc| Some((rank(doc, 0.0), usize::try_from(doc).ok()?)));
                Some(lowest(ranked.map(|(rank, row)| (if flip { !rank } else { rank }, row)), limit))
            });
            let hits = rows.and_then(|rows| key.hits(source, rows, |row| Some((DocId::try_from(row).ok()?, 0.0)), &keep, limit));
            if let Some(hits) = hits {
                return Ok(hits);
            }
        }
        let matches: Matches = found.docs().map(|doc| (doc, 0.0)).collect();
        self.first(engine, root, &matches, reversed, keep, limit)
    }
}

impl Key {
    /// The first `limit` rows as hits, or `None` when `keep` drops one of them.
    fn hits(
        &self,
        source: &Source<'_>,
        mut rows: Vec<(u128, usize)>,
        get: impl Fn(usize) -> Option<(DocId, f32)>,
        keep: &impl Fn(DocId, &[Cell<'_>]) -> bool,
        limit: usize,
    ) -> Option<Vec<Hit>> {
        if limit < rows.len() {
            rows.select_nth_unstable(limit);
            rows.truncate(limit);
        }
        rows.sort_unstable();
        let hit = |(_, row): (u128, usize)| {
            let (doc, score) = get(row)?;
            let cells = [self.cell(source, doc, score)];
            keep(doc, &cells).then(|| Hit { doc, score, sort_values: cells.iter().map(bson::Bson::from).collect() })
        };
        rows.into_iter().map(hit).collect()
    }
}

/// A walk in the order of the values reads at most one in this many matches, which it looks up
/// among the matches; a sort of fewer matches reads each of them.
const WALK: usize = 16;
/// The same for matches in bit sets, in which a look up costs what reading a match costs.
const FOUND_WALK: usize = 2;

/// How many matches ahead the key of a match is asked for: enough to hide a load from memory
/// behind the work on the matches between.
const PREFETCH_AHEAD: usize = 16;

/// Up to this many first hits are kept in a heap while the matches are read.
const HEAP: usize = 1024;

/// The `limit` lowest rows, or more, in any order.
fn lowest(rows: impl Iterator<Item = (u128, usize)>, limit: usize) -> Vec<(u128, usize)> {
    if limit > HEAP {
        return rows.collect();
    }
    let mut heap = BinaryHeap::with_capacity(limit + 1);
    for row in rows {
        if heap.len() < limit {
            heap.push(row);
        } else if heap.peek().is_some_and(|top| row < *top) {
            heap.pop();
            heap.push(row);
        }
    }
    heap.into_vec()
}

/// The number that stands for a value in the order of the sort.
fn number(key: u64) -> u128 {
    (1 << 64) | u128::from(key)
}

impl Key {
    /// The matches that can be among the first `limit`, found by walking the values in the order
    /// of the sort (descending if `flip`), as Lucene skips the documents that cannot compete. Only
    /// for many matches and when documents without a value go last; `None` when the walk would
    /// read too many values.
    fn walk(
        &self,
        source: &Source<'_>,
        row_of: impl Fn(DocId) -> Option<usize>,
        budget: usize,
        flip: bool,
        limit: usize,
    ) -> Option<Vec<(u128, usize)>> {
        let Source::Column { values, children: None, .. } = source else {
            return None;
        };
        let no_data_last = (self.no_data == NoData::Lowest) == flip;
        if !no_data_last || limit > budget {
            return None;
        }
        let (mut rows, mut read) = (Vec::new(), 0);
        for walk in values.in_order(flip)? {
            let (mut found, mut last) = (0, None);
            for (doc, key) in walk {
                read += 1;
                let rank = if flip { !number(key) } else { number(key) };
                if read > budget {
                    return None;
                }
                if found >= limit && last != Some(rank) {
                    break;
                }
                if let Some(row) = row_of(doc) {
                    rows.push((rank, row));
                    (found, last) = (found + 1, Some(rank));
                }
            }
        }
        // Fewer values than wanted: the documents without one follow.
        (rows.len() >= limit).then_some(rows)
    }

    /// [`Key::rank`] of the matches in bit sets, with the row of each, where every document has
    /// one number at its own place: a read per match.
    fn rank_dense<'s>(&self, source: &'s Source<'_>, found: &'s Found) -> Option<impl Iterator<Item = (u128, usize)> + 's> {
        let Source::Column { values, children: None, .. } = source else {
            return None;
        };
        let dense = values.dense_keys()?;
        let no_data = if self.no_data == NoData::Lowest { LOWEST } else { HIGHEST };
        let parts: Vec<_> = dense.into_iter().zip(found.parts()).collect();
        if parts.len() != found.parts().count() || parts.iter().any(|(keys, (base, _))| keys.base() != *base) {
            return None;
        }
        Some(parts.into_iter().flat_map(move |(keys, (_, docs))| {
            // The key of a match is mostly a cache miss, so it is asked for some matches ahead.
            let docs: Vec<DocId> = docs.collect();
            (0..docs.len()).filter_map(move |at| {
                if let Some(ahead) = docs.get(at + PREFETCH_AHEAD) {
                    keys.prefetch(*ahead);
                }
                let doc = *docs.get(at)?;
                Some((keys.key(doc).map_or(no_data, number), usize::try_from(doc).ok()?))
            })
        }))
    }

    /// A number per match in the order of [`Key::cell`] for an ascending sort, if there is one.
    fn rank<'s>(&self, source: &'s Source<'_>) -> Option<Box<dyn Fn(DocId, f32) -> u128 + 's>> {
        match source {
            Source::Score => Some(Box::new(move |_, score| number(double_key(f64::from(score))))),
            Source::Column { values, nulls, children: None } if values.orders_by_keys() => {
                let no_data = if self.no_data == NoData::Lowest { LOWEST } else { HIGHEST };
                let (ascending, nulls) = (self.ascending, *nulls);
                Some(Box::new(move |doc, _| {
                    let keys = values.order_keys(doc).filter_map(|key| match key {
                        Some(key) => Some(number(key)),
                        None => nulls.then_some(no_data),
                    });
                    let chosen = if ascending { keys.min() } else { keys.max() };
                    chosen.unwrap_or(no_data)
                }))
            }
            Source::Column { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use bson::{Bson, Document, doc};
    use rstest::rstest;

    use super::*;
    use crate::bsonx::Context;
    use crate::engine::Engine;
    use crate::features::sort::Version;

    /// Doubles with a NaN, both zeros, ties, nulls, arrays and gaps; longs with ties and gaps;
    /// integers with a NaN; text, which sorts as if no document had a value.
    fn engine() -> Engine {
        let number = |representation: &str| doc! {"type": "number", "representation": representation};
        let fields = doc! {"d": number("double"), "l": number("int64"), "n": number("int64"), "t": {"type": "string"}};
        let mut engine = Engine::new("default", &doc! {"mappings": {"fields": fields}});
        let doubles = [
            Bson::Double(2.5),
            Bson::Double(f64::NAN),
            Bson::Double(-0.0),
            Bson::Double(0.0),
            Bson::Null,
            vec![Bson::Double(7.0), Bson::Double(-3.0)].into(),
            Bson::Double(2.5),
        ];
        let documents: Vec<Document> = (0..40_i32)
            .map(|id| {
                let mut document = doc! {"_id": id, "n": if id == 3 { Bson::Double(f64::NAN) } else { Bson::Int64(1) }, "t": "text"};
                if let Some(double) = doubles.get(usize::try_from(id).unwrap() % 8) {
                    document.insert("d", double.clone());
                }
                if id % 5 != 0 {
                    document.insert("l", Bson::Int64(i64::from(id % 7) - 3));
                }
                document
            })
            .collect();
        // Three segments, so that keys of several parts are compared.
        let segments = documents.chunks(13).map(|chunk| engine.analyze(chunk)).collect();
        engine.merge(segments);
        engine
    }

    /// The documents and their sort values, which are text because a NaN equals nothing.
    type Rows = Vec<(DocId, String)>;

    fn both(sort: Document, reversed: bool, limit: usize) -> (Option<Rows>, Rows) {
        let engine = engine();
        let sort = Sort::parse(&Context::root(), &sort.into(), Version::Sort).unwrap();
        let sources: Vec<Source> = sort.keys.iter().map(|key| key.source(&engine, None, sort.version).unwrap()).collect();
        let matches: Matches = crate::engine::Query::MatchAll
            .run(&engine)
            .into_iter()
            .map(|(doc, _)| (doc, f32::from(u8::try_from(doc % 3).unwrap())))
            .collect();
        let keep = |_: DocId, _: &[Cell<'_>]| true;
        let rows = |hits: Vec<Hit>| hits.into_iter().map(|hit| (hit.doc, format!("{:?}", hit.sort_values))).collect::<Rows>();
        (
            sort.first_by_keys(&sources, &matches, reversed, &keep, limit).map(rows),
            rows(sort.first_by_cells(&sources, &matches, reversed, &keep, limit)),
        )
    }

    #[rstest]
    fn a_sort_by_keys_finds_what_a_sort_by_cells_finds(
        #[values(doc! {"d": 1}, doc! {"d": -1}, doc! {"d": {"order": 1, "noData": "highest"}}, doc! {"d": {"order": -1, "noData": "highest"}}, doc! {"l": 1}, doc! {"l": -1}, doc! {"s": {"$meta": "searchScore"}}, doc! {"t": 1})]
        sort: Document,
        #[values(false, true)] reversed: bool,
        #[values(0, 5, 40, usize::MAX)] limit: usize,
    ) {
        let (by_keys, by_cells) = both(sort, reversed, limit);
        assert_eq!(by_keys, Some(by_cells));
    }

    /// Many documents, so that a sort can walk the values: unique doubles with ties, and longs
    /// that a third of the documents lack.
    fn many() -> Engine {
        let number = |representation: &str| doc! {"type": "number", "representation": representation};
        let fields = doc! {"u": number("double"), "g": number("int64"), "t": {"type": "string"}};
        let mut engine = Engine::new("default", &doc! {"mappings": {"fields": fields}});
        let documents: Vec<Document> = (0..3000_i32)
            .map(|id| {
                // A word per divisor of the document, to find every so many of them.
                let words: Vec<String> = [1, 2, 5, 40].iter().filter(|every| id % *every == 0).map(|every| format!("e{every}")).collect();
                let mut document = doc! {"_id": id, "u": f64::from(id * 7 % 101) - 50.5, "t": words.join(" ")};
                if id % 3 != 0 {
                    document.insert("g", i64::from(id % 1000));
                }
                document
            })
            .collect();
        let segments = documents.chunks(1000).map(|chunk| engine.analyze(chunk)).collect();
        engine.merge(segments);
        engine
    }

    #[rstest]
    fn a_walk_finds_what_a_scan_finds(
        #[values(doc! {"u": 1}, doc! {"u": -1}, doc! {"u": {"order": 1, "noData": "highest"}}, doc! {"g": 1}, doc! {"g": -1}, doc! {"g": {"order": 1, "noData": "highest"}})]
        sort: Document,
        #[values(false, true)] reversed: bool,
        #[values(0, 1, 10, 100)] limit: usize,
        #[values(1, 2, 40)] every: u32,
    ) {
        let engine = many();
        let sort = Sort::parse(&Context::root(), &sort.into(), Version::Sort).unwrap();
        let sources: Vec<Source> = sort.keys.iter().map(|key| key.source(&engine, None, sort.version).unwrap()).collect();
        let matches: Matches = crate::engine::Query::MatchAll.run(&engine).into_iter().filter(|(doc, _)| doc % every == 0).collect();
        let keep = |_: DocId, _: &[Cell<'_>]| true;
        let rows = |hits: Vec<Hit>| hits.into_iter().map(|hit| (hit.doc, format!("{:?}", hit.sort_values))).collect::<Rows>();
        let by_keys = sort.first_by_keys(&sources, &matches, reversed, &keep, limit).map(rows);
        assert_eq!(by_keys, Some(rows(sort.first_by_cells(&sources, &matches, reversed, &keep, limit))));
    }

    #[rstest]
    #[case::many_matches(doc! {"u": -1}, 1, true)]
    #[case::documents_without_a_value_last(doc! {"g": -1}, 1, true)]
    #[case::documents_without_a_value_first(doc! {"g": 1}, 1, false)]
    #[case::few_matches(doc! {"u": -1}, 40, false)]
    fn a_sort_of_many_matches_walks_the_values(#[case] sort: Document, #[case] every: u32, #[case] walks: bool) {
        let engine = many();
        let sort = Sort::parse(&Context::root(), &sort.into(), Version::Sort).unwrap();
        let source = sort.keys[0].source(&engine, None, sort.version).unwrap();
        let matches: Matches = crate::engine::Query::MatchAll.run(&engine).into_iter().filter(|(doc, _)| doc % every == 0).collect();
        let row_of = |doc: DocId| matches.binary_search_by_key(&doc, |(doc, _)| *doc).ok();
        assert_eq!(sort.keys[0].walk(&source, row_of, matches.len() / WALK, !sort.keys[0].ascending, 10).is_some(), walks);
    }

    /// The matches of a word that every so many documents have, as [`Sort::first_found`] reads
    /// them and as [`Sort::first`] reads them.
    fn found(engine: &Engine, every: u32) -> (Found, Matches) {
        let query = crate::engine::Query::term(&crate::engine::FieldName::path("t"), &format!("e{every}"));
        (query.clone().found_in(engine, None), query.run(engine))
    }

    #[rstest]
    fn a_sort_of_found_matches_finds_what_a_sort_of_scored_ones_finds(
        #[values(doc! {"u": -1}, doc! {"u": {"order": 1, "noData": "highest"}}, doc! {"g": 1}, doc! {"g": -1}, doc! {"g": 1, "u": -1})]
        sort: Document,
        #[values(false, true)] reversed: bool,
        #[values(0, 1, 10, 100)] limit: usize,
        #[values(1, 2, 5, 40)] every: u32,
        #[values(false, true)] skips: bool,
    ) {
        let engine = many();
        let sort = Sort::parse(&Context::root(), &sort.into(), Version::Sort).unwrap();
        let (found, matches) = found(&engine, every);
        assert_eq!(found.len(), matches.len());
        // Only some hits are kept when it `skips`, as after a sequence token.
        let keep = |doc: DocId, _: &[Cell<'_>]| !skips || doc % 3 != 1;
        let rows = |hits: Vec<Hit>| hits.into_iter().map(|hit| (hit.doc, format!("{:?}", hit.sort_values))).collect::<Rows>();
        let by_found = sort.first_found(&engine, None, &found, reversed, keep, limit).map(rows);
        assert_eq!(by_found, sort.first(&engine, None, &matches, reversed, keep, limit).map(rows));
    }

    /// Only a field that every document has once is read at the place of the document.
    #[rstest]
    #[case::every_document("u", true)]
    #[case::some_documents("g", false)]
    fn a_field_that_every_document_has_is_dense(#[case] path: &str, #[case] dense: bool) {
        let engine = many();
        let sort = Sort::parse(&Context::root(), &doc! {path: 1}.into(), Version::Sort).unwrap();
        let Source::Column { values, .. } = sort.keys[0].source(&engine, None, sort.version).unwrap() else { panic!("{path} is a column") };
        assert_eq!(values.dense_keys().is_some(), dense);
    }

    /// A look up in bit sets costs less than one among the matches, so a walk reads further.
    #[rstest]
    #[case::many_matches(1, true, true)]
    #[case::some_matches(5, false, true)]
    #[case::few_matches(40, false, false)]
    fn a_walk_of_found_matches_reads_further(#[case] every: u32, #[case] among_matches: bool, #[case] among_found: bool) {
        let engine = many();
        let sort = Sort::parse(&Context::root(), &doc! {"u": -1}.into(), Version::Sort).unwrap();
        let (key, source) = (&sort.keys[0], sort.keys[0].source(&engine, None, sort.version).unwrap());
        let (found, matches) = found(&engine, every);
        let row_of = |doc: DocId| matches.binary_search_by_key(&doc, |(doc, _)| *doc).ok();
        assert_eq!(key.walk(&source, row_of, matches.len() / WALK, true, 10).is_some(), among_matches);
        let row_of = |doc: DocId| found.contains(doc).then(|| usize::try_from(doc).ok()).flatten();
        assert_eq!(key.walk(&source, row_of, found.len() / FOUND_WALK, true, 10).is_some(), among_found);
    }

    #[rstest]
    #[case::a_nan_integer(doc! {"n": 1})]
    #[case::two_keys(doc! {"l": 1, "d": 1})]
    fn a_sort_without_one_kind_of_number_goes_by_cells(#[case] sort: Document) {
        assert_eq!(both(sort, false, 5).0, None);
    }
}
