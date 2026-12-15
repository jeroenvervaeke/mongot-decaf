//! The test-only interface of the patched image (`scenario-format.md`, "featureFlags,
//! dynamicFeatureFlags and hook"): `--internalTestOverrides <file>` and
//! `POST /internal/test/health`.

use std::time::Duration;

use bson::{Document, doc};
use serde_norway::{Mapping, Value};

use super::setup::WORLD_READABLE;
use super::{Run, StepFailure};
use crate::mongot::{self, ConformanceFile};
use crate::scenario::{Action, HealthState, HookStep};

const OVERRIDES_FILE: &str = "overrides.yml";
const OVERRIDES_FLAG: &str = "--internalTestOverrides";
const HEALTH_PATH: &str = "/internal/test/health";
const HOOK_TIMEOUT: Duration = Duration::from_secs(30);

impl Run<'_, '_> {
    /// The image this scenario's mongot runs: the overrides image when the scenario uses the
    /// test-only interface, which only an image with the label accepts.
    pub(super) fn image(&self) -> Result<&str, StepFailure> {
        if !self.uses_overrides() {
            return Ok(&self.env.mongot_image);
        }
        self.env.overrides_image.as_deref().ok_or_else(|| {
            StepFailure::unsupported(
                "feature flags and hooks need an image labelled as the patched image; \
                 build the reference one with `runner build-reference`",
            )
        })
    }

    /// `--internalTestOverrides /conformance/overrides.yml` when the scenario uses it.
    pub(super) fn overrides_flags(&self) -> Vec<String> {
        if self.uses_overrides() {
            vec![
                OVERRIDES_FLAG.to_owned(),
                format!("{}/{OVERRIDES_FILE}", mongot::CONFORMANCE_DIR),
            ]
        } else {
            Vec::new()
        }
    }

    /// `{featureFlags, dynamicFeatureFlags}` from the setup, when the scenario uses overrides.
    pub(super) fn overrides_file(&self) -> Result<Option<ConformanceFile>, StepFailure> {
        if !self.uses_overrides() {
            return Ok(None);
        }
        let setup = &self.scenario.setup.mongot;
        let section = |flags: &std::collections::BTreeMap<String, Value>| {
            Value::Mapping(
                flags
                    .iter()
                    .map(|(name, value)| (Value::String(name.clone()), value.clone()))
                    .collect(),
            )
        };
        let mut file = Mapping::new();
        file.insert(
            Value::String("featureFlags".to_owned()),
            section(&setup.feature_flags),
        );
        file.insert(
            Value::String("dynamicFeatureFlags".to_owned()),
            section(&setup.dynamic_feature_flags),
        );
        let yaml = serde_norway::to_string(&file)
            .map_err(|e| StepFailure::scenario(format!("overrides: {e}")))?;
        Ok(Some(ConformanceFile {
            path: OVERRIDES_FILE.to_owned(),
            content: yaml.into_bytes(),
            mode: WORLD_READABLE,
        }))
    }

    /// `hook: { health }`: sets mongot's health state. The result has the reply's `status`.
    pub(super) async fn hook(&mut self, step: &HookStep) -> Result<Document, StepFailure> {
        let state = match step.health {
            HealthState::Healthy => "healthy",
            HealthState::Unhealthy => "unhealthy",
        };
        let ports = self
            .mongot
            .as_ref()
            .and_then(|m| m.ports())
            .ok_or_else(|| StepFailure::scenario("hook needs a started mongot"))?;
        let client = reqwest::Client::builder()
            .timeout(HOOK_TIMEOUT)
            .build()
            .map_err(|e| StepFailure::infrastructure(e.to_string()))?;
        let response = client
            .post(format!("http://127.0.0.1:{}{HEALTH_PATH}", ports.health))
            .json(&serde_json::json!({ "state": state }))
            .send()
            .await
            .map_err(|e| StepFailure::infrastructure(format!("hook: {e}")))?;
        // The handler answers like /health: 200 when the state is now healthy, 503 when not.
        let status = response.status().as_u16();
        let expected = match step.health {
            HealthState::Healthy => 200,
            HealthState::Unhealthy => 503,
        };
        if status != expected {
            return Err(StepFailure::infrastructure(format!(
                "hook: POST {HEALTH_PATH} answered {status}, not {expected}"
            )));
        }
        Ok(doc! { "status": i64::from(status) })
    }

    fn uses_overrides(&self) -> bool {
        let mongot = &self.scenario.setup.mongot;
        !mongot.feature_flags.is_empty()
            || !mongot.dynamic_feature_flags.is_empty()
            || self
                .scenario
                .steps
                .iter()
                .any(|s| matches!(s.action, Action::Hook(_)))
    }
}
