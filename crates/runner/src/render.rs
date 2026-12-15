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
        | Operator::Partial(_)
        | Operator::Rest
        | Operator::Golden(_)) => Err(RenderError::MatcherOnly(format!("{other:?}"))),
    }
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
