use bson::Bson;
use fancy_regex::Regex;
use serde_norway::{Mapping, Value};

use super::{BsonType, Comparison, Operator, Template, Tolerance};

/// The extended JSON v2 keys that turn a one-key document into a typed BSON value.
const EXTJSON_KEYS: &[&str] = &[
    "$oid",
    "$symbol",
    "$numberInt",
    "$numberLong",
    "$numberDouble",
    "$numberDecimal",
    "$binary",
    "$uuid",
    "$code",
    "$timestamp",
    "$regularExpression",
    "$dbPointer",
    "$date",
    "$minKey",
    "$maxKey",
    "$undefined",
];

/// The comparison operators, which may share one mapping.
const COMPARISONS: &[&str] = &["$$eq", "$$ne", "$$gt", "$$gte", "$$lt", "$$lte"];

/// A scenario value that is not valid YAML-encoded BSON with operators.
#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("mapping keys must be strings or numbers, found {0:?}")]
    Key(Value),
    #[error("YAML tags are not supported: {0:?}")]
    Tag(Value),
    #[error("unknown operator `{0}`")]
    UnknownOperator(String),
    #[error("operator `{0}` must be the only key of its mapping")]
    OperatorNotAlone(String),
    #[error("invalid argument for `{operator}`: {reason}")]
    Argument {
        operator: &'static str,
        reason: String,
    },
    #[error("invalid extended JSON {value}: {reason}")]
    ExtJson { value: String, reason: String },
}

pub(super) fn parse(value: &Value) -> Result<Template, ParseError> {
    Ok(match value {
        Value::Null => Template::Scalar(Bson::Null),
        Value::Bool(b) => Template::Scalar(Bson::Boolean(*b)),
        Value::Number(n) => Template::Scalar(number(n)),
        Value::String(s) => Template::Scalar(Bson::String(s.clone())),
        Value::Sequence(items) => {
            Template::Array(items.iter().map(parse).collect::<Result<_, _>>()?)
        }
        Value::Mapping(m) => mapping(m)?,
        Value::Tagged(_) => return Err(ParseError::Tag(value.clone())),
    })
}

fn number(n: &serde_norway::Number) -> Bson {
    if let Some(i) = n.as_i64() {
        i32::try_from(i).map_or(Bson::Int64(i), Bson::Int32)
    } else if let Some(u) = n.as_u64() {
        i64::try_from(u).map_or(Bson::Double(n.as_f64().unwrap_or(f64::NAN)), Bson::Int64)
    } else {
        Bson::Double(n.as_f64().unwrap_or(f64::NAN))
    }
}

fn mapping(m: &Mapping) -> Result<Template, ParseError> {
    let entries = m
        .iter()
        .map(|(k, v)| Ok((key(k)?, v)))
        .collect::<Result<Vec<_>, ParseError>>()?;
    if let Some((first, _)) = entries.iter().find(|(k, _)| k.starts_with("$$")) {
        if let [(name, arg)] = entries.as_slice() {
            return operator(name, arg).map(|op| Template::Op(Box::new(op)));
        }
        if !entries
            .iter()
            .all(|(k, _)| COMPARISONS.contains(&k.as_str()))
        {
            return Err(ParseError::OperatorNotAlone(first.clone()));
        }
        return entries
            .iter()
            .map(|(name, arg)| operator(name, arg))
            .collect::<Result<_, _>>()
            .map(|ops| Template::Op(Box::new(Operator::AllOf(ops))));
    }
    if let [(name, _)] = entries.as_slice()
        && EXTJSON_KEYS.contains(&name.as_str())
    {
        return extjson(m).map(Template::Scalar);
    }
    entries
        .into_iter()
        .map(|(k, v)| Ok((k, parse(v)?)))
        .collect::<Result<_, _>>()
        .map(Template::Document)
}

