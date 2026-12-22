//! `searchAfter` and `searchBefore`: continue a result list from the position a sequence token
//! names (`index/query/sort/SequenceToken`).

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use std::cmp::Ordering;

use bson::Bson;
use prost::Message as _;

use super::Hit;
use super::sort::{Cell, Sort};
use crate::bsonx::{Context, Parsed};
use crate::engine::{DocId, Engine};
use proto::ProtoValue;

mod proto;

/// Which side of the token's position the results come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    After,
    Before,
}

/// A sequence token: the document a result is, and the values it was ordered by.
#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    doc_id: DocId,
    score: f32,
    fields: Vec<Bson>,
    id: Option<Bson>,
}

/// How the results of a query are ordered, which decides what their tokens hold.
#[derive(Debug, Clone, Copy)]
pub enum Order<'s> {
    /// By score, best first (a Lucene `ScoreDoc`): the token holds the score.
    Relevance,
    /// By the keys of a sort (a `FieldDoc`), also the reversed relevance of `searchBefore`: the
    /// token holds the sort values, with a nullness value before those of the keys flagged in
    /// `Sort::nullness_keys`.
    Fields(&'s Sort, &'s [bool]),
}

impl Token {
    /// `SequenceToken.toBson`.
    pub fn of(hit: &Hit, id: &Bson, order: Order<'_>) -> String {
        let (score, fields) = match order {
            Order::Relevance => (hit.score, Vec::new()),
            Order::Fields(sort, nullness) => {
                let keys = hit.sort_values.iter().zip(sort.score_keys()).zip(flags(nullness));
                let fields = keys.flat_map(|((value, is_score), has_nullness)| {
                    let field = if is_score { Some(score_field(hit.score)) } else { ProtoValue::of(value) };
                    [has_nullness.then(|| ProtoValue::of(&nullness_value(value))).flatten(), field]
                });
                (0.0, fields.flatten().map(|value| value.encode_to_vec()).collect())
            }
        };
        let doc_id = i32::try_from(hit.doc).unwrap_or(i32::MAX);
        let wire = Wire { doc_id, score, fields, id: ProtoValue::of(id).map(|value| value.encode_to_vec()) };
        STANDARD.encode(wire.encode_to_vec())
    }

    /// `SequenceToken.of`: a token that is no protobuf is malformed; one whose values do not
    /// convert to BSON, or that names a negative document or score, has an invalid component.
    pub fn parse(context: &Context, token: &str) -> Parsed<Self> {
        let malformed = || context.error("Invalid format for token value");
        let bytes = STANDARD.decode(token).map_err(|_e| malformed())?;
        let wire = Wire::decode(bytes.as_slice()).map_err(|_e| malformed())?;
        let invalid = || context.error("Invalid token component");
        let value = |bytes: &Vec<u8>| ProtoValue::read(bytes).ok_or_else(malformed)?.ok_or_else(invalid);
        let fields = wire.fields.iter().map(|bytes| value(bytes).map(from_score_field)).collect::<Result<_, _>>()?;
        let id = wire.id.as_ref().map(value).transpose()?;
        let doc_id = u32::try_from(wire.doc_id).map_err(|_e| invalid())?;
        if wire.score < 0.0 {
            return Err(invalid());
        }
        Ok(Self { doc_id, score: wire.score, fields, id })
    }

    /// Where to continue in the order of `sort` with the nullness fields of `nullness`, or why
    /// the token is of another query.
    pub fn position(&self, sort: &Sort, nullness: &[bool]) -> Result<Position, String> {
        let extra = flags(nullness).take(sort.len()).filter(|has| *has).count();
        let (keys, held) = (sort.len() + extra, self.fields.len().max(1));
        if held != keys {
            return Err(format!(
                "Sequence token is incompatible with sort specification: expected {keys} sort fields but token contains {held}"
            ));
        }
        let score = [Bson::Double(f64::from(self.score))];
        let mut fields = self.fields.iter();
        let own: Vec<Bson> = flags(nullness).take(sort.len()).filter_map(|has| fields.nth(usize::from(has)).cloned()).collect();
        let values = if self.fields.is_empty() { &score[..] } else { &own };
        let cells = values.iter().map(Cell::from).collect();
        // A token of the reversed relevance holds its score as a sort value.
        let held_score = sort.score_keys().zip(values).find_map(|(is_score, value)| value.as_f64().filter(|_| is_score));
        let score = held_score.map_or(self.score, narrow);
        Ok(Position { cells, score, doc: self.doc_id, id: self.id.clone() })
    }
}

