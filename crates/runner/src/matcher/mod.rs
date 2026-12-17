//! Matches step results against the expectations of a scenario, with the rules of the format.

mod compare;
mod path;

use std::collections::BTreeMap;
use std::fmt;

use bson::Bson;

use crate::captures::Captures;
use crate::render::{self, RenderError};
use crate::template::{BsonType, Operator, Template, Tolerance};

pub use path::Path;

/// Golden values of one step, by path.
pub type GoldenValues = BTreeMap<String, Bson>;

/// What `$$golden` does: compare with recorded values, or record the actual ones.
#[derive(Debug, Clone, Copy)]
pub enum GoldenMode<'a> {
    Check(&'a GoldenValues),
    Record,
}

/// Matches templates against actual values.
#[derive(Debug, Clone, Copy)]
pub struct Matcher<'a> {
    captures: &'a Captures,
    goldens: GoldenMode<'a>,
}

/// The golden values seen by a successful match, by path.
pub type Seen = Vec<(String, Bson)>;

/// Why an actual value does not match its expectation.
#[derive(Debug, Clone, PartialEq)]
pub struct Mismatch {
    pub path: String,
    pub reason: String,
    pub actual: Option<Box<Bson>>,
}

impl fmt::Display for Mismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "at {}: {}", self.path, self.reason)?;
        match &self.actual {
            Some(actual) => write!(f, "\n  actual: {}", describe(actual)),
            None => write!(f, "\n  actual: <absent>"),
        }
    }
}

impl std::error::Error for Mismatch {}

/// A value written with its BSON type, as failure reports show it.
pub fn describe(value: &Bson) -> String {
    value.clone().into_canonical_extjson().to_string()
}

impl<'a> Matcher<'a> {
    pub fn new(captures: &'a Captures, goldens: GoldenMode<'a>) -> Self {
        Self { captures, goldens }
    }

