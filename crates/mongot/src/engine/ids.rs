//! The `_id`s of the documents of a segment, each as the bytes that [`id_key`] gives, one after
//! the other. A `Bson` per document took about 100 bytes of memory, most of a restored index of
//! small documents. An `_id` is the same as another when these bytes are, so they are compared as
//! they are, and only the `_id`s of results are decoded.

use bson::{Bson, RawDocument};
use serde::de::{self, DeserializeSeed, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::segment::id_key;

#[derive(Debug, Default)]
pub struct Ids {
    bytes: Vec<u8>,
    /// Where the bytes of each document end. An embedded document has none.
    ends: Vec<usize>,
}

impl Ids {
    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn push(&mut self, id: Option<&Bson>) {
        self.push_key(id.map(id_key).as_deref());
    }

    pub fn push_key(&mut self, key: Option<&[u8]>) {
        self.bytes.extend_from_slice(key.unwrap_or_default());
        self.ends.push(self.bytes.len());
    }

    /// The bytes of the `_id` of a document.
    pub fn key(&self, doc: usize) -> Option<&[u8]> {
        let start = doc.checked_sub(1).map_or(Some(0), |before| self.ends.get(before).copied())?;
        self.bytes.get(start..*self.ends.get(doc)?).filter(|key| !key.is_empty())
    }

    /// The `_id` of a document.
    pub fn get(&self, doc: usize) -> Option<Bson> {
        decode(self.key(doc)?).ok()
    }

    pub fn keys(&self) -> impl Iterator<Item = Option<&[u8]>> {
        (0..self.len()).map(|doc| self.key(doc))
    }
}

/// As the `_id`s were written before: each as its document, so that files stay readable.
impl Serialize for Ids {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.keys())
    }
}

impl<'de> Deserialize<'de> for Ids {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_seq(IdsVisitor)
    }
}

/// The `_id` in the bytes of `{"": id}`.
fn decode(key: &[u8]) -> Result<Bson, String> {
    let value = RawDocument::from_bytes(key).map_err(|e| e.to_string())?.get("").map_err(|e| e.to_string())?;
    Bson::try_from(value.ok_or("an _id without its value")?).map_err(|e| e.to_string())
}

struct IdsVisitor;

impl<'de> Visitor<'de> for IdsVisitor {
    type Value = Ids;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("the _ids of a segment")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Ids, A::Error> {
        let mut ids = Ids::default();
        while seq.next_element_seed(Into(&mut ids))?.is_some() {}
        Ok(ids)
    }
}

/// Reads one `_id` into the end of the `_id`s, from the bytes as they are in the file.
struct Into<'a>(&'a mut Ids);

impl<'de> DeserializeSeed<'de> for Into<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_option(self)
    }
}

impl<'de> Visitor<'de> for Into<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("an _id as a BSON document, or none")
    }

    fn visit_none<E: de::Error>(self) -> Result<(), E> {
        self.0.push_key(None);
        Ok(())
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_bytes(self)
    }

    fn visit_bytes<E: de::Error>(self, key: &[u8]) -> Result<(), E> {
        decode(key).map_err(E::custom)?;
        self.0.push_key(Some(key));
        Ok(())
    }
}

#[cfg(test)]
pub mod tests {
    use bson::doc;
    use bson::spec::BinarySubtype;

    use super::*;

    /// An `_id` of every type, and some that are close to each other but not the same.
    pub fn of_every_type() -> Vec<Bson> {
        vec![
            Bson::Int32(-7),
            Bson::Int64(i64::MAX),
            Bson::Int32(1),
            Bson::Int64(1),
            Bson::Double(1.0),
            Bson::Double(0.0),
            Bson::Double(-0.0),
            Bson::Double(f64::NAN),
            Bson::String("$café".into()),
            Bson::ObjectId(bson::oid::ObjectId::from_bytes([7; 12])),
            Bson::DateTime(bson::DateTime::from_millis(-1)),
            Bson::Timestamp(bson::Timestamp { time: 1, increment: 2 }),
            Bson::Binary(bson::Binary { subtype: BinarySubtype::Generic, bytes: vec![0, 255] }),
            Bson::Binary(bson::Binary { subtype: BinarySubtype::Uuid, bytes: vec![1; 16] }),
            Bson::Binary(bson::Binary { subtype: BinarySubtype::BinaryOld, bytes: vec![2, 3] }),
            Bson::Decimal128(bson::Decimal128::from_bytes([9; 16])),
            Bson::Document(doc! {"b": 1, "a": [1, "x", {"c": null}]}),
            Bson::Document(doc! {"a": [1, "x", {"c": null}], "b": 1}),
            Bson::Array(vec![Bson::Null, Bson::Boolean(true)]),
            Bson::Null,
            Bson::MinKey,
            Bson::MaxKey,
            Bson::Symbol("s".into()),
            Bson::RegularExpression(bson::Regex { pattern: "a.c".try_into().unwrap(), options: "ix".try_into().unwrap() }),
            Bson::JavaScriptCode("f()".into()),
        ]
    }

    fn with_embedded() -> (Vec<Option<Bson>>, Ids) {
        let ids: Vec<Option<Bson>> = of_every_type().into_iter().flat_map(|id| [Some(id), None]).collect();
        let mut column = Ids::default();
        ids.iter().for_each(|id| column.push(id.as_ref()));
        (ids, column)
    }

    /// An `_id` read back from its bytes has those bytes again, so comparing the bytes in the
    /// files tells the same `_id`s apart as comparing those of the values read from them.
    #[test]
    fn an_id_is_kept_as_the_bytes_that_it_encodes_to() {
        let (ids, column) = with_embedded();
        for (doc, id) in ids.iter().enumerate() {
            assert_eq!(column.key(doc).map(<[u8]>::to_vec), id.as_ref().map(id_key));
            assert_eq!(format!("{:?}", column.get(doc)), format!("{id:?}"));
            assert_eq!(column.get(doc).map(|id| id_key(&id)), id.as_ref().map(id_key));
        }
        assert_eq!(column.len(), ids.len());
    }

    /// The files keep the format they had when each `_id` was a value of its own.
    #[test]
    fn ids_are_written_and_read_as_before() {
        let (ids, column) = with_embedded();
        let before: Vec<Option<Vec<u8>>> =
            ids.iter().map(|id| id.as_ref().map(|id| bson::serialize_to_vec(&doc! {"": id}).unwrap())).collect();
        assert_eq!(postcard::to_stdvec(&column).unwrap(), postcard::to_stdvec(&before).unwrap());
        let read: Ids = postcard::from_bytes(&postcard::to_stdvec(&before).unwrap()).unwrap();
        assert_eq!(read.keys().collect::<Vec<_>>(), column.keys().collect::<Vec<_>>());
    }

    #[test]
    fn bytes_that_are_no_id_are_not_read() {
        let bad: Vec<Option<Vec<u8>>> = vec![Some(vec![5, 0, 0, 0, 0]), Some(vec![1, 2, 3])];
        for one in bad {
            assert!(postcard::from_bytes::<Ids>(&postcard::to_stdvec(&vec![one]).unwrap()).is_err());
        }
    }
}
