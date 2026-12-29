//! Rules that many fields of a definition share, as types: a value that was read obeys the rule.

use bson::{Bson, Document, doc};
use serde::de::Error as _;
use serde::ser::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::bsonx::Tagged;

/// Declares types of the model: serde reads and writes them with camelCase names, and an
/// absent optional field is not written.
macro_rules! model {
    ($($(#[$meta:meta])* pub $kind:ident $name:ident $body:tt)+) => {$(
        #[serde_with::skip_serializing_none]
        #[derive(Debug, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        $(#[$meta])*
        pub $kind $name $body
    )+};
}

/// A value that must obey a rule. The expression gives what is wrong with a value, if anything.
macro_rules! rule {
    ($(#[$meta:meta])* $name:ident$(<$generic:ident>)?($inner:ty = $raw:literal), $value:ident => $problem:expr) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
        #[serde(try_from = $raw)]
        pub struct $name$(<$generic>)?(pub $inner);

        impl$(<$generic>)? TryFrom<$inner> for $name$(<$generic>)? {
            type Error = String;

            fn try_from(value: $inner) -> Result<Self, String> {
                let $value = &value;
                match $problem {
                    Some(problem) => Err(problem.to_string()),
                    None => Ok(Self(value)),
                }
            }
        }
    };
}

pub(super) use model;
pub(crate) use rule;

rule!(NonNegative(i32 = "i32"), n => unless(*n >= 0, "cannot be negative"));
rule!(Positive(i32 = "i32"), n => unless(*n > 0, "must be positive"));
rule!(NonEmpty(String = "String"), text => unless(!text.is_empty(), "cannot be empty"));
rule!(NotBlank(String = "String"), text => unless(!text.trim().is_empty(), "cannot be blank"));
rule!(NonEmptyList<T>(Vec<T> = "Vec<T>"), items => unless(!items.is_empty(), "cannot be empty"));
rule!(
    /// `numPartitions`: 1 unless given.
    Partitions(i32 = "i32"),
    count => (!matches!(count, 1 | 2 | 4 | 8 | 16 | 32 | 64))
        .then(|| format!("numPartitions {count} must be of 1, 2, 4, 8, 16, 32, or 64."))
);

/// An integer from `LOW` to `HIGH`, both included.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "i32")]
pub struct Bounded<const LOW: i32, const HIGH: i32>(pub i32);

impl<const LOW: i32, const HIGH: i32> TryFrom<i32> for Bounded<LOW, HIGH> {
    type Error = String;

    fn try_from(number: i32) -> Result<Self, String> {
        let within = (LOW..=HIGH).contains(&number);
        within.then_some(Self(number)).ok_or_else(|| format!("must be within bounds [{LOW}..{HIGH}]"))
    }
}

/// What the variants of a `type`-selected enum must hold beyond what each field says.
pub trait Check {
    /// Checks the fields against each other and fills in defaults that depend on other fields.
    fn check(&mut self) -> Result<(), String> {
        Ok(())
    }
}

/// A document whose `type` field selects the variant of `T`, with the variant's fields next
/// to it.
#[derive(Debug, Clone, PartialEq)]
pub struct Typed<T>(pub T);

impl<T: Serialize> Typed<T> {
    /// The value of `type`.
    pub fn tag(&self) -> &'static str {
        serde_variant::to_variant_name(&self.0).unwrap_or_default()
    }

    /// serde writes a variant as `{variant: {fields}}` or as its bare name.
    fn flat(&self) -> Result<Document, bson::error::Error> {
        let mut flat = doc! {};
        match bson::serialize_to_bson(&self.0)? {
            Bson::Document(variant) => {
                for (tag, fields) in variant {
                    flat.extend(if let Bson::Document(fields) = fields {
                        fields
                    } else {
                        doc! {}
                    });
                    flat.insert("type", tag);
                }
            }
            tag => {
                flat.insert("type", tag);
            }
        }
        Ok(flat)
    }
}

impl<'de, T: Deserialize<'de> + Check> Deserialize<'de> for Typed<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let Tagged(mut value) = Tagged::<T>::deserialize(deserializer)?;
        value.check().map_err(D::Error::custom)?;
        Ok(Self(value))
    }
}

impl<T: Serialize> Serialize for Typed<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.flat().map_err(S::Error::custom)?.serialize(serializer)
    }
}

pub(super) fn unless(valid: bool, problem: &str) -> Option<&str> {
    (!valid).then_some(problem)
}

/// Whether a value occurs more than once.
pub(super) fn repeats<T: Ord>(values: impl Iterator<Item = T> + Clone) -> bool {
    values.clone().collect::<std::collections::BTreeSet<T>>().len() != values.count()
}

pub(super) fn one() -> Partitions {
    Partitions(1)
}

/// `true`, the default of several options.
pub(super) fn yes() -> bool {
    true
}

/// For `skip_serializing_if`: the reference does not write these fields when they have the
/// default.
pub(super) fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}
