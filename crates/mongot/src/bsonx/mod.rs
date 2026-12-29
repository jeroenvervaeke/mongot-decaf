//! Reading BSON into serde types with the error texts of the reference parser
//! (`util/bson/parser`): `"path.to.field" is required`, `"field" must be a string`, and so on.
//!
//! Declare a `#[derive(Deserialize)]` type with its fields in the order the reference reads them
//! and call [`from_document`]. A rule the type cannot express returns
//! `serde::de::Error::custom("cannot be empty")` from a `TryFrom` or `deserialize_with`; the
//! path is added here.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::sync::Arc;

use bson::{Bson, Document, RawBsonRef, RawDocument, RawDocumentBuf};
use serde::Serialize;
use serde::de::{self, DeserializeOwned};

use crate::scoped;

use reader::{Reader, Value};

mod reader;

/// A value that does not have the expected shape. Its text is shown to users.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    path: Option<String>,
    /// Segments below the value being read when the error was raised without a path.
    relative: Vec<String>,
    description: String,
}

impl ParseError {
    /// An error that names no field.
    pub fn plain(description: impl Into<String>) -> Self {
        Self { path: None, relative: Vec::new(), description: description.into() }
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.path {
            Some(path) => write!(f, "\"{path}\" {}", self.description),
            None => f.write_str(&self.description),
        }
    }
}

impl std::error::Error for ParseError {}

pub type Parsed<T> = Result<T, ParseError>;

/// Where in the document a value sits; errors are reported against it. Every value that is read
/// has one, so they share the path to the value around it.
#[derive(Debug, Clone, Default)]
pub struct Context(Option<Arc<Segment>>);

#[derive(Debug)]
struct Segment {
    name: String,
    around: Context,
}

impl Context {
    pub fn root() -> Self {
        Self::default()
    }

    pub fn child(&self, name: &str) -> Self {
        Self(Some(Arc::new(Segment { name: name.to_owned(), around: self.clone() })))
    }

    /// Element `index` of the array at this context: `indexes[0]`.
    pub fn element(&self, index: usize) -> Self {
        match self.0.as_deref() {
            Some(array) => array.around.child(&format!("{}[{index}]", array.name)),
            None => self.child(&format!("[{index}]")),
        }
    }

    /// The names from the root to here, joined by dots; `None` at the root.
    fn path(&self) -> Option<String> {
        let inner = self.0.as_deref();
        let mut names: Vec<&str> = std::iter::successors(inner, |segment| segment.around.0.as_deref()).map(|s| s.name.as_str()).collect();
        names.reverse();
        inner.map(|_| names.join("."))
    }

    pub fn error(&self, description: impl Into<String>) -> ParseError {
        ParseError { path: self.path(), relative: Vec::new(), description: description.into() }
    }

    /// The error for a value of the wrong BSON type. A null counts as missing.
    pub fn unexpected_type(&self, expected: &str, actual: &Bson) -> ParseError {
        if matches!(actual, Bson::Null) { self.error("is required") } else { self.error(format!("must be a {expected}")) }
    }
}

/// How deep documents and arrays can be nested in a command. The reference's stack is full after
/// 1,400 to 3,000 levels, depending on what they are.
const DEEPEST: usize = 3000;

/// A command as a document. One that is nested too deep to be read by functions that call
/// themselves is refused.
pub fn decode(body: &RawDocument) -> Result<Document, String> {
    let mut open = vec![body.iter()];
    while let Some(last) = open.last_mut() {
        match last.next().transpose().map_err(|e| e.to_string())? {
            None => drop(open.pop()),
            Some((_, RawBsonRef::Document(inner))) => open.push(inner.iter()),
            // An array is written as a document with numbers for keys.
            Some((_, RawBsonRef::Array(inner))) => open.push(RawDocument::from_bytes(inner.as_bytes()).map_err(|e| e.to_string())?.iter()),
            Some((_, RawBsonRef::JavaScriptCodeWithScope(code))) => open.push(code.scope.iter()),
            Some(_) => {}
        }
        if open.len() > DEEPEST {
            return Err(crate::java::NO_MESSAGE.into());
        }
    }
    Document::try_from(body).map_err(|e| e.to_string())
}

/// A reply as the document that goes on the wire.
pub fn encode(reply: &impl Serialize) -> Result<RawDocumentBuf, bson::error::Error> {
    let mut buffer = ENCODED.take();
    buffer.clear();
    let written = bson::serialize_to_buffer(reply, &mut buffer).map(|()| buffer.to_vec());
    if buffer.capacity() <= KEPT_BYTES {
        ENCODED.set(buffer);
    }
    RawDocumentBuf::from_bytes(written?)
}

thread_local! {
    /// The buffer that [`encode`] writes into, kept so that a document is not written into a
    /// buffer that grows step by step, and then copied out at its size.
    static ENCODED: Cell<Vec<u8>> = const { Cell::new(Vec::new()) };
}

