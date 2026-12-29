//! The serde deserializer over a [`Bson`] value that gives errors their path.

use std::borrow::Cow;
use std::fmt;

use bson::{Bson, Document};
use serde::de::{self, DeserializeSeed, EnumAccess, IntoDeserializer, MapAccess, SeqAccess, VariantAccess, Visitor};

use super::*;

impl de::Error for ParseError {
    fn custom<T: fmt::Display>(message: T) -> Self {
        Self::plain(message.to_string())
    }

    fn missing_field(field: &'static str) -> Self {
        Self { relative: vec![field.to_owned()], ..Self::plain("is required") }
    }

    fn unknown_variant(_variant: &str, expected: &'static [&'static str]) -> Self {
        // A name that starts with `~` stands for a deprecated value, which the reference accepts
        // but does not list (EnumField.java:147-160).
        let mut sorted: Vec<&str> = expected.iter().copied().filter(|name| !name.starts_with('~')).collect();
        sorted.sort_unstable();
        Self::plain(format!("must be one of [{}]", sorted.join(", ")))
    }

    fn invalid_type(_unexpected: de::Unexpected<'_>, expected: &dyn de::Expected) -> Self {
        let expected = expected.to_string();
        Self::plain(format!("must be a {}", expected.trim_start_matches("a ").trim_start_matches("an ")))
    }
}

impl ParseError {
    /// Gives an error raised by serde or by a type's own check the path of the value it is about.
    pub(super) fn at(mut self, context: &Context) -> Self {
        if self.path.is_none() {
            let located = self.relative.drain(..).fold(context.clone(), |c, segment| c.child(&segment));
            self.path = located.path();
        }
        self
    }
}

/// A value to read: a BSON value, or a document read where it is, without a copy in a [`Bson`].
#[derive(Clone, Copy)]
pub(super) enum Value<'a> {
    Bson(&'a Bson),
    Document(&'a Document),
}

impl<'a> Value<'a> {
    fn document(self) -> Option<&'a Document> {
        match self {
            Self::Bson(value) => value.as_document(),
            Self::Document(document) => Some(document),
        }
    }

    fn array(self) -> Option<&'a Vec<Bson>> {
        match self {
            Self::Bson(value) => value.as_array(),
            Self::Document(_) => None,
        }
    }

    fn is_null(self) -> bool {
        matches!(self, Self::Bson(Bson::Null))
    }

    /// The value as BSON; only a document that is not in one is copied.
    fn bson(self) -> Cow<'a, Bson> {
        match self {
            Self::Bson(value) => Cow::Borrowed(value),
            Self::Document(document) => Cow::Owned(Bson::Document(document.clone())),
        }
    }
}

/// Where a value sits, as borrowed names: the [`Context`] is made only for an error, so that
/// reading a valid document allocates nothing for its paths.
#[derive(Clone, Copy)]
enum Place<'a> {
    Root(&'a Context),
    Field(&'a Place<'a>, &'a str),
    Element(&'a Place<'a>, usize),
}

impl Place<'_> {
    fn context(self) -> Context {
        match self {
            Self::Root(context) => context.clone(),
            Self::Field(around, name) => around.context().child(name),
            Self::Element(around, index) => around.context().element(index),
        }
    }

    /// Gives an error that has no path yet this place.
    fn locate(self, error: ParseError) -> ParseError {
        if error.path.is_some() { error } else { error.at(&self.context()) }
    }
}

/// The context of errors that [`Place::locate`] gives their place.
const HERE: Context = Context(None);

pub(super) struct Reader<'a> {
    value: Value<'a>,
    place: Place<'a>,
    /// The document is a variant of an enum that its `type` field selected.
    tagged: bool,
}

impl<'a> Reader<'a> {
    /// Reads `value`, whose errors are about the place `context`.
    pub(super) fn new(value: Value<'a>, context: &'a Context) -> Self {
        Self { value, place: Place::Root(context), tagged: false }
    }

    fn typed<T>(&self, expected: &str, found: Option<T>) -> Parsed<T> {
        found.ok_or_else(|| self.place.context().unexpected_type(expected, &self.value.bson()))
    }

