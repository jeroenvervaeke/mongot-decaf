//! `sort`: order the matches by field values and by score (`index/query/sort`,
//! `index/lucene/query/sort`). Values of different BSON types order by their MQL type bracket.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeMap;

use bson::{Bson, Document};
use serde::{Deserialize, Deserializer, de};

use super::Hit;
use crate::bsonx::{self, Context, Parsed};
use crate::engine::{DocId, Engine, FieldType, Matches, Reader, Value, mql_order};
use crate::query::embedded::Scope;
use crate::query::is_child;

/// Where documents without a value go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
enum NoData {
    Lowest,
    Highest,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Meta {
    SearchScore,
}

/// The options of one sort field, when they are given as a document.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Options {
    #[serde(default, deserialize_with = "order")]
    order: Option<i32>,
    #[serde(rename = "$meta")]
    meta: Option<Meta>,
    no_data: Option<NoData>,
    embedded_document: Option<RawScope>,
}

/// `EmbeddedSortScope`: the operator is only read when the sort runs, as in the reference.
#[derive(Debug, Deserialize)]
struct RawScope {
    path: String,
    #[serde(deserialize_with = "bsonx::document")]
    operator: Document,
}

/// 1 or -1, from any number: a fraction is cut off first (`SortOrder.java:33`).
fn order<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<i32>, D::Error> {
    #[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "Java's Number.intValue")]
    let order = f64::deserialize(deserializer)? as i32;
    matches!(order, 1 | -1).then_some(Some(order)).ok_or_else(|| de::Error::custom("sort order must be 1 or -1"))
}

#[derive(Debug)]
struct Key {
    /// The path of a field; `None` sorts by score.
    path: Option<String>,
    ascending: bool,
    no_data: NoData,
    scope: Option<RawScope>,
}

/// `sort`, or the older `sortBetaV1`, which sorts on types of its own and shows no sort values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    Sort,
    BetaV1,
}

#[derive(Debug)]
pub struct Sort {
    keys: Vec<Key>,
    pub version: Version,
}