/// The largest buffer that [`encode`] keeps for the next document.
const KEPT_BYTES: usize = 1 << 20;

/// Reads `document` as a `T`. Errors name their field below `context`.
pub fn from_document<T: DeserializeOwned>(context: &Context, document: &Document) -> Parsed<T> {
    read(context, Value::Document(document))
}

/// Reads `document` as a `T` whose top level may have fields `T` does not know, as the
/// reference's parsers built with `allowUnknownFields(true)` do.
pub fn from_open_document<T: DeserializeOwned>(context: &Context, document: &Document) -> Parsed<T> {
    scoped::with(&OPEN, true, || from_document(context, document))
}

/// Reads `document` as a `T` and returns the unknown-field errors instead of failing on them,
/// one per document, in the order the documents were read to their end. The community config
/// only warns about unknown fields (`PermissiveBsonParseContext`).
pub fn from_document_lenient<T: DeserializeOwned>(context: &Context, document: &Document) -> Parsed<(T, Vec<ParseError>)> {
    scoped::with(&UNKNOWN_FIELDS, Some(Vec::new()), || {
        let value = from_document(context, document);
        let unknown = UNKNOWN_FIELDS.take().unwrap_or_default();
        Ok((value?, unknown))
    })
}

thread_local! {
    /// The unknown-field errors of the lenient read in progress on this thread, if there is one.
    static UNKNOWN_FIELDS: RefCell<Option<Vec<ParseError>>> = const { RefCell::new(None) };
}

/// Reads any BSON value as a `T`.
pub fn with_value<T: DeserializeOwned>(context: &Context, value: &Bson) -> Parsed<T> {
    read(context, Value::Bson(value))
}

fn read<T: DeserializeOwned>(context: &Context, value: Value<'_>) -> Parsed<T> {
    T::deserialize(Reader::new(value, context)).map_err(|e| e.at(context))
}

/// A field that keeps its BSON value as it is: `Raw(Bson)`.
#[derive(Debug, Clone, PartialEq)]
pub struct Raw(pub Bson);

const RAW: &str = "$bsonx::Raw";

/// A value or an array of values, never empty (`Field.asSingleValueOrList().mustNotBeEmpty()`,
/// `util/bson/parser/ListField.java:151`). A single value reads as an array of one.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(rename = "$bsonx::OneOrMore", bound = "T: de::Deserialize<'de>")]
pub struct OneOrMore<T>(pub Vec<T>);

const ONE_OR_MORE: &str = "$bsonx::OneOrMore";

/// The serde name of a struct that accepts unknown fields (`allowUnknownFields(true)`).
const ANY_FIELDS: &str = "allowUnknownFields";
/// The serde name of an enum whose variant a document selects by its one present key.
const ONE_KEY: &str = "$bsonx::OneKey";

/// The serde name of an enum like [`ONE_KEY`] that allows no other keys (`SpanOperator.java:31`:
/// `disallowUnknownFields` with `exactlyOneOf`); they are checked after the variant is read, as
/// the reference does.
const CLOSED: &str = "$bsonx::Closed";

/// The serde name of a struct whose fields see a null as a value, not as an absent field
/// (`Field.classField` parsers such as `Value.fromBson` read nulls themselves).
pub const KEEP_NULLS: &str = "$bsonx::KeepNulls";

/// The serde name of an enum that the BSON type of the value selects: the variant `document`
/// reads a document and the variant `other` anything else (`Point.fromBson`).
const BY_TYPE: &str = "$bsonx::ByType";

thread_local! {
    /// Set for the next struct that is read: it accepts unknown fields.
    static OPEN: RefCell<bool> = const { RefCell::new(false) };
    /// Carries the value of a [`Raw`] field past serde, which has no BSON types.
    static RAW_VALUE: RefCell<Option<Bson>> = const { RefCell::new(None) };
}

impl<'de> de::Deserialize<'de> for Raw {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_newtype_struct(RAW, de::IgnoredAny)?;
        RAW_VALUE.take().map(Raw).ok_or_else(|| de::Error::custom("is not read from BSON"))
    }
}

/// A value that is one `T` or an array of them (`asSingleValueOrList`, ListField.java:245-250):
/// a single value is read at the path of the field itself.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(rename = "$bsonx::OneOrMany")]
pub struct OneOrMany<T>(pub Vec<T>);

const ONE_OR_MANY: &str = "$bsonx::OneOrMany";

/// A single value is written as itself (ListField.java:203-212).
impl<T: serde::Serialize> serde::Serialize for OneOrMany<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0.as_slice() {
            [single] => single.serialize(serializer),
            several => several.serialize(serializer),
        }
    }
}