    /// The error for keys of `document` that are not in `fields` (`disallowUnknownFields`).
    fn reject_unknown(&self, document: &Document, fields: &[&str]) -> Parsed<()> {
        reject_unknown(&HERE, document, fields).map_err(|e| self.place.locate(e))
    }

    fn entries(&self, document: &'a Document, fields: Option<&'static [&'static str]>, nulls: bool) -> Entries<'a> {
        let entries: Vec<(&'a str, &'a Bson)> = match fields {
            // Declared order, so the first error is the one the reference reports first. A null
            // counts as absent.
            Some(fields) => fields
                .iter()
                .filter_map(|field| Some((*field, document.get(field).filter(|v| nulls || !matches!(v, Bson::Null))?)))
                .collect(),
            None => document.iter().map(|(key, value)| (key.as_str(), value)).collect(),
        };
        Entries { entries: entries.into_iter(), value: None, place: self.place }
    }
}

macro_rules! read_scalar {
    ($($method:ident => $visit:ident($parse:expr);)*) => {$(
        fn $method<V: Visitor<'de>>(self, visitor: V) -> Parsed<V::Value> {
            let parse: fn(&Reader<'_>) -> Parsed<_> = $parse;
            let value = parse(&self).map_err(|e| self.place.locate(e))?;
            visitor.$visit(value).map_err(|e: ParseError| self.place.locate(e))
        }
    )*};
}

impl<'de> de::Deserializer<'de> for Reader<'_> {
    type Error = ParseError;

    read_scalar! {
        deserialize_bool => visit_bool(|r| r.typed("boolean", r.value.bson().as_bool()));
        deserialize_i32 => visit_i32(|r| int32(&HERE, &r.value.bson()));
        deserialize_i64 => visit_i64(|r| int64(&HERE, &r.value.bson()));
        deserialize_u32 => visit_u32(|r| int32(&HERE, &r.value.bson()).and_then(|v| u32::try_from(v).map_err(|_e| HERE.error("cannot be negative"))));
        deserialize_u64 => visit_u64(|r| int64(&HERE, &r.value.bson()).and_then(|v| u64::try_from(v).map_err(|_e| HERE.error("cannot be negative"))));
        deserialize_f64 => visit_f64(|r| double(&HERE, &r.value.bson()));
        deserialize_f32 => visit_f32(|r| double(&HERE, &r.value.bson()).and_then(|v| float(&HERE, v)));
        deserialize_str => visit_string(|r| r.typed("string", r.value.bson().as_str().map(str::to_owned)));
        deserialize_string => visit_string(|r| r.typed("string", r.value.bson().as_str().map(str::to_owned)));
    }

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Parsed<V::Value> {
        let place = self.place;
        let Value::Bson(value) = self.value else {
            return self.deserialize_map(visitor);
        };
        match value {
            Bson::String(_) => self.deserialize_str(visitor),
            Bson::Boolean(_) => self.deserialize_bool(visitor),
            Bson::Int32(_) => self.deserialize_i32(visitor),
            Bson::Int64(_) => self.deserialize_i64(visitor),
            Bson::Double(v) => visitor.visit_f64(*v),
            Bson::Document(_) => self.deserialize_map(visitor),
            Bson::Array(_) => self.deserialize_seq(visitor),
            Bson::Null => visitor.visit_unit(),
            _ => Err(HERE.error("has an unsupported type")),
        }
        .map_err(|e: ParseError| place.locate(e))
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Parsed<V::Value> {
        if self.value.is_null() { visitor.visit_none() } else { visitor.visit_some(self) }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(self, name: &'static str, visitor: V) -> Parsed<V::Value> {
        if name == RAW {
            RAW_VALUE.set(Some(self.value.bson().into_owned()));
            return visitor.visit_unit();
        }
        let place = self.place;
        if name == TAGGED {
            self.typed("document", self.value.document())?;
        }
        if name == ONE_OR_MORE || name == ONE_OR_MANY {
            let items: Vec<(usize, Value<'_>)> = match self.value.array() {
                Some(items) if items.is_empty() && name == ONE_OR_MORE => {
                    return Err(place.context().error("cannot be empty"));
                }
                Some(items) => items.iter().map(Value::Bson).enumerate().collect(),
                None => vec![(0, self.value)],
            };
            let elements = Elements { single: self.value.array().is_none(), items: items.into_iter(), place };
            let values = de::value::SeqAccessDeserializer::new(elements);
            return visitor.visit_newtype_struct(values).map_err(|e| place.locate(e));
        }
        visitor.visit_newtype_struct(self).map_err(|e| place.locate(e))
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Parsed<V::Value> {
        let items = self.typed("array", self.value.array())?;
        let items = items.iter().map(Value::Bson).enumerate().collect::<Vec<_>>().into_iter();
        let elements = Elements { single: false, items, place: self.place };
        visitor.visit_seq(elements).map_err(|e| self.place.locate(e))
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Parsed<V::Value> {
        let document = self.typed("document", self.value.document())?;
        visitor.visit_map(self.entries(document, None, true)).map_err(|e| self.place.locate(e))
    }

    fn deserialize_struct<V: Visitor<'de>>(self, name: &'static str, fields: &'static [&'static str], visitor: V) -> Parsed<V::Value> {
        let document = self.typed("document", self.value.document())?;
        let expected: Cow<'_, [&str]> = if self.tagged { [fields, &["type"]].concat().into() } else { fields.into() };
        let unknown = if OPEN.take() || name == ANY_FIELDS { Ok(()) } else { self.reject_unknown(document, &expected) };
        // A lenient read collects the error once the document has been read to its end.
        let lenient = UNKNOWN_FIELDS.with_borrow(Option::is_some);
        if !lenient {
            unknown.clone()?;
        }
        let entries = self.entries(document, Some(fields), name == KEEP_NULLS);
        let value = visitor.visit_map(entries).map_err(|e| self.place.locate(e))?;
        UNKNOWN_FIELDS.with_borrow_mut(|collected| collected.iter_mut().for_each(|c| c.extend(unknown.clone().err())));
        Ok(value)
    }

    /// A string names a unit variant. A document is the variant that its `type` field names,
    /// with the variant's fields next to `type` (FieldTypeDefinition.java:86-110).
    fn deserialize_enum<V: Visitor<'de>>(self, name: &'static str, variants: &'static [&'static str], visitor: V) -> Parsed<V::Value> {
        let place = self.place;
        // An enum declared with `#[serde(rename = "$bsonx::OneKey")]`: a document selects the
        // variant by its one key that names a variant (`ParsedFieldGroup.exactlyOneOf`,
        // `util/bson/parser/ParsedFieldGroup.java:31`).
        if let (ONE_KEY | CLOSED, Some(document)) = (name, self.value.document()) {
            let mut present = document.iter().filter(|(key, value)| variants.contains(&key.as_str()) && !matches!(value, Bson::Null));
            let variant = match (present.next(), present.next()) {
                (Some(only), None) => Ok(only),
                (None, _) => Err("one of"),
                (Some(_), Some(_)) => Err("only one of"),
            };
            let (variant, value) = variant.map_err(|problem| {
                let verb = if problem == "one of" { "must" } else { "may" };
                let names = variants.join(", ");
                place.context().error(format!("{problem} [{names}] {verb} be present"))
            })?;
            let reader = Reader { value: Value::Bson(value), place: Place::Field(&place, variant), tagged: false };
            let read = visitor.visit_enum(Choice(variant, place, reader)).map_err(|e: ParseError| place.locate(e))?;
            if name == CLOSED {
                self.reject_unknown(document, variants)?;
            }
            return Ok(read);
        }
        if name == DOCUMENT_OR || name == BY_TYPE {
            let document = self.value.document().is_some();
            let variant = if document { "document" } else { "other" };
            return visitor.visit_enum(Choice(variant, place, self)).map_err(|mut e: ParseError| {
                if name == DOCUMENT_OR && !document && e.description.starts_with("must be a ") && e.path == place.context().path() {
                    e.description.push_str(" or document");
                }
                e
            });
        }
        let (tag, tag_place) = match self.value.document() {
            Some(document) => (Cow::Borrowed(document.get("type").unwrap_or(&Bson::Null)), Place::Field(&place, "type")),
            None => (self.value.bson(), place),
        };
        let tag = tag.as_str().ok_or_else(|| tag_place.context().unexpected_type("string", &tag))?;
        // A deprecated name is declared as `~name`: accepted, but not listed in an error.
        let tag = variants.iter().find(|variant| variant.strip_prefix('~') == Some(tag)).copied().unwrap_or(tag);
        let tagged = self.value.document().is_some();
        visitor.visit_enum(Choice(tag, tag_place, Reader { tagged, ..self })).map_err(|e: ParseError| place.locate(e))
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Parsed<V::Value> {
        self.deserialize_str(visitor)
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Parsed<V::Value> {
        visitor.visit_unit()
    }

    serde::forward_to_deserialize_any! {
        i8 i16 i128 u8 u16 u128 char bytes byte_buf unit unit_struct tuple tuple_struct
    }
}

impl<'de> IntoDeserializer<'de, ParseError> for Reader<'_> {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self {
        self
    }
}

/// An enum variant: its name, where the name was read, and the value that holds its content.
struct Choice<'a>(&'a str, Place<'a>, Reader<'a>);