fn key(k: &Value) -> Result<String, ParseError> {
    match k {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        Value::Null | Value::Sequence(_) | Value::Mapping(_) | Value::Tagged(_) => {
            Err(ParseError::Key(k.clone()))
        }
    }
}

fn extjson(m: &Mapping) -> Result<Bson, ParseError> {
    let fail = |reason: String| ParseError::ExtJson {
        value: format!("{m:?}"),
        reason,
    };
    let json = serde_json::to_value(m).map_err(|e| fail(e.to_string()))?;
    Bson::try_from(json).map_err(|e| fail(e.to_string()))
}

fn operator(name: &str, arg: &Value) -> Result<Operator, ParseError> {
    Ok(match name {
        "$$any" => Operator::Any,
        "$$absent" => Operator::Absent,
        "$$rest" => Operator::Rest,
        "$$type" => {
            let type_name = string_arg("$$type", arg)?;
            Operator::Type(
                BsonType::parse(&type_name).ok_or_else(|| ParseError::Argument {
                    operator: "$$type",
                    reason: format!("unknown type `{type_name}`"),
                })?,
            )
        }
        "$$eq" => Operator::Compare(Comparison::Eq, parse(arg)?),
        "$$ne" => Operator::Compare(Comparison::Ne, parse(arg)?),
        "$$gt" => Operator::Compare(Comparison::Gt, parse(arg)?),
        "$$gte" => Operator::Compare(Comparison::Gte, parse(arg)?),
        "$$lt" => Operator::Compare(Comparison::Lt, parse(arg)?),
        "$$lte" => Operator::Compare(Comparison::Lte, parse(arg)?),
        "$$contains" => Operator::Contains(string_arg("$$contains", arg)?),
        "$$regex" => {
            let pattern = string_arg("$$regex", arg)?;
            Operator::Regex(Regex::new(&pattern).map_err(|e| ParseError::Argument {
                operator: "$$regex",
                reason: e.to_string(),
            })?)
        }
        "$$len" => Operator::Len(parse(arg)?),
        "$$unordered" => match parse(arg)? {
            Template::Array(items) => Operator::Unordered(items),
            Template::Scalar(_) | Template::Document(_) | Template::Op(_) => {
                return Err(argument("$$unordered", "expected a list"));
            }
        },
        "$$oneOf" => match parse(arg)? {
            Template::Array(items) if !items.is_empty() => Operator::OneOf(items),
            Template::Array(_) | Template::Scalar(_) | Template::Document(_) | Template::Op(_) => {
                return Err(argument("$$oneOf", "expected a non-empty list"));
            }
        },
        "$$partial" => match parse(arg)? {
            Template::Document(entries) => Operator::Partial(entries),
            Template::Scalar(_) | Template::Array(_) | Template::Op(_) => {
                return Err(argument("$$partial", "expected a mapping"));
            }
        },
        "$$ref" => Operator::Ref(string_arg("$$ref", arg)?),
        "$$golden" => Operator::Golden(golden(arg)?),
        "$$repeat" => repeat(arg)?,
        "$$fill" => fill(arg)?,
        other => return Err(ParseError::UnknownOperator(other.to_owned())),
    })
}

fn argument(operator: &'static str, reason: &str) -> ParseError {
    ParseError::Argument {
        operator,
        reason: reason.to_owned(),
    }
}

fn string_arg(operator: &'static str, arg: &Value) -> Result<String, ParseError> {
    arg.as_str()
        .map(str::to_owned)
        .ok_or_else(|| argument(operator, "expected a string"))
}

fn usize_arg(operator: &'static str, arg: Option<&Value>) -> Result<usize, ParseError> {
    arg.and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| argument(operator, "expected a non-negative integer"))
}