impl Sort {
    /// The order of a query without a sort: best score first.
    pub fn relevance() -> Self {
        Self { keys: vec![Key { path: None, ascending: false, no_data: NoData::Lowest, scope: None }], version: Version::Sort }
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// 1 for an ascending key and -1 for a descending one.
    pub fn directions(&self) -> impl Iterator<Item = i32> {
        self.keys.iter().map(|key| if key.ascending { 1 } else { -1 })
    }

    pub fn uses_score(&self) -> bool {
        self.keys.iter().any(|key| key.path.is_none())
    }

    /// Per key, whether it sorts by score.
    pub fn score_keys(&self) -> impl Iterator<Item = bool> {
        self.keys.iter().map(|key| key.path.is_none())
    }

    /// Per key, whether the reference sorts by a nullness field before it, which its tokens then
    /// hold too (`LuceneSortFactory.expandWithNullnessFields`). That is when the paths of the keys
    /// begin the paths of the index sort, and the index sort gave the key's path a nullness field,
    /// which it does for a path whose one sortable type is an int64 number or a date
    /// (`LuceneIndexSortFactory`).
    pub fn nullness_keys(&self, engine: &Engine) -> Vec<bool> {
        let index = engine.definition().get("sort").and_then(|sort| Self::parse(&Context::root(), sort, Version::Sort).ok());
        let Some(index) = index.filter(|index| {
            self.keys.len() <= index.keys.len() && self.keys.iter().zip(&index.keys).all(|(own, other)| own.path == other.path)
        }) else {
            return vec![false; self.keys.len()];
        };
        let has_nullness = |path: &str| {
            let mut types = Self::types(engine, path);
            let one = types.next().filter(|_| types.next().is_none());
            matches!(one, Some(FieldType::Date)) || matches!(one, Some(FieldType::Number(number)) if number.is_int64())
        };
        let indexed = |path: &str| index.keys.iter().any(|key| key.path.as_deref() == Some(path) && has_nullness(path));
        self.keys.iter().map(|key| key.scope.is_none() && key.path.as_deref().is_some_and(indexed)).collect()
    }

    /// The path of a key that reads its values from embedded documents.
    pub fn scoped_path(&self) -> Option<&str> {
        self.keys.iter().find(|key| key.scope.is_some())?.path.as_deref()
    }

    /// Whether an index in the order of `index` is in this order too, by its first keys
    /// (`IndexSortUtils.usesIndexSort`). `same_types` says whether a path has the values that its
    /// index sort is made for.
    pub fn starts(&self, index: &Self, same_types: impl Fn(&str) -> bool) -> bool {
        let follows = |(own, other): (&Key, &Key)| {
            let same = (own.ascending, own.no_data) == (other.ascending, other.no_data) && own.path == other.path;
            same && own.scope.is_none() && own.path.as_deref().is_some_and(&same_types)
        };
        self.keys.len() <= index.keys.len() && self.keys.iter().zip(&index.keys).all(follows)
    }

    /// The types of a path that a sort can read.
    pub fn types<'e>(engine: &'e Engine, path: &str) -> impl Iterator<Item = &'e FieldType> {
        engine.types(path, None).iter().filter(|kind| is_sortable(kind))
    }

    /// Reads a `sort` or `sortBetaV1` document.
    pub fn parse(context: &Context, value: &Bson, version: Version) -> Parsed<Self> {
        let Bson::Document(fields) = value else {
            return Err(context.unexpected_type("document", value));
        };
        if fields.is_empty() {
            return Err(context.error("Sort spec must have at least one sort field defined"));
        }
        let key = |(path, value): (&String, &Bson)| {
            let options: Options = match value {
                Bson::Document(_) => bsonx::with_value(context, value)?,
                Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) => {
                    bsonx::with_value(context, &Bson::Document(bson::doc! {"order": value}))
                        .map_err(|_e| context.error("sort order must be 1 or -1"))?
                }
                _ => return Err(context.error("must be a Expected number or document")),
            };
            let meta = options.meta.is_some();
            let problem = match (&options, meta) {
                (Options { no_data: Some(_), .. }, true) => "at most one of [$meta, noData] may be present",
                (Options { embedded_document: Some(_), .. }, true) => "at most one of [$meta, embeddedDocument] may be present",
                (Options { order: None, .. }, false) => "\"order\" is required",
                (_, true) if version == Version::BetaV1 => "Sort on meta fields is not supported in sortBetaV1",
                _ => "",
            };
            if !problem.is_empty() {
                return Err(context.error(problem));
            }
            if let Some(scope) = options.embedded_document.as_ref().filter(|scope| !is_child(path, &scope.path)) {
                return Err(context.child(path).error(format!("must be a child of embeddedDocument.path \"{}\"", scope.path)));
            }
            Ok(Key {
                path: (!meta).then(|| path.clone()),
                ascending: options.order.unwrap_or(-1) == 1,
                no_data: options.no_data.unwrap_or(NoData::Lowest),
                scope: options.embedded_document,
            })
        };
        Ok(Self { keys: fields.iter().map(key).collect::<Parsed<_>>()?, version })
    }

    /// The first `limit` of the matches in the order of the sort, each with its sort values.
    /// `reversed` turns every key around, as `searchBefore` does. Matches with equal values stay
    /// in document order. Only those that `keep` wants count, given their sort values.
    pub fn first(
        &self,
        engine: &Engine,
        root: Option<&str>,
        matches: &Matches,
        reversed: bool,
        keep: impl Fn(DocId, &[Cell<'_>]) -> bool,
        limit: usize,
    ) -> Result<Vec<Hit>, String> {
        let sources: Vec<Source> = self.keys.iter().map(|key| key.source(engine, root, self.version)).collect::<Result<_, _>>()?;
        Ok(match self.first_by_keys(&sources, matches, reversed, &keep, limit) {
            Some(hits) => hits,
            None => self.first_by_cells(&sources, matches, reversed, &keep, limit),
        })
    }

    /// [`Sort::first`] with the sort values of every match.
    fn first_by_cells(
        &self,
        sources: &[Source<'_>],
        matches: &Matches,
        reversed: bool,
        keep: &impl Fn(DocId, &[Cell<'_>]) -> bool,
        limit: usize,
    ) -> Vec<Hit> {
        let width = self.keys.len();
        let mut cells = Vec::with_capacity(matches.len() * width);
        for (doc, score) in matches {
            cells.extend(self.keys.iter().zip(sources).map(|(key, source)| key.cell(source, *doc, *score)));
        }
        let of = |row: usize| cells.get(row * width..(row + 1) * width).unwrap_or_default();
        let by_value = |a: &usize, b: &usize| self.compare(of(*a), of(*b), reversed).then(a.cmp(b));
        let mut rows: Vec<usize> = matches.iter().enumerate().filter(|(row, (doc, _))| keep(*doc, of(*row))).map(|(row, _)| row).collect();
        if limit < rows.len() {
            rows.select_nth_unstable_by(limit, by_value);
            rows.truncate(limit);
        }
        rows.sort_unstable_by(by_value);
        let hit = |row: usize| {
            let (doc, score) = *matches.get(row)?;
            Some(Hit { doc, score, sort_values: of(row).iter().map(Bson::from).collect() })
        };
        rows.into_iter().filter_map(hit).collect()
    }

    /// How two rows of sort values order.
    pub fn compare(&self, a: &[Cell<'_>], b: &[Cell<'_>], reversed: bool) -> Ordering {
        let keys = self.keys.iter().zip(a.iter().zip(b));
        let mut orders = keys.map(|(key, (a, b))| if key.ascending != reversed { a.compare(b) } else { b.compare(a) });
        orders.find(|order| order.is_ne()).unwrap_or(Ordering::Equal)
    }
}

/// What a document sorts by.
#[derive(Debug, Clone)]
pub enum Cell<'a> {
    Lowest,
    Highest,
    Value(Cow<'a, Value>),
}

impl From<&Bson> for Cell<'_> {
    fn from(value: &Bson) -> Self {
        match (value, Value::of(value)) {
            (Bson::MaxKey, _) => Self::Highest,
            (_, None | Some(Value::Null)) => Self::Lowest,
            (_, Some(value)) => Self::Value(Cow::Owned(value)),
        }
    }
}

impl From<&Cell<'_>> for Bson {
    fn from(cell: &Cell<'_>) -> Self {
        match cell {
            Cell::Lowest => Self::MinKey,
            Cell::Highest => Self::MaxKey,
            Cell::Value(value) => value.as_ref().into(),
        }
    }
}

impl Cell<'_> {
    pub fn compare(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Value(a), Self::Value(b)) => mql_order(a, b),
            (Self::Lowest, Self::Lowest) | (Self::Highest, Self::Highest) => Ordering::Equal,
            (Self::Lowest, _) | (_, Self::Highest) => Ordering::Less,
            _ => Ordering::Greater,
        }
    }
}

