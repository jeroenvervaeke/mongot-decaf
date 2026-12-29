//! The log line of a change to the set of indexes (`ConfigManagerChangePlan`,
//! `DesiredConfigStateUpdater.logPlanInfo`).

use std::collections::HashMap;

use bson::oid::ObjectId;
use serde::Serialize;
use serde_json::Value;

use super::{Slot, differ};
use crate::journal::lossy_json;
use crate::json::spaced;
use crate::model::CatalogEntry;
use crate::stored::StoredDefinition;

/// `ConfigManagerChangePlanner`: the parts of a stored definition whose change is named, in the
/// order the reference checks them, with its words for the change.
const REASONS: [(&str, &str); 10] = [
    ("fields", "vector fields or filters have changed"),
    ("indexFeatureVersion", "indexFeatureVersion has changed"),
    ("analyzer", "analyzer has changed"),
    ("searchAnalyzer", "searchAnalyzer has changed"),
    ("mappings", "mappings have changed"),
    ("analyzers", "analyzers have changed"),
    ("synonyms", "synonyms have changed"),
    ("storedSource", "storedSource has changed"),
    ("numPartitions", "numPartitions has changed"),
    ("definitionVersion", "definitionVersion has changed"),
];

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Plan {
    added_index_definitions: Vec<Value>,
    dropped_indexes: Vec<String>,
    modified_indexes: Vec<Modified>,
    unmodified_indexes: [Value; 0],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Modified {
    index_id: String,
    r#type: &'static str,
    existing_definitions: Vec<Value>,
    desired_definition: Value,
    reasons: Vec<&'static str>,
}

/// Logs what the catalog asks to change in `slots`, when it asks for a change: indexes to add,
/// indexes to drop (those not in `kept`) and definitions to replace.
pub(super) fn log(slots: &HashMap<ObjectId, Slot>, desired: &[(CatalogEntry, StoredDefinition)], kept: &[ObjectId]) {
    let json = |entry: &CatalogEntry| lossy_json(&entry.definition.clone().into());
    let mut plan = Plan {
        added_index_definitions: Vec::new(),
        dropped_indexes: slots.keys().filter(|id| !kept.contains(id)).map(|id| id.to_hex()).collect(),
        modified_indexes: Vec::new(),
        unmodified_indexes: [],
    };
    for (entry, stored) in desired {
        let Some(slot) = slots.get(&entry.index_id) else {
            plan.added_index_definitions.push(json(entry));
            continue;
        };
        let staged = slot.staged.as_ref().map(|staged| &staged.0);
        let main = &slot.main.0;
        if staged.is_some_and(|staged| !differ(&staged.stored, stored)) || !differ(&main.stored, stored) && staged.is_none() {
            continue;
        }
        let changed = |(key, _): &&(&str, &str)| main.entry.definition.get(key) != entry.definition.get(key);
        let reasons: Vec<&str> = REASONS.iter().filter(changed).map(|(_, reason)| *reason).collect();
        plan.modified_indexes.push(Modified {
            index_id: entry.index_id.to_hex(),
            r#type: match staged {
                None => "DIFFERENT_FROM_LIVE_NO_STAGED",
                Some(_) if !differ(&main.stored, stored) => "SAME_AS_LIVE_DIFFERENT_FROM_STAGED",
                Some(_) => "DIFFERENT_FROM_BOTH",
            },
            existing_definitions: std::iter::once(main).chain(staged).map(|index| json(&index.entry)).collect(),
            desired_definition: json(entry),
            reasons: if reasons.is_empty() { vec!["definition has changed"] } else { reasons },
        });
    }
    if plan.added_index_definitions.is_empty() && plan.dropped_indexes.is_empty() && plan.modified_indexes.is_empty() {
        return;
    }
    crate::info!("com.xgen.mongot.config.manager.DesiredConfigStateUpdater", "Created plan", "configManagerChangePlan" => spaced(&plan));
}
