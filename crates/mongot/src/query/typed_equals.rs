//! The `equals` and `in` operators: documents with a value at a path that equals the value, or
//! one of the values (`EqualsQueryFactory`, `InQueryFactory`).

use std::ops::Bound;

use serde::Deserialize;

use super::options::{NonEmpty, Score};
use super::typed_value::{FieldPath, Operand, field_paths};
use super::{Operator, Paths};
use crate::bsonx::{OneOrMany, OneOrMore};
use crate::engine::{Engine, Label, Occur, Predicate, Query, Value};

#[derive(Debug, Deserialize)]
#[serde(rename = "$bsonx::KeepNulls")]
pub struct Equals {
    score: Option<Score>,
    path: String,
    value: Operand,
    #[serde(rename = "doesNotAffect")]
    _does_not_affect: Option<OneOrMany<NonEmpty>>,
}

impl Operator for Equals {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        let value = index.normalized(&self.path, &self.value.0)?;
        let range = Predicate::Range(Bound::Included(value.clone()), Bound::Included(value));
        Score::apply(self.score.as_ref(), index, Query::Typed(self.path.clone(), range).labeled(Label::Equals))
    }

    fn paths(&self) -> Result<Paths, String> {
        Ok(Paths::new([self.path.clone()], self.score.as_ref()))
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename = "$bsonx::KeepNulls")]
pub struct In {
    score: Option<Score>,
    path: OneOrMore<FieldPath>,
    value: Values,
    #[serde(rename = "doesNotAffect")]
    _does_not_affect: Option<OneOrMany<NonEmpty>>,
}

/// One or more values of one type, none of them `null` (`InOperator.Fields.VALUE`).
#[derive(Debug, Deserialize)]
#[serde(try_from = "OneOrMore<NonNull>")]
struct Values(Vec<Value>);

#[derive(Debug, Deserialize)]
#[serde(try_from = "Operand")]
struct NonNull(Value);

impl TryFrom<Operand> for NonNull {
    type Error = &'static str;

    fn try_from(Operand(value): Operand) -> Result<Self, Self::Error> {
        if value == Value::Null { Err("value type cannot be null") } else { Ok(Self(value)) }
    }
}

impl TryFrom<OneOrMore<NonNull>> for Values {
    type Error = &'static str;

    fn try_from(OneOrMore(values): OneOrMore<NonNull>) -> Result<Self, Self::Error> {
        let values: Vec<Value> = values.into_iter().map(|NonNull(value)| value).collect();
        let mixed = values.iter().any(|value| Some(value.kind()) != values.first().map(Value::kind));
        if mixed { Err("must have elements of the same type") } else { Ok(Self(values)) }
    }
}

impl Operator for In {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        let mut queries = Vec::new();
        for FieldPath(path) in &self.path.0 {
            let values = self.value.0.iter().map(|value| index.normalized(path, value));
            queries.push(Query::Typed(path.clone(), Predicate::In(values.collect::<Result<_, _>>()?)));
        }
        Score::apply(self.score.as_ref(), index, Query::compose(queries, Occur::Should).constant())
    }

    fn paths(&self) -> Result<Paths, String> {
        Ok(field_paths(&self.path.0, self.score.as_ref()))
    }
}