/// `ProtoSequenceToken` (`src/proto/bson/sequence-token.proto`), with the values left as bytes
/// so that one that does not decode is an invalid component, as in the reference.
#[derive(Clone, PartialEq, prost::Message)]
struct Wire {
    #[prost(int32, tag = "1")]
    doc_id: i32,
    #[prost(float, tag = "2")]
    score: f32,
    #[prost(bytes = "vec", repeated, tag = "3")]
    fields: Vec<Vec<u8>>,
    #[prost(bytes = "vec", optional, tag = "4")]
    id: Option<Vec<u8>>,
}

/// The flags of `nullness`, then false for the keys it does not cover.
fn flags(nullness: &[bool]) -> impl Iterator<Item = bool> + '_ {
    nullness.iter().copied().chain(std::iter::repeat(false))
}

/// `MqlNullnessSortField`: 0 for a document with a value, and the missing value of the key, the
/// lowest or highest, for one without.
fn nullness_value(value: &Bson) -> Bson {
    match value {
        Bson::MinKey | Bson::MaxKey => value.clone(),
        _ => Bson::Int64(0),
    }
}

/// A score as a sort value: `ProtoConverter` has no float, so the reference writes its bits as
/// an int32, and reads every int32 sort value back as a score.
fn score_field(score: f32) -> ProtoValue {
    ProtoValue::of(&Bson::Int32(score.to_bits().cast_signed())).unwrap_or_default()
}

fn from_score_field(value: Bson) -> Bson {
    match value {
        Bson::Int32(bits) => Bson::Double(f64::from(f32::from_bits(bits.cast_unsigned()))),
        other => other,
    }
}

/// A score read back from a sort value, which was a float before.
#[expect(clippy::cast_possible_truncation, reason = "the value is the f64 of an f32 score")]
fn narrow(score: f64) -> f32 {
    score as f32
}

/// The place of a result in the order of a sort.
pub struct Position {
    cells: Vec<Cell<'static>>,
    pub score: f32,
    pub doc: DocId,
    id: Option<Bson>,
}

