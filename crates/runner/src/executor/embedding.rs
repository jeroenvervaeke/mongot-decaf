use std::time::Duration;

use bson::{Bson, Document, doc};

use super::{Run, StepFailure};
use crate::embedding::{Fault, HttpStatus};
use crate::matcher::{GoldenMode, Matcher, Path};
use crate::scenario::{EmbeddingExpect, EmbeddingFault, EmbeddingStep, Times};

impl Run<'_, '_> {
    pub(super) fn embedding(&mut self, step: &EmbeddingStep) -> Result<Document, StepFailure> {
        match step {
            EmbeddingStep::Fault(fault) => {
                self.arm_embedding_fault(fault).map(|()| Document::new())
            }
            EmbeddingStep::ExpectReceived(expect) => self.embedding_received(expect),
        }
    }

    fn arm_embedding_fault(&self, fault: &EmbeddingFault) -> Result<(), StepFailure> {
        let status = fault
            .status
            .map(|s| {
                HttpStatus::from_u16(s)
                    .map_err(|e| StepFailure::scenario(format!("status {s}: {e}")))
            })
            .transpose()?;
        let body = fault.body.as_ref().map(|b| self.document(b)).transpose()?;
        self.env.embedding.arm(Fault {
            remaining: match fault.times {
                Times::Count(n) => Some(n),
                Times::Always => None,
            },
            status,
            body,
            delay: fault.delay_ms.map(Duration::from_millis),
        });
        Ok(())
    }

    /// Checks the requests the provider received. Returns `{count, last, lastHeaders}`.
    fn embedding_received(&self, expect: &EmbeddingExpect) -> Result<Document, StepFailure> {
        let received = self.env.embedding.received();
        let count =
            i64::try_from(received.len()).map_err(|e| StepFailure::scenario(e.to_string()))?;
        let last = received.last();
        let matcher = Matcher::new(&self.captures, GoldenMode::Record);
        if let Some(expected) = &expect.count {
            matcher
                .check_number(expected, count, &Path::root("count"))
                .map_err(StepFailure::mismatch)?;
        }
        let last_body = last.map(|r| r.body.clone());
        let last_headers = last.map(|r| Bson::Document(r.headers.clone()));
        if let Some(expected) = &expect.last {
            matcher
                .check(
                    &super::expect::as_partial(expected),
                    last_body.as_ref(),
                    &Path::root("last"),
                )
                .map_err(StepFailure::mismatch)?;
        }
        if let Some(expected) = &expect.last_headers {
            matcher
                .check(expected, last_headers.as_ref(), &Path::root("lastHeaders"))
                .map_err(StepFailure::mismatch)?;
        }
        let mut result = doc! { "count": count };
        if let Some(body) = last_body {
            result.insert("last", body);
        }
        if let Some(headers) = last_headers {
            result.insert("lastHeaders", headers);
        }
        Ok(result)
    }
}
