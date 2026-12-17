use std::time::Duration;

use bson::{Bson, doc};

use super::setup::IndexTarget;
use super::{Run, StepFailure};
use crate::scenario::{Action, WaitStep};

/// How often a poll repeats. Polling only decides when a condition is seen, never the result.
const POLL_INTERVAL: Duration = Duration::from_millis(200);

impl Run<'_, '_> {
    pub(super) async fn wait(&mut self, index: usize, wait: &WaitStep) -> Result<(), StepFailure> {
        match wait {
            WaitStep::Ms(ms) => {
                tokio::time::sleep(Duration::from_millis(*ms)).await;
                Ok(())
            }
            WaitStep::Index {
                index: target,
                timeout_ms,
            } => {
                let timeout = self.scaled(*timeout_ms);
                let index_target = self.index_target(&target.ns).await?;
                self.wait_index_status(&index_target, &target.name, &target.status, timeout)
                    .await
            }
            WaitStep::Until { step, timeout_ms } => {
                let timeout = self.scaled(*timeout_ms);
                let deadline = tokio::time::Instant::now() + timeout;
                loop {
                    let attempt = if let Action::Wait(_) = &step.action {
                        Err(StepFailure::scenario("wait.until holds a wait"))
                    } else {
                        match self.act(index, step).await {
                            Ok(result) => self.check(index, step, &result),
                            Err(e) => Err(e),
                        }
                    };
                    match attempt {
                        Ok(()) => return Ok(()),
                        Err(last) if tokio::time::Instant::now() > deadline => {
                            let mut failure = StepFailure::timeout(format!(
                                "wait.until did not hold within {timeout:?}"
                            ));
                            failure.context = format!("last attempt: {last}");
                            return Err(failure);
                        }
                        Err(_) => tokio::time::sleep(POLL_INTERVAL).await,
                    }
                }
            }
        }
    }

    /// Polls `$listSearchIndexes` through `manageSearchIndex` until the index has a status.
    pub(super) async fn wait_index_status(
        &mut self,
        target: &IndexTarget,
        name: &str,
        status: &str,
        timeout: Duration,
    ) -> Result<(), StepFailure> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // A failed list call, such as UNAVAILABLE while mongot starts, is polled again.
            let seen = match self.index_status(target, name).await {
                Ok(seen) if seen == status => return Ok(()),
                Ok(seen) => seen,
                Err(e) => format!("unknown ({e})"),
            };
            if tokio::time::Instant::now() > deadline {
                return Err(StepFailure::timeout(format!(
                    "index {}/{name} is {seen}, not {status}, after {timeout:?}",
                    target.collection
                )));
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    async fn index_status(
        &mut self,
        target: &IndexTarget,
        name: &str,
    ) -> Result<String, StepFailure> {
        let mut command = doc! {
            "manageSearchIndex": target.collection.collection(),
            "$db": target.collection.db(),
            "collectionUUID": target.uuid.clone(),
            "userCommand": { "$listSearchIndexes": { "name": name } },
        };
        if let Some(view) = &target.view {
            command.insert("view", doc! { "name": view });
        }
        let reply = self.manage(command).await?;
        let first = reply
            .get_document("cursor")
            .ok()
            .and_then(|c| c.get_array("firstBatch").ok())
            .and_then(|b| b.first())
            .and_then(Bson::as_document);
        Ok(match first {
            None => "DOES_NOT_EXIST".to_owned(),
            Some(index) => index.get_str("status").map(str::to_owned).map_err(|e| {
                StepFailure::infrastructure(format!("list reply without status: {e}: {reply}"))
            })?,
        })
    }
}