/// An enum that is always a document with a `type` field: a string is not read as the name of
/// a variant without fields.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(rename = "$bsonx::Tagged")]
pub struct Tagged<T>(pub T);

const TAGGED: &str = "$bsonx::Tagged";

/// A value that is read as `B` when it is a document and as `A` otherwise. A value that is
/// neither reports `A`'s type error with " or document" added (DynamicDefinition.java:22,
/// StoredSourceDefinition.java:137).
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(rename = "$bsonx::DocumentOr", rename_all = "camelCase")]
pub enum DocumentOr<A, B> {
    Other(A),
    Document(B),
}

const DOCUMENT_OR: &str = "$bsonx::DocumentOr";

impl<A: Default, B> Default for DocumentOr<A, B> {
    fn default() -> Self {
        Self::Other(A::default())
    }
}

impl<A: serde::Serialize, B: serde::Serialize> serde::Serialize for DocumentOr<A, B> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Other(value) => value.serialize(serializer),
            Self::Document(value) => value.serialize(serializer),
        }
    }
}

/// Checks that a value is a document without reading it, for a document that is taken out of
/// the command afterwards; for `#[serde(deserialize_with = "bsonx::is_document")]`.
pub fn is_document<'de, D: de::Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    deserializer.deserialize_map(de::IgnoredAny).map(drop)
}

/// A document with values of any BSON type; for `#[serde(deserialize_with = "bsonx::document")]`.
pub fn document<'de, D: de::Deserializer<'de>>(deserializer: D) -> Result<Document, D::Error> {
    match de::Deserialize::deserialize(deserializer)? {
        Raw(Bson::Document(document)) => Ok(document),
        Raw(_) => Err(de::Error::custom("must be a document")),
    }
}

/// A UUID given as binary subtype 4 or as a string (`UuidField.java:97-112`); for
/// `#[serde(deserialize_with = "bsonx::uuid")]`.
pub fn uuid<'de, D: de::Deserializer<'de>>(deserializer: D) -> Result<bson::Uuid, D::Error> {
    let invalid = |_e| de::Error::custom("must be a UUID");
    match de::Deserialize::deserialize(deserializer)? {
        Raw(Bson::Binary(binary)) => binary.to_uuid().map_err(invalid),
        // The reference passes on the message of `java.util.UUID.fromString`.
        Raw(Bson::String(text)) => bson::Uuid::parse_str(&text).map_err(|_e| de::Error::custom(format!("Invalid UUID string: {text}"))),
        Raw(_) => Err(de::Error::custom("must be a UUID")),
    }
}

/// Fails for the keys of `document` that are not in `fields` (`disallowUnknownFields`).
pub fn reject_unknown(context: &Context, document: &Document, fields: &[&str]) -> Parsed<()> {
    let mut unknown: Vec<&str> = document.keys().map(String::as_str).filter(|key| !fields.contains(key)).collect();
    if unknown.is_empty() {
        return Ok(());
    }
    unknown.sort_unstable();
    let mut expected = fields.to_vec();
    expected.sort_unstable();
    let expected = if expected.is_empty() { String::new() } else { format!(". Expected fields are: {}", expected.join(", ")) };
    Err(context.error(match unknown.as_slice() {
        [one] => format!("unrecognized field \"{one}\"{expected}"),
        many => format!("unrecognized fields [{}]{expected}", many.iter().map(|f| format!("\"{f}\"")).collect::<Vec<_>>().join(", ")),
    }))
}

/// An ObjectId, or its 24 hex digits in a string (`ObjectIdField.java:93-98`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Deserialize, serde::Serialize)]
#[serde(try_from = "Raw")]
pub struct Id(pub bson::oid::ObjectId);

impl TryFrom<Raw> for Id {
    type Error = &'static str;

    fn try_from(raw: Raw) -> Result<Self, Self::Error> {
        match raw.0 {
            Bson::ObjectId(id) => Ok(Self(id)),
            Bson::String(hex) => bson::oid::ObjectId::parse_str(hex).map(Self).map_err(|_e| "is invalid ObjectId format"),
            _ => Err("must be a ObjectId"),
        }
    }
}

/// A string that is not empty (`StringField.mustNotBeEmpty`); for `deserialize_with`.
pub fn non_empty<'de, D: de::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let text: String = de::Deserialize::deserialize(deserializer)?;
    if text.is_empty() {
        return Err(de::Error::custom("cannot be empty"));
    }
    Ok(text)
}

/// A type read from the BSON of a mongod reply. A [`Document`] is taken as BSON has it, because
/// serde's `Document` reads an embedded `{"$numberLong": "5"}` as the int64 5, as extended JSON
/// would, where the reference keeps a document with a field `$numberLong`.
pub trait FromRaw: Sized {
    fn from_raw(raw: &RawDocument) -> Result<Self, String>;
}

