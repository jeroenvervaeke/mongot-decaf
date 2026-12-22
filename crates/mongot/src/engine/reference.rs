//! A second implementation of the engine, as simple as possible: maps instead of columns, and
//! every match of every clause scored. The tests at the bottom compare the engine with it on
//! random documents and queries.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use bson::{Bson, Document, doc};

use super::mappings::Definition;
use super::sloppy::{Repeats, sloppy_freq};
use super::typed::{Arity, nearness, within};
use super::*;

/// The positions of a term per document.
type Postings = BTreeMap<DocId, Vec<u32>>;

#[derive(Default)]
struct Field {
    terms: BTreeMap<String, Postings>,
    lengths: HashMap<DocId, u32>,
    tokens: u64,
}

#[derive(Default)]
struct Reference {
    definition: Definition,
    docs: Vec<Option<Bson>>,
    parents: BTreeMap<DocId, (String, DocId)>,
    fields: HashMap<FieldName, Field>,
    typed: HashMap<String, Vec<(DocId, Arity, Value)>>,
}

impl Reference {
    fn new(definition: &Document) -> Self {
        Self { definition: Definition::new(definition).unwrap(), ..Self::default() }
    }

    fn upsert(&mut self, document: &Document) {
        let id = document.get("_id").unwrap();
        self.delete(id);
        let doc = self.add(Some(id.clone()));
        let mut texts = BTreeMap::new();
        for (key, value) in document {
            self.gather(doc, key, value, Arity::Single, &mut texts);
        }
        for ((doc, name), (options, tokens)) in texts {
            let field = self.fields.entry(name).or_default();
            let (mut position, mut length) = (0, 0);
            let mut distinct = BTreeSet::new();
            for token in tokens {
                position += token.position_increment;
                length += u32::from(token.position_increment > 0);
                let positions = field.terms.entry(token.term.clone()).or_default().entry(doc).or_default();
                if options != IndexOptions::Docs || positions.is_empty() {
                    positions.push(position);
                    field.tokens += 1;
                }
                distinct.insert(token.term);
            }
            if !distinct.is_empty() {
                let length = if options == IndexOptions::Docs { distinct.len() as u32 } else { length };
                field.lengths.insert(doc, bm25::decode_length(bm25::encode_length(length)));
            }
        }
    }

    fn add(&mut self, id: Option<Bson>) -> DocId {
        self.docs.push(id);
        self.docs.len() as u32 - 1
    }

    fn delete(&mut self, id: &Bson) {
        self.docs.iter_mut().filter(|own| own.as_ref() == Some(id)).for_each(|own| *own = None);
    }

    fn gather(&mut self, doc: DocId, path: &str, value: &Bson, arity: Arity, texts: &mut Texts) {
        if !self.definition.types(path).is_empty() {
            self.typed.entry(path.to_owned()).or_default().push((doc, arity, Value::Present));
        }
        self.gather_value(doc, path, value, arity, texts);
    }

    fn gather_value(&mut self, doc: DocId, path: &str, value: &Bson, arity: Arity, texts: &mut Texts) {
        let types = self.definition.types(path);
        if let Some(value) = types.iter().find_map(|kind| Value::of(value).and_then(|value| value.indexed(kind, path, arity))) {
            self.typed.entry(path.to_owned()).or_default().push((doc, arity, value));
        }
        match value {
            Bson::Array(items) => items.iter().for_each(|item| self.gather_value(doc, path, item, Arity::Multiple, texts)),
            Bson::Document(fields) => {
                let mut owner = (doc, arity);
                if self.definition.is_embedded(path) {
                    owner = (self.add(None), Arity::Single);
                    self.parents.insert(owner.0, (path.to_owned(), doc));
                }
                fields.iter().for_each(|(key, value)| self.gather(owner.0, &format!("{path}.{key}"), value, owner.1, texts));
            }
            Bson::String(text) => {
                if let Some(mapping) = self.definition.string(path) {
                    let (options, tokens) = texts.entry((doc, FieldName::path(path))).or_default();
                    *options = mapping.index_options;
                    tokens.extend(self.definition.analyzer(mapping).analyze(text));
                }
            }
            _ => {}
        }
    }