impl<'de, 'a> EnumAccess<'de> for Choice<'a> {
    type Error = ParseError;
    type Variant = Reader<'a>;

    fn variant_seed<S: DeserializeSeed<'de>>(self, seed: S) -> Parsed<(S::Value, Reader<'a>)> {
        let name: de::value::StrDeserializer<'_, ParseError> = self.0.into_deserializer();
        Ok((seed.deserialize(name).map_err(|e| self.1.locate(e))?, self.2))
    }
}

impl<'de> VariantAccess<'de> for Reader<'_> {
    type Error = ParseError;

    /// A variant without fields that `type` selected may have no other fields.
    fn unit_variant(self) -> Parsed<()> {
        if self.tagged {
            self.struct_variant(&[], de::IgnoredAny)?;
        }
        Ok(())
    }

    fn newtype_variant_seed<S: DeserializeSeed<'de>>(self, seed: S) -> Parsed<S::Value> {
        let place = self.place;
        seed.deserialize(self).map_err(|e| place.locate(e))
    }

    fn tuple_variant<V: Visitor<'de>>(self, _len: usize, visitor: V) -> Parsed<V::Value> {
        de::Deserializer::deserialize_seq(self, visitor)
    }

    fn struct_variant<V: Visitor<'de>>(self, fields: &'static [&'static str], visitor: V) -> Parsed<V::Value> {
        de::Deserializer::deserialize_struct(self, "", fields, visitor)
    }
}

