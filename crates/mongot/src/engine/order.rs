//! `sort` of an index definition: the order in which a segment keeps its documents, and with that
//! the order of hits with equal scores.

use std::cmp::Ordering;

use bson::Document;

use super::mappings::{Definition, leaves};
use super::typed::{Arity, Value, mql_order};
use crate::definition::{NoData, Sort};

/// The keys of the order, most significant first.
#[derive(Debug)]
pub struct Order(Vec<Key>);

#[derive(Debug)]
struct Key {
    path: String,
    ascending: bool,
    no_data: End,
}

/// Where a document without a value goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum End {
    Lowest,
    Highest,
}

/// What a document sorts by: per key a value, or where it goes without one.
pub type Place = Vec<Result<Value, End>>;

impl From<&Sort> for Order {
    fn from(sort: &Sort) -> Self {
        let key = |(path, options): (&String, &crate::definition::SortOptions)| Key {
            path: path.clone(),
            ascending: options.order.as_ref().is_none_or(|order| order.0 > 0.0),
            no_data: if matches!(options.no_data, Some(NoData::Highest)) { End::Highest } else { End::Lowest },
        };
        Self(sort.0.iter().map(key).collect())
    }
}

impl Order {
    /// The lowest value of the document per ascending key, and the highest per descending one.
    pub fn place(&self, definition: &Definition, document: &Document) -> Place {
        let leaves = leaves(document);
        let of_key = |key: &Key| {
            let values = leaves.iter().filter(|(path, _)| *path == key.path).filter_map(|(_, value)| Value::of(value));
            let types = definition.types(&key.path);
            let indexed = values.filter_map(|value| types.iter().find_map(|kind| value.clone().indexed(kind, &key.path, Arity::Single)));
            let cells = indexed.map(|value| if value == Value::Null { Err(key.no_data) } else { Ok(value.for_sorting()) });
            let chosen = if key.ascending { cells.min_by(compare) } else { cells.max_by(compare) };
            chosen.unwrap_or(Err(key.no_data))
        };
        self.0.iter().map(of_key).collect()
    }

    /// Whether the documents are ordered by their values at `path`.
    pub fn has_key(&self, path: &str) -> bool {
        self.0.iter().any(|key| key.path == path)
    }

    pub fn compare(&self, a: &Place, b: &Place) -> Ordering {
        let orders = self.0.iter().zip(a.iter().zip(b)).map(|(key, (a, b))| if key.ascending { compare(a, b) } else { compare(b, a) });
        orders.fold(Ordering::Equal, Ordering::then)
    }
}

fn compare(a: &Result<Value, End>, b: &Result<Value, End>) -> Ordering {
    match (a, b) {
        (Ok(a), Ok(b)) => mql_order(a, b),
        (Err(a), Err(b)) => a.cmp(b),
        (Err(End::Lowest), Ok(_)) | (Ok(_), Err(End::Highest)) => Ordering::Less,
        _ => Ordering::Greater,
    }
}

#[cfg(test)]
mod tests {
    use bson::{Bson, doc};

    use crate::engine::{Engine, Query};

    fn ids(engine: &Engine) -> Vec<i32> {
        Query::MatchAll.run(engine).into_iter().filter_map(|(doc, _)| engine.id_of(doc)?.as_i32()).collect()
    }

    /// The documents come in segments that are merged later, with embedded documents between.
    #[test]
    fn equal_scores_are_in_the_order_of_the_index_sort() {
        let fields = doc! {"n": {"type": "number"}, "t": {"type": "string"}, "e": {"type": "embeddedDocuments", "dynamic": true}};
        let sort = doc! {"n": {"order": -1, "noData": "highest"}};
        let mut engine = Engine::new("default", &doc! {"mappings": {"fields": &fields}, "sort": sort});
        let mut unsorted = Engine::new("default", &doc! {"mappings": {"fields": fields}});
        let documents: Vec<_> = (0..3000_i32)
            .map(|id| {
                let n = if id % 100 == 7 { Bson::Null } else { Bson::Int32((id * 7919) % 1000) };
                doc! {"_id": id, "n": n, "t": format!("w{} w{} common", id % 5, id % 7), "e": [{"x": format!("w{}", id % 3)}]}
            })
            .collect();
        for batch in documents.chunks(400) {
            engine.merge(vec![engine.analyze(batch)]);
            unsorted.merge(vec![unsorted.analyze(batch)]);
        }
        let first = ids(&engine);
        assert_eq!(first[0] % 100, 7);
        while let Some(merge) = engine.next_merge() {
            engine.install(merge.run());
        }
        let key = |id: &i32| if id % 100 == 7 { i32::MIN } else { -((id * 7919) % 1000) };
        let place: std::collections::HashMap<i32, usize> = first.iter().enumerate().map(|(at, id)| (*id, at)).collect();
        let mut expected = first.clone();
        expected.sort_by_key(|id| (key(id), place[id]));
        assert_eq!(ids(&engine), expected);
        // The merged segment finds and scores what another order does.
        for query in [Query::term(&crate::engine::FieldName::path("t"), "w3"), Query::term(&crate::engine::FieldName::path("t"), "common")]
        {
            let found = |engine: &Engine| {
                let mut found: Vec<(i32, u32)> = query
                    .clone()
                    .run(engine)
                    .iter()
                    .map(|(doc, score)| (engine.id_of(*doc).unwrap().as_i32().unwrap(), score.to_bits()))
                    .collect();
                found.sort_unstable();
                found
            };
            assert_eq!(found(&engine), found(&unsorted));
        }
        let phrase = vec![(0, vec!["w3".to_owned()]), (1, vec!["w1".to_owned()])];
        let phrase = Query::Phrase(crate::engine::FieldName::path("t"), phrase, 0);
        assert_eq!(phrase.clone().run(&engine).len(), phrase.run(&unsorted).len());
        let child = Query::Embedded("e".into(), Box::new(Query::term(&crate::engine::FieldName::path("e.x"), "w1")), Default::default());
        let parents = child.run(&engine);
        assert_eq!(parents.len(), 1000);
        assert!(parents.iter().all(|(doc, _)| engine.id_of(*doc).unwrap().as_i32().unwrap() % 3 == 1));
        assert!(parents.iter().all(|(doc, _)| engine.element(doc + 1).unwrap() == doc! {"x": "w1"}));
    }
}