    fn ancestors(&self, doc: DocId) -> impl Iterator<Item = DocId> {
        std::iter::successors(self.parents.get(&doc), |(_, parent)| self.parents.get(parent)).map(|(_, parent)| *parent)
    }

    /// The matches among live root documents, or among those embedded at `scope`.
    fn run(&self, query: &Query, scope: Option<&str>) -> Matches {
        let matches = self.score(&query.clone().rewrite(), 1.0).into_iter();
        let wanted = |doc: DocId| {
            let root = self.ancestors(doc).last().unwrap_or(doc);
            self.parents.get(&doc).map(|(path, _)| path.as_str()) == scope && self.docs[root as usize].is_some()
        };
        matches.filter(|(doc, _)| wanted(*doc)).collect()
    }

    /// `SimScorer` of the similarity of the field, as Lucene writes it.
    fn scorer<'a>(&self, name: &FieldName, field: &'a Field, terms: &[(&str, usize)], boost: f32) -> impl Fn(DocId, f32) -> f32 + use<'a> {
        let similarity = self.definition.string(&name.path).and_then(|mapping| mapping.similarity).unwrap_or_default();
        let texts: Vec<String> = terms.iter().map(|(term, _)| (*term).to_owned()).collect();
        let doc_count = field.lengths.len() as f64;
        let idf =
            |(_, doc_freq): &(&str, usize)| f64::from((1.0 + (doc_count - *doc_freq as f64 + 0.5) / (*doc_freq as f64 + 0.5)).ln() as f32);
        let weight = boost * terms.iter().map(idf).sum::<f64>() as f32;
        let avgdl = (field.tokens as f64 / doc_count) as f32;
        move |doc, freq| {
            let length = field.lengths[&doc] as f32;
            match similarity {
                Similarity::Boolean => boost,
                Similarity::StableTfl => stable_tfl::score(stable_tfl::weight(texts.iter().map(String::as_str), length, boost), freq),
                Similarity::Bm25 => {
                    let norm_inverse = 1.0 / (1.2_f32 * ((1.0 - 0.75) + 0.75 * length / avgdl));
                    weight - weight / (1.0 + freq * norm_inverse)
                }
            }
        }
    }

    fn score(&self, query: &Query, boost: f32) -> BTreeMap<DocId, f32> {
        let constant = |docs: Vec<DocId>| docs.into_iter().map(|doc| (doc, boost)).collect();
        let field_of = |name: &FieldName| self.fields.get(name);
        match query {
            Query::Nearest(..) => unreachable!("a vector search names the documents of one engine, so it is not generated"),
            Query::Labeled(_, query) => self.score(query, boost),
            Query::MatchAll => constant((0..self.docs.len() as u32).collect()),
            Query::Terms(name, terms, doc_freq) => {
                let Some(field) = field_of(name) else { return BTreeMap::new() };
                let found = || terms.iter().filter_map(|term| field.terms.get(term));
                let doc_freq = doc_freq.0.or(found().map(BTreeMap::len).max()).unwrap_or(0);
                let scorer = self.scorer(name, field, &[(scored_as(terms), doc_freq)], boost);
                let mut freqs: BTreeMap<DocId, f32> = BTreeMap::new();
                found().flatten().for_each(|(doc, positions)| *freqs.entry(*doc).or_default() += positions.len() as f32);
                freqs.into_iter().map(|(doc, freq)| (doc, scorer(doc, freq))).collect()
            }
            Query::Matching(name, pattern) => {
                let terms = field_of(name).into_iter().flat_map(|field| &field.terms);
                let terms = terms.filter(|(term, _)| pattern.matches(term));
                constant(terms.flat_map(|(_, postings)| postings.keys().copied()).collect())
            }
            Query::Phrase(name, positions, slop) => {
                let Some(field) = field_of(name) else { return BTreeMap::new() };
                let terms = positions.iter().flat_map(|(_, terms)| terms);
                let known: Vec<(&str, usize)> = terms.filter_map(|term| Some((term.as_str(), field.terms.get(term)?.len()))).collect();
                let scorer = self.scorer(name, field, &known, boost);
                let repeats = if *slop > 0 { Repeats::of(positions) } else { Repeats::default() };
                let freq = |doc: DocId| {
                    let lists: Vec<(i64, Vec<i64>)> = positions
                        .iter()
                        .map(|(offset, terms)| {
                            let found = terms.iter().filter_map(|term| field.terms.get(term)?.get(&doc)).flatten();
                            let mut list: Vec<i64> = found.map(|at| i64::from(*at) - i64::from(*offset)).collect();
                            list.sort_unstable();
                            (i64::from(*offset), list)
                        })
                        .collect();
                    let lists: Vec<(i64, &[i64])> = lists.iter().map(|(offset, list)| (*offset, list.as_slice())).collect();
                    if lists.iter().any(|(_, list)| list.is_empty()) { 0.0 } else { sloppy_freq(&lists, &repeats, i64::from(*slop)) }
                };
                let freqs = field.lengths.keys().map(|doc| (*doc, freq(*doc))).filter(|(_, freq)| *freq > 0.0);
                freqs.map(|(doc, freq)| (doc, scorer(doc, freq))).collect()
            }
            Query::Boolean(clauses) => self.boolean(clauses, 0, boost),
            Query::AtLeast(minimum, clauses) => self.boolean(clauses, *minimum, boost),
            Query::DisMax(queries, tie_breaker) => {
                let mut scores: BTreeMap<DocId, (f32, f64)> = BTreeMap::new();
                for (doc, score) in queries.iter().flat_map(|query| self.score(query, boost)) {
                    let (best, others) = scores.entry(doc).or_default();
                    *others += f64::from(score.min(*best));
                    *best = score.max(*best);
                }
                let total = |(doc, (best, others))| (doc, (f64::from(best) + others * f64::from(*tie_breaker)) as f32);
                scores.into_iter().map(total).collect()
            }
            Query::Exists(path) => constant(self.typed.get(path).into_iter().flatten().map(|entry| entry.0).collect()),
            Query::Embedded(path, query, aggregate) => {
                let mut scores: BTreeMap<DocId, Vec<f64>> = BTreeMap::new();
                for (doc, score) in self.score(query, boost) {
                    if self.parents.get(&doc).is_some_and(|(own, _)| own == path) {
                        self.ancestors(doc).for_each(|parent| scores.entry(parent).or_default().push(f64::from(score)));
                    }
                }
                scores.into_iter().map(|(doc, scores)| (doc, aggregate.of(&scores))).collect()
            }
            Query::Descendants(path, query) => {
                let ancestors = self.score(query, boost);
                let is_ancestor = |doc: &DocId| self.parents.get(doc).map(|(own, _)| own) == path.as_ref();
                let score = |doc| self.ancestors(doc).filter(is_ancestor).find_map(|doc| ancestors.get(&doc));
                self.parents.keys().filter_map(|doc| Some((*doc, *score(*doc)?))).collect()
            }
            Query::Boost(query, own) => self.score(query, own * boost),
            Query::Constant(query) => constant(self.score(query, 1.0).into_keys().collect()),
            Query::Function(query, expression) => {
                let valued = |(doc, score)| {
                    let value = expression.value(f64::from(score), &|path: &str| self.number(path, doc));
                    (doc, if value >= 0.0 { (value * f64::from(boost)) as f32 } else { 0.0 })
                };
                self.score(query, 1.0).into_iter().map(valued).collect()
            }
            Query::Typed(path, predicate) => {
                let mut scores = BTreeMap::new();
                for (doc, arity, value) in self.typed.get(path).into_iter().flatten() {
                    if let Some(score) = score_of(predicate, *arity, value, boost) {
                        let best = scores.entry(*doc).or_insert(score);
                        *best = score.max(*best);
                    }
                }
                scores
            }
            Query::Span(_) | Query::Graph(..) => unreachable!("not generated"),
        }
    }

    fn number(&self, path: &str, doc: DocId) -> Option<f64> {
        let own = self.typed.get(path)?.iter().filter(|(own, arity, _)| *own == doc && *arity == Arity::Single);
        own.filter_map(|(.., value)| value.number()).map(|(_, double)| double).next()
    }

    fn boolean(&self, clauses: &[(Occur, Query)], minimum: u32, boost: f32) -> BTreeMap<DocId, f32> {
        let found: Vec<(Occur, BTreeMap<DocId, f32>)> = clauses.iter().map(|(occur, query)| (*occur, self.score(query, boost))).collect();
        let of = |wanted: Occur| found.iter().filter(move |(occur, _)| *occur == wanted).map(|(_, scores)| scores);
        let required = || of(Occur::Must).chain(of(Occur::Filter));
        let minimum = minimum.max(u32::from(required().next().is_none()));
        let mut scores = BTreeMap::new();
        for doc in 0..self.docs.len() as u32 {
            let optional: Vec<f32> = of(Occur::Should).filter_map(|scores| scores.get(&doc).copied()).collect();
            let excluded = of(Occur::MustNot).any(|scores| scores.contains_key(&doc));
            if required().all(|scores| scores.contains_key(&doc)) && !excluded && optional.len() >= minimum as usize {
                let sum = |scores: Vec<f32>| scores.into_iter().fold(0.0, |sum, score| sum + f64::from(score)) as f32;
                let required = of(Occur::Must).map(|scores| scores[&doc]).collect();
                scores.insert(doc, sum(required) + sum(optional));
            }
        }
        scores
    }
}