struct Entries<'a> {
    entries: std::vec::IntoIter<(&'a str, &'a Bson)>,
    value: Option<(&'a str, &'a Bson)>,
    place: Place<'a>,
}

impl<'de> MapAccess<'de> for Entries<'_> {
    type Error = ParseError;

    fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> Parsed<Option<K::Value>> {
        self.value = self.entries.next();
        self.value.map(|(key, _)| seed.deserialize(key.into_deserializer())).transpose()
    }

    fn next_value_seed<S: DeserializeSeed<'de>>(&mut self, seed: S) -> Parsed<S::Value> {
        let (key, value) = self.value.take().ok_or_else(|| ParseError::plain("value read before its key"))?;
        let place = Place::Field(&self.place, key);
        seed.deserialize(Reader { value: Value::Bson(value), place, tagged: false }).map_err(|e| place.locate(e))
    }
}

struct Elements<'a> {
    /// A value read as an array of one: its errors name the value, not an element.
    single: bool,
    items: std::vec::IntoIter<(usize, Value<'a>)>,
    place: Place<'a>,
}

impl<'de> SeqAccess<'de> for Elements<'_> {
    type Error = ParseError;

    fn next_element_seed<S: DeserializeSeed<'de>>(&mut self, seed: S) -> Parsed<Option<S::Value>> {
        let Some((index, value)) = self.items.next() else {
            return Ok(None);
        };
        let place = if self.single { self.place } else { Place::Element(&self.place, index) };
        seed.deserialize(Reader { value, place, tagged: false }).map(Some).map_err(|e| place.locate(e))
    }
}
