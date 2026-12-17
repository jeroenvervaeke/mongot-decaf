//! Turns templates into the BSON that steps send, resolving `$$ref`, `$$repeat` and `$$fill`.

use bson::{Bson, Document};

use crate::captures::{Captures, UnknownCapture};
use crate::template::{Operator, Template};

/// A template that cannot become a concrete value.
#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    #[error(transparent)]
    UnknownCapture(#[from] UnknownCapture),
    #[error("the matcher operator {0} cannot be sent")]
    MatcherOnly(String),
}

/// The concrete value of a template.
pub fn render(template: &Template, captures: &Captures) -> Result<Bson, RenderError> {
    Ok(match template {
        Template::Scalar(b) => b.clone(),
        Template::Document(entries) => Bson::Document(render_entries(entries, captures)?),
        Template::Array(items) => Bson::Array(
            items
                .iter()
                .map(|t| render(t, captures))
                .collect::<Result<_, _>>()?,
        ),
        Template::Op(op) => render_op(op, captures)?,
    })
}

/// The concrete document of a template that must be a document.
pub fn render_document(template: &Template, captures: &Captures) -> Result<Document, RenderError> {
    let rendered = render(template, captures)?;
    if let Bson::Document(d) = rendered {
        return Ok(d);
    }
    Err(RenderError::MatcherOnly(format!(
        "{rendered} where a document is needed"
    )))
}

/// The concrete value of a generating or referencing operator.
pub fn render_op(op: &Operator, captures: &Captures) -> Result<Bson, RenderError> {
    match op {
        Operator::Ref(name) => Ok(captures.get(name)?.clone()),
        Operator::Repeat { string, times } => Ok(Bson::String(string.repeat(*times))),
        Operator::Fill { ch, bytes } => Ok(Bson::String(
            std::iter::repeat_n(*ch, bytes / ch.len_utf8()).collect(),
        )),
        other @ (Operator::Any
        | Operator::Absent
        | Operator::Type(_)
        | Operator::Compare(..)
        | Operator::AllOf(_)
        | Operator::Contains(_)
        | Operator::Regex(_)
        | Operator::Len(_)
        | Operator::Unordered(_)
        | Operator::OneOf(_)
        | Operator::Partial(_)
        | Operator::Rest
        | Operator::Golden(_)) => Err(RenderError::MatcherOnly(format!("{other:?}"))),
    }
}

/// A YAML value, such as a mongot config overlay, with every `{$$ref: name}` mapping replaced
/// by the captured value. Config files take plain values, so a capture is written in relaxed
/// Extended JSON form: strings, numbers and booleans stay as they are.
pub fn resolve_yaml_refs(
    value: serde_norway::Value,
    captures: &Captures,
) -> Result<serde_norway::Value, ResolveError> {
    use serde_norway::Value;
    match value {
        Value::Mapping(mapping) => {
            if let (1, Some(Value::String(name))) = (mapping.len(), mapping.get("$$ref")) {
                let captured = captures.get(name)?.clone().into_relaxed_extjson();
                return Ok(serde_norway::to_value(captured)?);
            }
            mapping
                .into_iter()
                .map(|(k, v)| Ok((k, resolve_yaml_refs(v, captures)?)))
                .collect::<Result<_, ResolveError>>()
                .map(Value::Mapping)
        }
        Value::Sequence(items) => items
            .into_iter()
            .map(|v| resolve_yaml_refs(v, captures))
            .collect::<Result<_, _>>()
            .map(Value::Sequence),
        Value::Tagged(tagged) => {
            let serde_norway::value::TaggedValue { tag, value } = *tagged;
            Ok(Value::Tagged(Box::new(serde_norway::value::TaggedValue {
                tag,
                value: resolve_yaml_refs(value, captures)?,
            })))
        }
        other @ (Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)) => Ok(other),
    }
}

/// A `$$ref` in a YAML value that cannot be resolved.
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error(transparent)]
    UnknownCapture(#[from] UnknownCapture),
    #[error("the captured value cannot be written as YAML: {0}")]
    Yaml(#[from] serde_norway::Error),
}

fn render_entries(
    entries: &[(String, Template)],
    captures: &Captures,
) -> Result<Document, RenderError> {
    entries
        .iter()
        .map(|(k, v)| Ok((k.clone(), render(v, captures)?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template(src: &str) -> Template {
        Template::from_yaml(&serde_norway::from_str(src).unwrap()).unwrap()
    }

    #[test]
    fn yaml_refs_become_the_captured_values() {
        let mut captures = Captures::default();
        captures.insert("id".to_owned(), Bson::String("6b21".to_owned()));
        let overlay = serde_norway::from_str("{a: {ids: [{$$ref: id}], keep: 1}}").unwrap();
        let resolved = resolve_yaml_refs(overlay, &captures).unwrap();
        assert_eq!(
            resolved,
            serde_norway::from_str::<serde_norway::Value>("{a: {ids: ['6b21'], keep: 1}}").unwrap()
        );
    }

    #[test]
    fn generated_strings_have_the_requested_size() {
        let doc = render_document(
            &template(
                "{r: {$$repeat: {string: ab, times: 3}}, f: {$$fill: {char: 'é', bytes: 4}}}",
            ),
            &Captures::default(),
        )
        .unwrap();
        assert_eq!(doc.get_str("r").unwrap(), "ababab");
        assert_eq!(doc.get_str("f").unwrap(), "éé");
    }

    #[test]
    fn refs_are_replaced_by_captured_values() {
        let mut captures = Captures::default();
        captures.insert("cid".to_owned(), Bson::Int64(7));
        let doc = render_document(
            &template("{getMore: {$$ref: cid}, l: [$$ref: cid]}"),
            &captures,
        )
        .unwrap();
        assert_eq!(doc, bson::doc! { "getMore": 7_i64, "l": [7_i64] });
    }

    #[test]
    fn matcher_operators_cannot_be_rendered() {
        assert!(render(&template("{$$any: true}"), &Captures::default()).is_err());
        assert!(render(&template("{$$ref: missing}"), &Captures::default()).is_err());
    }
}