impl FromRaw for Document {
    fn from_raw(raw: &RawDocument) -> Result<Self, String> {
        Self::try_from(raw).map_err(|e| e.to_string())
    }
}

/// Kept as BSON, to be read into a [`Document`] later and off the thread that fetched it.
impl FromRaw for RawDocumentBuf {
    fn from_raw(raw: &RawDocument) -> Result<Self, String> {
        Ok(raw.to_owned())
    }
}

/// A list of documents, each read with [`FromRaw`]; for `deserialize_with`.
pub fn raw_list<'de, D: de::Deserializer<'de>, T: FromRaw>(deserializer: D) -> Result<Vec<T>, D::Error> {
    let raws: Vec<RawDocumentBuf> = de::Deserialize::deserialize(deserializer)?;
    raws.iter().map(|raw| T::from_raw(raw).map_err(de::Error::custom)).collect()
}

/// A document as BSON has it (see [`FromRaw`]); for `deserialize_with`.
pub fn exact<'de, D: de::Deserializer<'de>>(deserializer: D) -> Result<Document, D::Error> {
    let raw: RawDocumentBuf = de::Deserialize::deserialize(deserializer)?;
    Document::from_raw(&raw).map_err(de::Error::custom)
}

/// [`exact`] for an optional document; for `#[serde(default, deserialize_with = ..)]`.
pub fn exact_option<'de, D: de::Deserializer<'de>>(deserializer: D) -> Result<Option<Document>, D::Error> {
    let raw: Option<RawDocumentBuf> = de::Deserialize::deserialize(deserializer)?;
    raw.map(|raw| Document::from_raw(&raw).map_err(de::Error::custom)).transpose()
}

/// A list of documents with values of any BSON type; for
/// `#[serde(default, deserialize_with = "bsonx::documents")]` on an `Option<Vec<Document>>`.
pub fn documents<'de, D: de::Deserializer<'de>>(deserializer: D) -> Result<Option<Vec<Document>>, D::Error> {
    let Raw(Bson::Array(items)) = de::Deserialize::deserialize(deserializer)? else {
        return Err(de::Error::custom("must be a array"));
    };
    let document = |item: Bson| match item {
        Bson::Document(document) => Ok(document),
        _ => Err(de::Error::custom("must be a document")),
    };
    items.into_iter().map(document).collect::<Result<_, _>>().map(Some)
}

/// An int32 given as int32, or as an int64 or double that holds a whole number in range.
#[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "the range and wholeness are checked first")]
pub fn int32(context: &Context, value: &Bson) -> Parsed<i32> {
    let wide = match value {
        Bson::Int32(v) => return Ok(*v),
        Bson::Int64(v) => *v as f64,
        Bson::Double(v) => *v,
        other => return Err(context.unexpected_type("integer", other)),
    };
    if wide > f64::from(i32::MAX) {
        Err(context.error("overflowed, must fit in a 32 bit integer"))
    } else if wide < f64::from(i32::MIN) {
        Err(context.error("underflowed, must fit in a 32 bit integer"))
    } else if wide % 1.0 != 0.0 {
        Err(context.error("must be an integer"))
    } else {
        Ok(wide as i32)
    }
}

/// An int64 given as int32, int64, or a double that holds a whole number in range.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::as_conversions,
    reason = "the range and wholeness are checked first, as Java does"
)]
pub fn int64(context: &Context, value: &Bson) -> Parsed<i64> {
    match value {
        Bson::Int32(v) => Ok(i64::from(*v)),
        Bson::Int64(v) => Ok(*v),
        Bson::Double(v) if *v > i64::MAX as f64 => Err(context.error("overflowed, must fit in a 64 bit integer")),
        Bson::Double(v) if *v < i64::MIN as f64 => Err(context.error("underflowed, must fit in a 64 bit integer")),
        Bson::Double(v) if *v % 1.0 != 0.0 => Err(context.error("must be a long")),
        Bson::Double(v) => Ok(*v as i64),
        other => Err(context.unexpected_type("number", other)),
    }
}

/// A finite double given as any BSON number except decimal128.
#[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "Java's longValue to double conversion")]
pub fn double(context: &Context, value: &Bson) -> Parsed<f64> {
    let number = match value {
        Bson::Double(v) => *v,
        Bson::Int32(v) => f64::from(*v),
        Bson::Int64(v) => *v as f64,
        other => return Err(context.unexpected_type("number", other)),
    };
    if number.is_finite() { Ok(number) } else { Err(context.error("must be finite")) }
}

/// A double as a float (`FloatField.java`): it must fit in one.
#[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "the range is checked first")]
fn float(context: &Context, value: f64) -> Parsed<f32> {
    if value.abs() > f64::from(f32::MAX) {
        return Err(context.error("overflowed, must fit in a 32 bit floating point number"));
    }
    Ok(value as f32)
}

#[cfg(test)]
mod tests;
