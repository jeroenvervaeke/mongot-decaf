//! `ProtoValue` (`src/proto/bson/types.proto`) and `ProtoConverter`: the protobuf form of a BSON
//! value in a sequence token. Tokens travel between the mongots of a sharded cluster, so they
//! must be readable by the Java mongot and the other way round.

use bson::oid::ObjectId;
use bson::raw::CString;
use bson::spec::BinarySubtype;
use bson::{Binary, Bson, DateTime, Decimal128, Document, JavaScriptCodeWithScope, Regex, Timestamp};
use prost::Message as _;

/// One BSON value. `DbPointer` (tag 101) is left out: the bson crate can neither build nor read one.
#[derive(Clone, PartialEq, prost::Message)]
pub struct ProtoValue {
    #[prost(oneof = "Kind", tags = "1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 16, 17, 18, 102, 103")]
    kind: Option<Kind>,
}

impl ProtoValue {
    /// `ProtoConverter.convert(BsonValue)`; `None` for a `DbPointer`.
    pub fn of(value: &Bson) -> Option<Self> {
        let kind = match value {
            Bson::Boolean(b) => Kind::Bool(*b),
            Bson::Int32(i) => Kind::Int32(*i),
            Bson::Int64(i) => Kind::Int64(*i),
            Bson::Double(d) => Kind::Double(*d),
            Bson::DateTime(d) => Kind::DateTime(d.timestamp_millis().cast_unsigned()),
            Bson::Timestamp(t) => Kind::Timestamp(u64::from(t.time) << 32 | u64::from(t.increment)),
            Bson::String(s) => Kind::String(s.clone()),
            Bson::Binary(b) => Kind::Binary(ProtoBinary { sub_type: u8::from(b.subtype).into(), data: b.bytes.clone() }),
            Bson::Document(d) => Kind::Document(ProtoDocument::of(d)?),
            Bson::Array(a) => Kind::Array(ProtoArray { value: a.iter().map(Self::of).collect::<Option<_>>()? }),
            Bson::ObjectId(o) => Kind::ObjectId(o.bytes().to_vec()),
            Bson::Null => Kind::Valueless(Valueless::Null.into()),
            Bson::MinKey => Kind::Valueless(Valueless::MinKey.into()),
            Bson::MaxKey => Kind::Valueless(Valueless::MaxKey.into()),
            Bson::Undefined => Kind::Valueless(Valueless::Undefined.into()),
            Bson::RegularExpression(r) => {
                Kind::Regex(ProtoRegex { pattern: r.pattern.as_str().to_owned(), options: r.options.as_str().to_owned() })
            }
            Bson::JavaScriptCode(code) => Kind::JavaScript(code.clone()),
            Bson::Decimal128(d) => Kind::Decimal128(d.bytes().to_vec()),
            Bson::Symbol(s) => Kind::Symbol(s.clone()),
            Bson::JavaScriptCodeWithScope(c) => {
                Kind::JavaScriptWithScope(ProtoScoped { code: c.code.clone(), scope: Some(ProtoDocument::of(&c.scope)?) })
            }
            Bson::DbPointer(_) => return None,
        };
        Some(Self { kind: Some(kind) })
    }

    /// The value in `bytes`: `None` when they are no protobuf, `Some(None)` when they hold no
    /// value that converts. Like protobuf-java, a field of the wrong wire type is skipped, so it
    /// leaves nothing to convert, where prost fails.
    pub fn read(bytes: &[u8]) -> Option<Option<Bson>> {
        match Self::decode(bytes) {
            Ok(proto) => Some(proto.value()),
            Err(_) => Skipped::decode(bytes).ok().map(|_| None),
        }
    }