/// Where the values of a sort key come from.
enum Source<'e> {
    Score,
    Column {
        values: Reader<'e>,
        /// Whether a null is a value, the lowest or highest one, next to the other values of a
        /// document. The comparators of a single number, date or token type under a scope skip it.
        nulls: bool,
        /// The embedded documents to read per root document, for a key with a scope.
        children: Option<BTreeMap<DocId, Vec<DocId>>>,
    },
}

impl Key {
    /// Checks that the field is indexed as a sortable type (`LuceneSortFactory.validate`,
    /// `LuceneSearchQueryFactoryDistributor.buildScopedSortOverrides`).
    fn source<'e>(&self, engine: &'e Engine, root: Option<&str>, version: Version) -> Result<Source<'e>, String> {
        let Some(path) = &self.path else {
            return Ok(Source::Score);
        };
        let scope = self.scope.as_ref();
        if let Some(RawScope { path, .. }) = scope.filter(|scope| !engine.is_embedded(&scope.path)) {
            return Err(format!("Sort scope '{path}' must be indexed as embeddedDocuments"));
        }
        let types = engine.types(path, scope.map_or(root, |scope| Some(&scope.path)));
        let sortable = |kind: &&FieldType| match version {
            Version::Sort => is_sortable(kind),
            Version::BetaV1 => {
                matches!(kind, FieldType::SortableStringBetaV1 | FieldType::SortableNumberBetaV1 | FieldType::SortableDateBetaV1)
            }
        };
        let sortable: Vec<&FieldType> = types.iter().filter(sortable).collect();
        // With a `returnScope` on dynamic embedded documents, even a path outside them is fine.
        let is_dynamic = |root: &str| !engine.types(&format!("{root}.$"), Some(root)).is_empty();
        let is_known = || !types.is_empty() || root.is_some_and(is_dynamic);
        if sortable.is_empty() && scope.is_none() && version == Version::Sort && is_known() {
            // A field of any other type is sorted as if no document had a value (`indexesNulls`).
            return Ok(Source::Column { values: engine.reader(""), nulls: true, children: None });
        }
        let (Some(first), scope) = (sortable.first(), scope) else {
            return Err(match scope {
                Some(scope) => format!(
                    "embeddedDocument-scoped sort supports number, date, token, boolean, uuid, and objectId; field '{path}' is not indexed as sortable under scope '{}'",
                    scope.path
                ),
                None => match root {
                    Some(root) => format!("Field {path} under return scope {root} is not indexed as sortable"),
                    None => format!("{path} is not indexed as sortable"),
                },
            });
        };
        let skips_nulls = matches!(sortable.as_slice(), [FieldType::Number(_) | FieldType::Date | FieldType::Token(_)]) && scope.is_some();
        let children = scope.map(|scope| scope.children(engine, path)).transpose()?;
        Ok(Source::Column { values: engine.reader(&first.column(path)), nulls: !skips_nulls, children })
    }

    /// The value the document sorts by: the smallest of its values in an ascending sort, the
    /// largest in a descending one, also when `searchBefore` reverses the order, and the
    /// `noData` end of the order when it has none.
    fn cell<'e>(&self, source: &Source<'e>, doc: DocId, score: f32) -> Cell<'e> {
        let Source::Column { values, nulls, children } = source else {
            return Cell::Value(Cow::Owned(Value::Double(f64::from(score))));
        };
        let own = [doc];
        let docs = match children {
            Some(children) => children.get(&doc).map_or(&[][..], Vec::as_slice),
            None => &own,
        };
        let no_data = if self.no_data == NoData::Lowest { Cell::Lowest } else { Cell::Highest };
        let cells = docs.iter().flat_map(|doc| values.values(*doc)).filter_map(|value| match value.as_ref() {
            Value::Null => nulls.then(|| no_data.clone()),
            _ => Some(Cell::Value(value)),
        });
        let chosen = if self.ascending { cells.min_by(Cell::compare) } else { cells.max_by(Cell::compare) };
        chosen.unwrap_or(no_data)
    }
}

impl RawScope {
    /// The embedded documents that the scope of the sort key `field` selects.
    fn children(&self, engine: &Engine, field: &str) -> Result<BTreeMap<DocId, Vec<DocId>>, String> {
        let document = bson::doc! {"path": &self.path, "operator": &self.operator};
        let scope = bsonx::from_document::<Scope>(&Context::root(), &document).map_err(|e| e.to_string());
        let scope = scope.and_then(|scope| scope.validate().map(|()| scope));
        scope.map_err(|e| format!("Could not parse embeddedDocument scope for sort field '{field}': {e}"))?.children(engine)
    }
}

fn is_sortable(kind: &FieldType) -> bool {
    matches!(
        kind,
        FieldType::Number(_) | FieldType::Date | FieldType::Token(_) | FieldType::Boolean | FieldType::Uuid | FieldType::ObjectId
    )
}

mod keyed;
#[cfg(test)]
mod tests;