impl Position {
    /// Whether a document comes after the position.
    pub fn precedes(&self, sort: &Sort, reversed: bool, doc: DocId, cells: &[Cell<'_>]) -> bool {
        sort.compare(cells, &self.cells, reversed).then(doc.cmp(&self.doc)) == Ordering::Greater
    }

    /// Whether a document is the one at the position. A changed document gets a new place in the
    /// index, and must not show twice.
    pub fn is_at(&self, engine: &Engine, doc: DocId) -> bool {
        engine.id_of(engine.root_of(doc)) == self.id.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use bson::{Document, doc};

    use super::*;
    use crate::features::sort::Version;

    #[rstest]
    #[case("not a token!", "\"searchAfter\" Invalid format for token value")]
    #[case("asdf", "\"searchAfter\" Invalid format for token value")]
    // A sort value of the wrong wire type, and empty values: the reference reads nothing to convert.
    #[case("CAEVAACAPxoFFQAAgD8iAggB", "\"searchAfter\" Invalid token component")]
    #[case("GgA=", "\"searchAfter\" Invalid token component")]
    #[case("IgA=", "\"searchAfter\" Invalid token component")]
    // A token of an earlier version of this mongot, with BSON documents as values.
    #[case("Fcwp0T4aCAgAAAD/dgAAIgwMAAAAEHYAAAAAAAA=", "\"searchAfter\" Invalid format for token value")]
    #[case("CAEVAACAvw==", "\"searchAfter\" Invalid token component")]
    #[case("CP///////////wEVAACAPw==", "\"searchAfter\" Invalid token component")]
    fn rejects_a_malformed_token(#[case] token: &str, #[case] message: &str) {
        let error = Token::parse(&Context::root().child("searchAfter"), token).unwrap_err();
        assert_eq!(error.to_string(), message);
    }

    // The tokens are what `SequenceToken.toBson` of the reference writes for document 4, id 48.
    #[rstest]
    // The score a token gives back is the one it holds: none for a sort without a score key.
    #[case(None, 1.0, vec![], "CAQVAACAPyICEGA=", 1.0)]
    #[case(Some(doc! {}), 1.0, vec![Bson::Double(1.0)], "CAQaBhCAgID4ByICEGA=", 1.0)]
    #[case(Some(doc! {"a": 1}), 0.5, vec![Bson::MinKey], "CAQaAmABIgIQYA==", 0.0)]
    #[case(Some(doc! {"a": 1, "s": {"$meta": "searchScore"}}), 2.0, vec![Bson::String("x".into()), Bson::Double(2.0)], "CAQaAzoBeBoGEICAgIAIIgIQYA==", 2.0)]
    fn a_token_has_the_bytes_of_the_reference(
        #[case] sort: Option<Document>,
        #[case] score: f32,
        #[case] sort_values: Vec<Bson>,
        #[case] expected: &str,
        #[case] held: f32,
    ) {
        let sort = sort.map(|sort| match sort.is_empty() {
            true => Sort::relevance(),
            false => Sort::parse(&Context::root(), &Bson::Document(sort), Version::Sort).unwrap(),
        });
        let order = sort.as_ref().map_or(Order::Relevance, |sort| Order::Fields(sort, &[]));
        let hit = Hit { doc: 4, score, sort_values };
        let token = Token::of(&hit, &Bson::Int32(48), order);
        assert_eq!(token, expected);
        let parsed = Token::parse(&Context::root(), &token).unwrap();
        assert_eq!(parsed.position(sort.as_ref().unwrap_or(&Sort::relevance()), &[]).unwrap().score, held);
    }

    // Tokens of the reference for a date sort that follows the index sort, which adds a nullness
    // field: 0 for a value, the missing value for none.
    #[rstest]
    #[case(23, Bson::DateTime(bson::DateTime::from_millis(1_700_000_000_000)), 119, "CBcaAhgAGgkpAGjlz4sBAAAiAxDuAQ==")]
    #[case(780, Bson::MaxKey, 101, "CIwGGgJgAhoCYAIiAxDKAQ==")]
    fn a_token_holds_the_nullness_field_of_the_index_sort(#[case] doc: u32, #[case] value: Bson, #[case] id: i32, #[case] expected: &str) {
        let sort = Sort::parse(&Context::root(), &Bson::Document(doc! {"d": {"order": -1, "noData": "highest"}}), Version::Sort).unwrap();
        let hit = Hit { doc, score: 0.0, sort_values: vec![value.clone()] };
        let token = Token::of(&hit, &Bson::Int32(id), Order::Fields(&sort, &[true]));
        assert_eq!(token, expected);
        let parsed = Token::parse(&Context::root(), &token).unwrap();
        assert!(parsed.position(&sort, &[]).err().unwrap().contains("expected 1 sort fields but token contains 2"));
        let cells = parsed.position(&sort, &[true]).unwrap().cells;
        assert_eq!(cells.iter().map(|cell| cell.compare(&Cell::from(&value))).collect::<Vec<_>>(), [Ordering::Equal]);
    }

    #[test]
    fn a_token_continues_after_its_hit_and_must_fit_the_sort() {
        let mut engine = Engine::new("default", &doc! {"mappings": {"dynamic": true}});
        (1..=3).for_each(|id| engine.upsert(&doc! {"_id": id}));
        let (hit, score) = (Hit { doc: 1, score: 1.0, sort_values: vec![Bson::Double(1.0)] }, [Cell::from(&Bson::Double(1.0))]);
        let token = Token::parse(&Context::root(), &Token::of(&hit, &Bson::Int32(2), Order::Relevance)).unwrap();
        let two_keys = Sort::parse(&Context::root(), &Bson::Document(doc! {"a": 1, "b": 1}), Version::Sort).unwrap();
        assert!(token.position(&two_keys, &[]).err().unwrap().contains("expected 2 sort fields but token contains 1"));
        let (sort, position) = (Sort::relevance(), token.position(&Sort::relevance(), &[]).unwrap());
        assert_eq!((0..3).filter(|doc| position.precedes(&sort, false, *doc, &score)).collect::<Vec<_>>(), [2]);
        assert_eq!((0..3).filter(|doc| position.is_at(&engine, *doc)).collect::<Vec<_>>(), [1]);
    }
}