type Texts = BTreeMap<(DocId, FieldName), (IndexOptions, Vec<crate::analysis::Token>)>;

fn score_of(predicate: &Predicate, arity: Arity, value: &Value, boost: f32) -> Option<f32> {
    use std::cmp::Ordering::{Greater, Less};
    let matched = match predicate {
        Predicate::Range(lower, upper) => within(value, lower, Greater) && within(value, upper, Less),
        Predicate::In(queries) => queries.iter().any(|query| match (value, query.number()) {
            (Value::Long(value), Some((long, _))) => *value == long,
            (Value::Double(value), Some((_, double))) => value.total_cmp(&double).is_eq(),
            _ => value == query,
        }),
        Predicate::Near(origin, pivot) => return nearness(arity, value, origin, *pivot).map(|near| (f64::from(boost) * near) as f32),
        _ => predicate.holds(value),
    };
    matched.then_some(boost)
}

mod tests {
    use std::ops::Bound;

    use super::*;

    /// A source of random numbers that gives the same ones on every run.
    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: u64) -> u64 {
            self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % limit
        }

        fn chance(&mut self, percent: u64) -> bool {
            self.below(100) < percent
        }

        /// Some words are in nearly every text, some in a few percent, and some are rare.
        fn word(&mut self) -> String {
            let group = [3, 12, 60, 900][self.below(4) as usize];
            format!("w{}", self.below(group))
        }

        fn text(&mut self) -> String {
            let words = 1 + self.below(25);
            (0..words).map(|_| self.word()).collect::<Vec<_>>().join(" ")
        }

        fn number(&mut self) -> Bson {
            match self.below(4) {
                0 => Bson::Int32(self.below(50) as i32 - 5),
                1 => Bson::Int64(self.below(50) as i64),
                _ => Bson::Double(self.below(500) as f64 / 10.0),
            }
        }

        fn document(&mut self, id: i32) -> Document {
            let mut document = doc! {"_id": id, "a": self.text()};
            if self.chance(30) {
                document.insert("b", vec![self.text(), self.text()]);
            }
            if self.chance(80) {
                document.insert("n", self.number());
            } else {
                document.insert("n", vec![self.number(), self.number(), Bson::Null]);
            }
            if self.chance(50) {
                document.insert("t", vec![self.word(), self.word()]);
            }
            if self.chance(30) {
                document.insert("d", bson::DateTime::from_millis(self.below(1000) as i64));
            }
            let items = (0..self.below(3)).map(|_| {
                let parts: Vec<Document> = (0..self.below(3)).map(|_| doc! {"y": self.word()}).collect();
                doc! {"x": self.text(), "n": self.number(), "c": parts}
            });
            let items: Vec<Document> = items.collect();
            document.insert("e", items);
            document
        }

        /// A query on the fields of root documents, or of the embedded documents at a path.
        fn query(&mut self, scope: &str, depth: u32) -> Query {
            let text = match scope {
                "" => ["a", "b"][self.below(2) as usize].to_owned(),
                "e.c." => "e.c.y".to_owned(),
                _ => format!("{scope}x"),
            };
            let field = FieldName::path(&text);
            let number = format!("{scope}n");
            let kinds = if depth == 0 { 9 } else { 17 };
            match self.below(kinds) {
                0..=2 => Query::term(&field, &self.word()),
                3 => Query::Terms(field, vec![self.word(), self.word(), "none".to_owned()], DocFreq(self.chance(30).then_some(3))),
                4 => {
                    let words = 1 + self.below(3) as u32;
                    let accepted = 1 + self.below(6) / 5;
                    let positions = (0..words).map(|at| (at, (0..accepted).map(|_| self.word()).collect())).collect();
                    Query::Phrase(field, positions, self.below(4) as u32)
                }
                5 => {
                    let prefix = format!("w{}", self.below(10));
                    let last = Automaton::one_of(&[(u32::from('0'), u32::from('4'))]);
                    let parts = [Automaton::word(&prefix), Automaton::any_word(), last];
                    Query::Matching(field, TermPattern::new(Automaton::concatenation(&parts).unwrap()).unwrap())
                }
                6 => {
                    let bounds = [self.below(50) as f64, self.below(50) as f64];
                    let upper = if self.chance(50) { Bound::Excluded(Value::Double(bounds[1])) } else { Bound::Unbounded };
                    Query::Typed(number, Predicate::Range(Bound::Included(Value::Long(bounds[0] as i64)), upper))
                }
                7 => match self.below(4) {
                    0 => Query::Typed("t".to_owned(), Predicate::In(vec![Value::Token(self.word()), Value::Token(self.word())])),
                    1 => Query::Typed(number, Predicate::In(vec![Value::Long(self.below(50) as i64), Value::Null, Value::Double(2.5)])),
                    2 => Query::Typed("d".to_owned(), Predicate::Near(Value::Date(300), 100.0)),
                    _ => Query::Typed(number, Predicate::Near(Value::Double(self.below(50) as f64), 3.0)),
                },
                8 => [Query::MatchAll, Query::Exists(text)][self.below(2) as usize].clone(),
                9..=12 => {
                    let kinds = [Occur::Should, Occur::Should, Occur::Must, Occur::Must, Occur::Filter, Occur::MustNot];
                    let same = self.chance(40).then(|| kinds[self.below(3) as usize]);
                    let clauses = 1 + if self.chance(10) { 12 } else { self.below(4) };
                    let clause = |_| (same.unwrap_or(kinds[self.below(6) as usize]), self.query(scope, depth - 1));
                    let clauses: Vec<_> = (0..clauses).map(clause).collect();
                    if self.chance(20) { Query::AtLeast(1 + self.below(3) as u32, clauses) } else { Query::Boolean(clauses) }
                }
                13 => Query::DisMax((0..1 + self.below(3)).map(|_| self.query(scope, depth - 1)).collect(), 0.3),
                14 => self.query(scope, depth - 1).boosted(1.0 + self.below(5) as f32 / 3.0),
                15 if self.chance(50) => self.query(scope, depth - 1).constant(),
                15 => Query::Function(Box::new(self.query(scope, depth - 1)), Expression::boost(number, 0.5)),
                _ => {
                    let aggregates = [Aggregate::Sum, Aggregate::Mean, Aggregate::Maximum, Aggregate::Minimum];
                    let aggregate = aggregates[self.below(4) as usize];
                    match scope {
                        "" if self.chance(50) => Query::Embedded("e".to_owned(), Box::new(self.query("e.", depth - 1)), aggregate),
                        "" => Query::Embedded("e.c".to_owned(), Box::new(self.query("e.c.", depth - 1)), aggregate),
                        "e." => Query::Descendants(None, Box::new(self.query("", depth - 1))),
                        _ => Query::Descendants(Some("e".to_owned()), Box::new(self.query("e.", depth - 1))),
                    }
                }
            }
        }
    }

    fn definition() -> Document {
        let string = doc! {"type": "string"};
        let parts = doc! {"type": "embeddedDocuments", "fields": {"y": &string}};
        let number = doc! {"type": "number"};
        let stable = doc! {"type": "string", "similarity": {"type": "stableTfl"}};
        let items = doc! {"type": "embeddedDocuments", "fields": {"x": stable, "n": &number, "c": parts}};
        // The reference is filled from the sources, so the index keeps them whole.
        doc! {"storedSource": true, "mappings": {"fields": {
            "a": &string, "b": {"type": "string", "indexOptions": "docs", "similarity": {"type": "boolean"}}, "n": {"type": "number", "representation": "int64"},
            "t": {"type": "token"}, "d": {"type": "date"}, "e": items,
        }}}
    }

    fn bits(matches: &[(DocId, f32)]) -> Vec<(DocId, u32)> {
        matches.iter().map(|(doc, score)| (*doc, score.to_bits())).collect()
    }

    fn assert_same(engine: &Engine, reference: &Reference, random: &mut Random, queries: u64) {
        for number in 0..queries {
            let scope = [None, None, Some("e"), Some("e.c")][random.below(4) as usize];
            let query = random.query(&scope.map_or_else(String::new, |scope| format!("{scope}.")), 3);
            let mut expected = reference.run(&query, scope);
            assert_eq!(bits(&query.clone().run_in(engine, scope)), bits(&expected), "query {number} in {scope:?}: {query:?}");
            expected.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
            for limit in [1, 10, 1 + random.below(3000) as usize] {
                let top = query.clone().top(engine, scope, None, limit, usize::MAX);
                assert_eq!(top.count, expected.len(), "query {number}: {query:?}");
                // Hits that come after one of the matches.
                let from = random.below(expected.len() as u64 + 1) as usize;
                if let Some((doc, score)) = expected.get(from) {
                    let rest = query.clone().top(engine, scope, Some((*score, *doc)), limit, usize::MAX);
                    let expected = &expected[from + 1..expected.len().min(from + 1 + limit)];
                    assert_eq!((rest.count, bits(&rest.hits)), (top.count, bits(expected)), "after {from} of query {number}: {query:?}");
                }
                // Counting stops at enough matches; the hits stay the same.
                let enough = random.below(expected.len() as u64 + 2) as usize;
                let some = query.clone().top(engine, scope, None, limit, enough);
                assert!(some.count >= enough.min(expected.len()) && some.count <= expected.len(), "{enough} of query {number}: {query:?}");
                assert_eq!(bits(&some.hits), bits(&top.hits), "the best {limit} counting {enough} of query {number}: {query:?}");
                let expected = &expected[..limit.min(expected.len())];
                assert_eq!(bits(&top.hits), bits(expected), "the best {limit} of query {number}: {query:?}");
            }
        }
    }

    fn merge_all(engine: &mut Engine) {
        while let Some(merge) = engine.next_merge() {
            engine.install(merge.run());
        }
    }

    /// The reference for the documents that the engine still has, deleted ones too: those count in
    /// the statistics until their segment is merged, or has no others left.
    fn reference_of(engine: &Engine) -> Reference {
        let mut reference = Reference::new(&definition());
        for part in &engine.parts {
            for doc in window::slots(&part.segment.roots) {
                reference.upsert(&part.segment.sources.document(window::narrow(doc)).unwrap());
                if window::contains(&part.deleted, doc) {
                    reference.delete(&part.segment.ids.get(doc).unwrap());
                }
            }
        }
        reference
    }

    /// Documents in segments of any size, some changed or deleted later, with merges between.
    fn indexed(random: &mut Random, documents: i32, changes: i32) -> (Engine, Reference) {
        let mut engine = Engine::new("default", &definition());
        // The documents that are not deleted, in the order of their last change.
        let mut live: Vec<Document> = Vec::new();
        let forget = |live: &mut Vec<Document>, id: i32| live.retain(|own| own.get_i32("_id").unwrap() != id);
        let mut next = 0;
        while next < documents {
            let size = 1 + if random.chance(50) { random.below(20) } else { random.below(1500) } as i32;
            let batch: Vec<Document> = (next..documents.min(next + size)).map(|id| random.document(id)).collect();
            next += size;
            live.extend(batch.iter().cloned());
            let segments = batch.chunks(700).map(|documents| engine.analyze(documents)).collect();
            engine.merge(segments);
            let merge = engine.next_merge().filter(|_| random.chance(70)).map(|merge| merge.run());
            for _ in 0..changes {
                let id = random.below(next as u64) as i32;
                if random.chance(50) {
                    let document = random.document(id);
                    forget(&mut live, id);
                    live.push(document.clone());
                    engine.merge(vec![engine.analyze([&document])]);
                } else {
                    forget(&mut live, id);
                    engine.delete(&Bson::Int32(id));
                }
            }
            merge.into_iter().for_each(|merge| drop(engine.install(merge)));
        }
        let indexed = engine.parts.iter().flat_map(|part| {
            let live = window::slots(&part.segment.roots).map(window::narrow).filter(|doc| part.is_live(*doc));
            live.map(|doc| part.segment.sources.document(doc).unwrap()).collect::<Vec<_>>()
        });
        assert!(indexed.eq(live));
        let reference = reference_of(&engine);
        (engine, reference)
    }

    #[rstest::rstest]
    fn a_query_finds_and_scores_what_the_reference_does(#[values(1, 2, 3, 4)] seed: u64, #[values(60, 6000)] documents: i32) {
        let mut random = Random(seed);
        let (engine, reference) = indexed(&mut random, documents, 5);
        assert_same(&engine, &reference, &mut random, if documents > 1000 { 150 } else { 5000 });
    }

    #[test]
    fn many_deleted_documents_leave_the_statistics_when_segments_merge() {
        let mut random = Random(9);
        let (mut engine, mut reference) = (Engine::new("default", &definition()), Reference::new(&definition()));
        let documents: Vec<Document> = (0..5000).map(|id| random.document(id)).collect();
        engine.merge(documents.chunks(600).map(|documents| engine.analyze(documents)).collect());
        for document in &documents {
            if document.get_i32("_id").unwrap() % 3 == 0 {
                engine.delete(document.get("_id").unwrap());
            } else {
                reference.upsert(document);
            }
        }
        merge_all(&mut engine);
        assert_eq!(engine.num_docs(), 3333);
        assert_same(&engine, &reference, &mut random, 40);
    }

    #[test]
    fn a_snapshot_does_not_see_later_changes() {
        let mut random = Random(5);
        let (mut engine, reference) = indexed(&mut random, 500, 0);
        let snapshot = engine.snapshot();
        (0..400).for_each(|id| engine.delete(&Bson::Int32(id)));
        engine.upsert(&doc! {"_id": 1, "a": "w1"});
        assert_same(&snapshot, &reference, &mut random, 100);
    }
}