    /// `ProtoConverter.convert(ProtoValue)`; `None` when no value is set or it is malformed.
    pub fn value(self) -> Option<Bson> {
        Some(match self.kind? {
            Kind::Bool(b) => Bson::Boolean(b),
            Kind::Int32(i) => Bson::Int32(i),
            Kind::Int64(i) => Bson::Int64(i),
            Kind::Double(d) => Bson::Double(d),
            Kind::DateTime(millis) => Bson::DateTime(DateTime::from_millis(millis.cast_signed())),
            Kind::Timestamp(t) => Bson::Timestamp(Timestamp { time: high(t), increment: low(t) }),
            Kind::String(s) => Bson::String(s),
            Kind::Binary(b) => Bson::Binary(Binary { subtype: BinarySubtype::from(u8::try_from(b.sub_type).ok()?), bytes: b.data }),
            Kind::Document(d) => Bson::Document(d.document()?),
            Kind::Array(a) => Bson::Array(a.value.into_iter().map(Self::value).collect::<Option<_>>()?),
            Kind::ObjectId(bytes) => Bson::ObjectId(ObjectId::from_bytes(bytes.try_into().ok()?)),
            Kind::Valueless(v) => match Valueless::try_from(v).ok()? {
                Valueless::Null => Bson::Null,
                Valueless::MinKey => Bson::MinKey,
                Valueless::MaxKey => Bson::MaxKey,
                Valueless::Undefined => Bson::Undefined,
            },
            Kind::Regex(r) => {
                Bson::RegularExpression(Regex { pattern: CString::try_from(r.pattern).ok()?, options: CString::try_from(r.options).ok()? })
            }
            Kind::JavaScript(code) => Bson::JavaScriptCode(code),
            Kind::Decimal128(bytes) => Bson::Decimal128(Decimal128::from_bytes(bytes.try_into().ok()?)),
            Kind::Symbol(s) => Bson::Symbol(s),
            Kind::JavaScriptWithScope(c) => {
                Bson::JavaScriptCodeWithScope(JavaScriptCodeWithScope { code: c.code, scope: c.scope.unwrap_or_default().document()? })
            }
        })
    }
}

/// A message with no known fields: decoding it only checks that the bytes are protobuf.
#[derive(Clone, PartialEq, prost::Message)]
struct Skipped {}