fn golden(arg: &Value) -> Result<Option<Tolerance>, ParseError> {
    match arg {
        Value::Bool(true) => Ok(None),
        Value::Mapping(m) => {
            let ulps = m
                .get("tolerance")
                .and_then(|t| t.get("ulps"))
                .and_then(Value::as_u64)
                .ok_or_else(|| argument("$$golden", "expected { tolerance: { ulps: n } }"))?;
            Ok(Some(Tolerance { ulps }))
        }
        Value::Null
        | Value::Bool(false)
        | Value::Number(_)
        | Value::String(_)
        | Value::Sequence(_)
        | Value::Tagged(_) => Err(argument("$$golden", "expected true or a tolerance")),
    }
}

fn repeat(arg: &Value) -> Result<Operator, ParseError> {
    let string = arg
        .get("string")
        .and_then(Value::as_str)
        .ok_or_else(|| argument("$$repeat", "expected `string`"))?
        .to_owned();
    let times = usize_arg("$$repeat", arg.get("times"))?;
    Ok(Operator::Repeat { string, times })
}

fn fill(arg: &Value) -> Result<Operator, ParseError> {
    let mut chars = arg
        .get("char")
        .and_then(Value::as_str)
        .ok_or_else(|| argument("$$fill", "expected `char`"))?
        .chars();
    let (Some(ch), None) = (chars.next(), chars.next()) else {
        return Err(argument("$$fill", "`char` must be one character"));
    };
    let bytes = usize_arg("$$fill", arg.get("bytes"))?;
    if bytes % ch.len_utf8() != 0 {
        return Err(argument(
            "$$fill",
            "`bytes` is not a multiple of the char's length",
        ));
    }
    Ok(Operator::Fill { ch, bytes })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template(src: &str) -> Template {
        parse(&serde_norway::from_str(src).unwrap()).unwrap()
    }

    #[test]
    fn comparisons_can_share_a_mapping() {
        assert!(matches!(
            template("{$$gte: 2, $$lte: 8}"),
            Template::Op(op) if matches!(&*op, Operator::AllOf(ops) if ops.len() == 2)
        ));
    }

    #[test]
    fn bare_numbers_are_int32_int64_and_double() {
        let Template::Array(items) = template("[1, 3000000000, 1.0]") else {
            panic!()
        };
        let values: Vec<_> = items
            .into_iter()
            .map(|t| match t {
                Template::Scalar(b) => b,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            values,
            [
                Bson::Int32(1),
                Bson::Int64(3_000_000_000),
                Bson::Double(1.0)
            ]
        );
    }

    #[test]
    fn extended_json_becomes_a_typed_scalar() {
        assert!(matches!(
            template("{$numberLong: '5'}"),
            Template::Scalar(Bson::Int64(5))
        ));
    }

    #[test]
    fn document_keys_keep_their_order() {
        let Template::Document(entries) = template("{search: m, $db: test, a: 1}") else {
            panic!()
        };
        let keys: Vec<_> = entries.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["search", "$db", "a"]);
    }

    #[test]
    fn operators_are_parsed_inside_documents() {
        let t = template("{id: {$$ne: {$numberLong: '0'}}, t: {$$type: long}}");
        assert!(matches!(
            t.get("id"),
            Some(Template::Op(op)) if matches!(**op, Operator::Compare(Comparison::Ne, Template::Scalar(Bson::Int64(0))))
        ));
        assert!(
            matches!(t.get("t"), Some(Template::Op(op)) if matches!(**op, Operator::Type(BsonType::Long)))
        );
    }

    #[rstest::rstest]
    #[case("{$$nope: 1}")]
    #[case("{$$any: true, other: 1}")]
    #[case("{$$gte: 1, $$any: true}")]
    #[case("{$$type: integer}")]
    #[case("{$$fill: {char: 'ab', bytes: 2}}")]
    #[case("{$$fill: {char: 'é', bytes: 3}}")]
    #[case("{$$unordered: {a: 1}}")]
    #[case("{$numberLong: 'x'}")]
    fn rejects_invalid_values(#[case] src: &str) {
        assert!(parse(&serde_norway::from_str(src).unwrap()).is_err());
    }
}
