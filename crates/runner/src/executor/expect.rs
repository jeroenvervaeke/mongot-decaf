use std::fmt;

use bson::{Bson, Document};

use super::{Goldens, Run, result_path};
use crate::matcher::{GoldenMode, GoldenValues, Matcher, Mismatch, Path};
use crate::scenario::Step;
use crate::template::{Operator, Template};

/// Result keys that hold numbers the runner produced; they compare by value with any number.
const RUNNER_NUMBERS: &[&str] = &["status", "count", "exitCode"];
/// Result keys matched as a subset: listed keys must match, others are ignored.
const SUBSET_KEYS: &[&str] = &["headers"];

/// Why a scenario failed, and where.
#[derive(Debug)]
pub struct StepFailure {
    pub step: Option<usize>,
    pub kind: Box<FailureKind>,
    /// Proxy recording and mongot log tail, added when the failure is reported.
    pub context: String,
}

/// The kinds of failure.
#[derive(Debug)]
pub enum FailureKind {
    /// A value did not match its expectation.
    Mismatch(Mismatch),
    /// A condition did not hold within its timeout.
    Timeout(String),
    /// The step uses a format feature this runner does not implement yet.
    Unsupported(String),
    /// Docker, the replica set or the network failed.
    Infrastructure(String),
    /// The scenario itself is invalid, such as a `$$ref` to nothing.
    Scenario(String),
}

impl StepFailure {
    fn new(kind: FailureKind) -> Self {
        Self {
            step: None,
            kind: Box::new(kind),
            context: String::new(),
        }
    }

    pub fn infrastructure(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Infrastructure(message.into()))
    }

    pub fn unsupported(what: impl Into<String>) -> Self {
        Self::new(FailureKind::Unsupported(what.into()))
    }

    pub fn scenario(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Scenario(message.into()))
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Timeout(message.into()))
    }

    pub fn mismatch(mismatch: Mismatch) -> Self {
        Self::new(FailureKind::Mismatch(mismatch))
    }

    /// Sets the step index unless an inner step already set one.
    pub fn at(mut self, index: usize) -> Self {
        self.step.get_or_insert(index);
        self
    }
}

impl fmt::Display for StepFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(step) = self.step {
            write!(f, "step {step}: ")?;
        }
        match &*self.kind {
            FailureKind::Mismatch(m) => write!(f, "{m}")?,
            FailureKind::Timeout(m) => write!(f, "timeout: {m}")?,
            FailureKind::Unsupported(m) => write!(f, "unsupported: {m}")?,
            FailureKind::Infrastructure(m) => write!(f, "infrastructure: {m}")?,
            FailureKind::Scenario(m) => write!(f, "invalid scenario: {m}")?,
        }
        if !self.context.is_empty() {
            write!(f, "\n{}", self.context)?;
        }
        Ok(())
    }
}

impl Run<'_, '_> {
    /// Checks a step's expectation, records its goldens and stores its captures.
    pub(super) fn check(
        &mut self,
        index: usize,
        step: &Step,
        result: &Document,
    ) -> Result<(), StepFailure> {
        if let Some(expect) = &step.expect {
            let seen = self.matches(index, expect, result)?;
            self.keep_goldens(index, seen);
        }
        self.capture(step, result)
    }

    /// Matches a result against an expectation and returns the golden values seen.
    pub(super) fn matches(
        &self,
        index: usize,
        expect: &Template,
        result: &Document,
    ) -> Result<GoldenValues, StepFailure> {
        let empty = GoldenValues::new();
        let matcher = Matcher::new(&self.captures, self.golden_mode(index, &empty));
        let Template::Document(entries) = expect else {
            return Err(StepFailure::scenario("`expect` must be a mapping"));
        };
        let mut seen = GoldenValues::new();
        for (key, expected) in entries {
            let path = Path::root(key);
            let actual = result.get(key);
            match (actual, RUNNER_NUMBERS.contains(&key.as_str())) {
                (Some(Bson::Int64(n)), true) => {
                    matcher
                        .check_number(expected, *n, &path)
                        .map_err(|m| with_result(m, result))?;
                }
                _ => {
                    let expected = if SUBSET_KEYS.contains(&key.as_str()) {
                        as_partial(expected)
                    } else {
                        expected.clone()
                    };
                    let checked = matcher
                        .check(&expected, actual, &path)
                        .map_err(|m| with_result(m, result))?;
                    seen.extend(checked);
                }
            }
        }
        Ok(seen)
    }

    /// Records goldens, or checks them against those recorded for step `index`; `empty` stands in
    /// when the step has none.
    pub(super) fn golden_mode<'a>(
        &'a self,
        index: usize,
        empty: &'a GoldenValues,
    ) -> GoldenMode<'a> {
        match self.goldens {
            Goldens::Record => GoldenMode::Record,
            Goldens::Check(all) => GoldenMode::Check(all.get(&index).unwrap_or(empty)),
        }
    }

    /// Keeps the golden values a step saw, to be written when recording.
    pub(super) fn keep_goldens(&mut self, index: usize, seen: GoldenValues) {
        if !seen.is_empty() {
            self.recorded.entry(index).or_default().extend(seen);
        }
    }

    fn capture(&mut self, step: &Step, result: &Document) -> Result<(), StepFailure> {
        for (name, path) in &step.capture {
            let value = result_path::resolve(result, path).ok_or_else(|| {
                StepFailure::scenario(format!("capture `{name}`: nothing at `{path}`"))
            })?;
            self.captures.insert(name.clone(), value.clone());
        }
        Ok(())
    }
}

/// A mismatch with the whole step result, so the report shows more than one value.
fn with_result(mismatch: Mismatch, result: &Document) -> StepFailure {
    let mut failure = StepFailure::mismatch(mismatch);
    failure.context = format!(
        "step result: {}",
        Bson::Document(result.clone()).into_relaxed_extjson()
    );
    failure
}

/// A document template matched as a subset; any other template as it is.
pub(super) fn as_partial(template: &Template) -> Template {
    if let Template::Document(entries) = template {
        Template::Op(Box::new(Operator::Partial(entries.clone())))
    } else {
        template.clone()
    }
}