    /// Matches a value that mongot or mongod sent: types must agree.
    pub fn check(
        &self,
        expected: &Template,
        actual: Option<&Bson>,
        path: &Path,
    ) -> Result<Seen, Mismatch> {
        let fail = |reason: String| Mismatch {
            path: path.to_string(),
            reason,
            actual: actual.cloned().map(Box::new),
        };
        match (expected, actual) {
            (Template::Op(op), _) => self.operator(op, actual, path),
            (_, None) => Err(fail(format!("expected {}", self.show(expected)))),
            (Template::Scalar(Bson::String(want)), Some(got)) if want.contains("{{") => {
                let want = self
                    .captures
                    .expand(want)
                    .map_err(|e| fail(e.to_string()))?;
                if matches!(got, Bson::String(s) if *s == *want) {
                    Ok(Seen::new())
                } else {
                    Err(fail(format!("expected {want:?}")))
                }
            }
            (Template::Scalar(want), Some(got)) => {
                if compare::same_scalar(want, got) {
                    Ok(Seen::new())
                } else {
                    Err(fail(format!("expected {}", describe(want))))
                }
            }
            (Template::Document(entries), Some(Bson::Document(doc))) => {
                let keys = entries
                    .iter()
                    .map(|(k, _)| self.captures.expand(k))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| fail(e.to_string()))?;
                for key in doc.keys() {
                    if !keys.iter().any(|k| k == key) {
                        return Err(Mismatch {
                            path: path.key(key).to_string(),
                            reason: "unexpected key".to_owned(),
                            actual: doc.get(key).cloned().map(Box::new),
                        });
                    }
                }
                self.entries(entries, doc, path)
            }
            (Template::Array(items), Some(Bson::Array(values))) => self.array(items, values, path),
            (Template::Document(_) | Template::Array(_), Some(_)) => {
                Err(fail(format!("expected {}", self.show(expected))))
            }
        }
    }

    /// Matches a number the runner produced, such as a count or a status: any numeric type.
    pub fn check_number(
        &self,
        expected: &Template,
        actual: i64,
        path: &Path,
    ) -> Result<(), Mismatch> {
        compare::number(self, expected, actual).map_err(|reason| Mismatch {
            path: path.to_string(),
            reason,
            actual: Some(Box::new(Bson::Int64(actual))),
        })
    }

    fn entries(
        &self,
        entries: &[(String, Template)],
        doc: &bson::Document,
        path: &Path,
    ) -> Result<Seen, Mismatch> {
        let mut seen = Seen::new();
        for (key, template) in entries {
            let key = self.captures.expand(key).map_err(|e| Mismatch {
                path: path.key(key).to_string(),
                reason: e.to_string(),
                actual: None,
            })?;
            seen.extend(self.check(template, doc.get(key.as_ref()), &path.key(&key))?);
        }
        Ok(seen)
    }

    fn array(&self, items: &[Template], values: &[Bson], path: &Path) -> Result<Seen, Mismatch> {
        let mut seen = Seen::new();
        for (i, item) in items.iter().enumerate() {
            if is_rest(item) {
                return Ok(seen);
            }
            seen.extend(self.check(item, values.get(i), &path.index(i))?);
        }
        if values.len() > items.len() {
            return Err(Mismatch {
                path: path.to_string(),
                reason: format!("expected {} elements, found {}", items.len(), values.len()),
                actual: Some(Box::new(Bson::Array(values.to_vec()))),
            });
        }
        Ok(seen)
    }

    fn operator(
        &self,
        op: &Operator,
        actual: Option<&Bson>,
        path: &Path,
    ) -> Result<Seen, Mismatch> {
        let fail = |reason: String| Mismatch {
            path: path.to_string(),
            reason,
            actual: actual.cloned().map(Box::new),
        };
        match (op, actual) {
            (Operator::Absent, None) => Ok(Seen::new()),
            (Operator::Absent, Some(_)) => Err(fail("expected the key to be absent".to_owned())),
            (_, None) => Err(fail(format!("expected {}", self.show_op(op)))),
            (Operator::Any, Some(_)) => Ok(Seen::new()),
            (Operator::Type(t), Some(v)) => match BsonType::of(v) {
                Some(actual_type) if actual_type == *t => Ok(Seen::new()),
                _ => Err(fail(format!("expected a value of type {t:?}"))),
            },
            (Operator::Compare(c, want), Some(got)) => {
                let want = render::render(want, self.captures).map_err(|e| fail(e.to_string()))?;
                compare::values(*c, got, &want)
                    .map(|()| Seen::new())
                    .map_err(fail)
            }
            (Operator::AllOf(ops), Some(_)) => {
                let mut seen = Seen::new();
                for op in ops {
                    seen.extend(self.operator(op, actual, path)?);
                }
                Ok(seen)
            }
            (Operator::Contains(text), Some(Bson::String(s))) if s.contains(text.as_str()) => {
                Ok(Seen::new())
            }
            (Operator::Regex(re), Some(Bson::String(s))) if re.is_match(s).unwrap_or(false) => {
                Ok(Seen::new())
            }
            (Operator::Contains(_) | Operator::Regex(_), Some(_)) => {
                Err(fail(format!("expected {}", self.show_op(op))))
            }
            (Operator::Len(want), Some(got)) => {
                let len = match got
                    .as_array()
                    .map(Vec::len)
                    .or_else(|| got.as_str().map(|s| s.chars().count()))
                {
                    Some(len) => len,
                    None => {
                        return Err(fail(format!(
                            "$$len needs an array or a string, got {}",
                            describe(got)
                        )));
                    }
                };
                let len = i64::try_from(len).map_err(|e| fail(e.to_string()))?;
                self.check_number(want, len, path).map(|()| Seen::new())
            }
            (Operator::Unordered(items), Some(Bson::Array(values))) => {
                self.unordered(items, values, path)
            }
            (Operator::Unordered(_), Some(_)) => Err(fail("expected an array".to_owned())),
            (Operator::OneOf(items), Some(_)) => items
                .iter()
                .find_map(|item| self.check(item, actual, path).ok())
                .ok_or_else(|| fail(format!("expected {}", self.show_op(op)))),
            (Operator::Partial(entries), Some(Bson::Document(doc))) => {
                self.entries(entries, doc, path)
            }
            (Operator::Partial(_), Some(_)) => Err(fail("expected a document".to_owned())),
            (Operator::Ref(name), Some(got)) => {
                let want = self.captures.get(name).map_err(|e| fail(e.to_string()))?;
                self.check(&Template::from_bson(want), Some(got), path)
            }
            (Operator::Golden(tolerance), Some(got)) => self.golden(*tolerance, got, path),
            (Operator::Rest, Some(_)) => Err(fail(
                "$$rest is only allowed as an array element".to_owned(),
            )),
            (Operator::Repeat { .. } | Operator::Fill { .. }, Some(got)) => {
                let want = render::render_op(op, self.captures).map_err(|e| fail(e.to_string()))?;
                self.check(&Template::Scalar(want), Some(got), path)
            }
        }
    }

    fn unordered(
        &self,
        items: &[Template],
        values: &[Bson],
        path: &Path,
    ) -> Result<Seen, Mismatch> {
        let open_ended = items.last().is_some_and(is_rest);
        let items: Vec<&Template> = items.iter().filter(|t| !is_rest(t)).collect();
        let fail = |reason: String| Mismatch {
            path: path.to_string(),
            reason,
            actual: Some(Box::new(Bson::Array(values.to_vec()))),
        };
        if values.len() < items.len() || (!open_ended && values.len() != items.len()) {
            return Err(fail(format!(
                "expected {} elements in any order, found {}",
                items.len(),
                values.len()
            )));
        }
        let mut used = vec![false; values.len()];
        self.assign(&items, values, &mut used, path).ok_or_else(|| {
            fail(format!(
                "no assignment of elements matches; expected in any order: {}",
                items
                    .iter()
                    .map(|t| self.show(t))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })
    }

    /// Backtracking search for an assignment of actual elements to expected ones.
    fn assign(
        &self,
        items: &[&Template],
        values: &[Bson],
        used: &mut [bool],
        path: &Path,
    ) -> Option<Seen> {
        let Some((first, rest)) = items.split_first() else {
            return Some(Seen::new());
        };
        for (j, value) in values.iter().enumerate() {
            if used.get(j).copied().unwrap_or(true) {
                continue;
            }
            if let Ok(mut seen) = self.check(first, Some(value), &path.element(j, value)) {
                if let Some(slot) = used.get_mut(j) {
                    *slot = true;
                }
                if let Some(more) = self.assign(rest, values, used, path) {
                    seen.extend(more);
                    return Some(seen);
                }
                if let Some(slot) = used.get_mut(j) {
                    *slot = false;
                }
            }
        }
        None
    }

    fn golden(
        &self,
        tolerance: Option<Tolerance>,
        got: &Bson,
        path: &Path,
    ) -> Result<Seen, Mismatch> {
        let key = path.to_string();
        let seen = vec![(key.clone(), got.clone())];
        match self.goldens {
            GoldenMode::Record => Ok(seen),
            GoldenMode::Check(values) => {
                let fail = |reason: String| Mismatch {
                    path: key.clone(),
                    reason,
                    actual: Some(Box::new(got.clone())),
                };
                let want = values
                    .get(&key)
                    .ok_or_else(|| fail("no golden value recorded for this path".to_owned()))?;
                if compare::golden_equal(want, got, tolerance) {
                    Ok(seen)
                } else {
                    Err(fail(format!("expected golden {}", describe(want))))
                }
            }
        }
    }

    /// An expectation for a failure message: plain values as Extended JSON, operators by name.
    fn show(&self, t: &Template) -> String {
        match t {
            Template::Op(op) => self.show_op(op),
            Template::Scalar(_) => render::render(t, self.captures)
                .map_or_else(|e: RenderError| e.to_string(), |b| describe(&b)),
            Template::Document(entries) => {
                let fields: Vec<String> = entries
                    .iter()
                    .map(|(k, v)| format!("{k:?}: {}", self.show(v)))
                    .collect();
                format!("{{{}}}", fields.join(", "))
            }
            Template::Array(items) => {
                let items: Vec<String> = items.iter().map(|v| self.show(v)).collect();
                format!("[{}]", items.join(", "))
            }
        }
    }

    fn show_op(&self, op: &Operator) -> String {
        format!("{op:?}")
    }
}

fn is_rest(t: &Template) -> bool {
    matches!(t, Template::Op(op) if matches!(**op, Operator::Rest))
}

#[cfg(test)]
mod tests;