#[derive(Clone, PartialEq, prost::Oneof)]
enum Kind {
    #[prost(bool, tag = "1")]
    Bool(bool),
    #[prost(sint32, tag = "2")]
    Int32(i32),
    #[prost(sint64, tag = "3")]
    Int64(i64),
    #[prost(double, tag = "4")]
    Double(f64),
    #[prost(fixed64, tag = "5")]
    DateTime(u64),
    /// The seconds in the high half, the increment in the low half.
    #[prost(fixed64, tag = "6")]
    Timestamp(u64),
    #[prost(string, tag = "7")]
    String(String),
    #[prost(message, tag = "8")]
    Binary(ProtoBinary),
    #[prost(message, tag = "9")]
    Document(ProtoDocument),
    #[prost(message, tag = "10")]
    Array(ProtoArray),
    #[prost(bytes = "vec", tag = "11")]
    ObjectId(Vec<u8>),
    #[prost(enumeration = "Valueless", tag = "12")]
    Valueless(i32),
    #[prost(message, tag = "16")]
    Regex(ProtoRegex),
    #[prost(string, tag = "17")]
    JavaScript(String),
    /// The 16 bytes of the BSON form, low half first.
    #[prost(bytes = "vec", tag = "18")]
    Decimal128(Vec<u8>),
    #[prost(string, tag = "102")]
    Symbol(String),
    #[prost(message, tag = "103")]
    JavaScriptWithScope(ProtoScoped),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
enum Valueless {
    Null = 0,
    MinKey = 1,
    MaxKey = 2,
    Undefined = 127,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ProtoBinary {
    #[prost(int32, tag = "1")]
    sub_type: i32,
    #[prost(bytes = "vec", tag = "2")]
    data: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ProtoDocument {
    #[prost(message, repeated, tag = "1")]
    field: Vec<ProtoField>,
}

impl ProtoDocument {
    fn of(document: &Document) -> Option<Self> {
        let field = document.iter().map(|(name, value)| Some(ProtoField { name: name.clone(), value: Some(ProtoValue::of(value)?) }));
        Some(Self { field: field.collect::<Option<_>>()? })
    }

    fn document(self) -> Option<Document> {
        self.field.into_iter().map(|field| Some((field.name, field.value?.value()?))).collect()
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct ProtoField {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(message, optional, tag = "2")]
    value: Option<ProtoValue>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ProtoArray {
    #[prost(message, repeated, tag = "1")]
    value: Vec<ProtoValue>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ProtoRegex {
    #[prost(string, tag = "1")]
    pattern: String,
    #[prost(string, tag = "2")]
    options: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ProtoScoped {
    #[prost(string, tag = "1")]
    code: String,
    #[prost(message, optional, tag = "2")]
    scope: Option<ProtoDocument>,
}

fn high(value: u64) -> u32 {
    u32::try_from(value >> 32).unwrap_or_default()
}

fn low(value: u64) -> u32 {
    u32::try_from(value & u64::from(u32::MAX)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use bson::doc;
    use rstest::rstest;

    use super::*;

    // The bytes are what `ProtoConverter.convert` of the reference writes for the same value.
    #[rstest]
    #[case(Bson::Int32(238), "10dc03")]
    #[case(Bson::Int32(0), "1000")]
    #[case(Bson::Int64(-5), "1809")]
    #[case(Bson::Double(1.5), "21000000000000f83f")]
    #[case(Bson::DateTime(DateTime::from_millis(1_600_000_000_000)), "2900806e8774010000")]
    #[case(Bson::DateTime(DateTime::from_millis(-1)), "29ffffffffffffffff")]
    #[case(Bson::String("é".into()), "3a02c3a9")]
    #[case(Bson::String(String::new()), "3a00")]
    #[case(Bson::Boolean(false), "0800")]
    #[case(Bson::Null, "6000")]
    #[case(Bson::MinKey, "6001")]
    #[case(Bson::MaxKey, "6002")]
    #[case(Bson::Undefined, "607f")]
    #[case(Bson::ObjectId(ObjectId::from_bytes([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12])), "5a0c0102030405060708090a0b0c")]
    #[case(Bson::Binary(Binary { subtype: BinarySubtype::Uuid, bytes: vec![1, 2, 3] }), "420708041203010203")]
    #[case(Bson::Binary(Binary { subtype: BinarySubtype::Generic, bytes: vec![9] }), "4203120109")]
    #[case(Bson::Document(doc! {"a": 1, "b": "x"}), "4a130a070a0161120210020a080a016212033a0178")]
    #[case(Bson::Array(vec![Bson::Int32(1), Bson::String("x".into())]), "52090a0210020a033a0178")]
    #[case(Bson::Timestamp(Timestamp { time: 5, increment: 7 }), "310700000005000000")]
    #[case(Bson::Decimal128("1.5".parse().unwrap()), "9201100f000000000000000000000000003e30")]
    #[case(Bson::RegularExpression(Regex { pattern: CString::try_from("a.c").unwrap(), options: CString::try_from("i").unwrap() }), "8201080a03612e63120169")]
    #[case(Bson::Symbol("s".into()), "b2060173")]
    #[case(Bson::JavaScriptCode("f()".into()), "8a0103662829")]
    #[case(Bson::JavaScriptCodeWithScope(JavaScriptCodeWithScope { code: "g()".into(), scope: doc! {"z": 2} }), "ba06100a0367282912090a070a017a12021004")]
    fn a_value_has_the_bytes_of_the_reference_and_reads_back(#[case] value: Bson, #[case] hex: &str) {
        let proto = ProtoValue::of(&value).unwrap();
        assert_eq!(hex::encode(prost::Message::encode_to_vec(&proto)), hex);
        assert_eq!(proto.value(), Some(value));
    }

    #[test]
    fn a_value_without_a_kind_reads_as_nothing() {
        assert_eq!(ProtoValue::default().value(), None);
    }
}
