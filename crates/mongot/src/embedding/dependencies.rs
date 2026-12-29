//! The source fields the documents of an index on a view depend on (`ViewFieldDependencies`).
//! A change stream reports the source fields an update changed, while the index sees what the
//! view's stages make of them, so an update is written as a `$set` only when the stages show
//! which embedded texts it changes and that it moves no document in or out of the view.

use std::collections::{BTreeMap, BTreeSet};

use bson::{Bson, Document};

use super::partial::{Update, is_below, related};

/// What an index on a view depends on. Every update takes the full write when the view has a
/// stage or an expression that cannot be followed.
#[derive(Clone, Debug, PartialEq)]
pub struct Dependencies(Option<Bounded>);

impl Dependencies {
    /// The dependencies of `embedded` and `copied` paths through the stages of a view.
    pub fn derive(stages: &[Document], embedded: &[&str], copied: &[&str]) -> Self {
        Self(bounded(stages, embedded, copied))
    }

    /// Whether the stages could be followed. When not, it is always for a stage or an
    /// expression the reference cannot follow either (`ViewDerivationFallbackReason`
    /// `UNSUPPORTED_SHAPE`).
    pub fn is_bounded(&self) -> bool {
        self.0.is_some()
    }

    /// `requiresFullProcessing`: whether an update may change view membership or an embedded
    /// text, so a newer event of its document must take the full write too.
    pub fn requires_full(&self, update: &Update) -> bool {
        let Ok((bounded, changed)) = self.changed(Some(update)) else { return true };
        bounded.overwrites_container(&changed)
            || hits_any(&changed, &bounded.triggers)
            || bounded.feeders.iter().any(|(_, feeders)| hits_any(&changed, feeders))
    }

    /// `classifyViewUpdate`: the embedded paths whose text an update changes, or why only a full
    /// write is correct. `update` is missing when mongod sent no description.
    pub fn changed_texts(&self, update: Option<&Update>) -> Result<Vec<String>, ViewDecision> {
        let (bounded, changed) = self.changed(update)?;
        if bounded.overwrites_container(&changed) {
            return Err(ViewDecision::ComputedEmbedContainerOverwrite);
        }
        if hits_any(&changed, &bounded.triggers) {
            return Err(ViewDecision::TriggerHit);
        }
        Ok(bounded.feeders.iter().filter(|(_, feeders)| hits_any(&changed, feeders)).map(|(path, _)| path.clone()).collect())
    }

    /// The source paths an update set, without what is below an array index, or why a `$set`
    /// cannot carry the update.
    fn changed(&self, update: Option<&Update>) -> Result<(&Bounded, Vec<String>), ViewDecision> {
        let bounded = self.0.as_ref().ok_or(ViewDecision::DependsOnEverything)?;
        let update = update.ok_or(ViewDecision::NoChangedPaths)?;
        if !update.removed.is_empty() {
            return Err(ViewDecision::RemovedOrTruncatedFields);
        }
        let changed: Vec<String> = update.updated.keys().map(|path| above_indexes(path)).collect();
        if changed.is_empty() {
            return Err(ViewDecision::NoChangedPaths);
        }
        Ok((bounded, changed))
    }
}

/// How an update of an index on a view is written, and why (`ViewFullProcessingReason`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewDecision {
    DependsOnEverything,
    /// Never: the dependencies of a view are always derived.
    ViewDependenciesUnavailable,
    NoChangedPaths,
    RemovedOrTruncatedFields,
    ComputedEmbedContainerOverwrite,
    TriggerHit,
    IntraBatchPredecessorRequiresFull,
    /// Never: there is no setting that forces the full write.
    FeatureFlagForcedFullUpdate,
    /// The dependencies allowed a `$set`, but the document or the update did not.
    PartialUpdateFallback,
    /// Written as a `$set`.
    None,
}

impl ViewDecision {
    /// Every decision, in the reference's order.
    pub const ALL: [Self; 10] = [
        Self::DependsOnEverything,
        Self::ViewDependenciesUnavailable,
        Self::NoChangedPaths,
        Self::RemovedOrTruncatedFields,
        Self::ComputedEmbedContainerOverwrite,
        Self::TriggerHit,
        Self::IntraBatchPredecessorRequiresFull,
        Self::FeatureFlagForcedFullUpdate,
        Self::PartialUpdateFallback,
        Self::None,
    ];
}

#[derive(Clone, Debug, PartialEq)]
struct Bounded {
    /// Source fields a `$match` reads or a computed copied field comes from.
    triggers: BTreeSet<String>,
    /// Per embedded path, the source fields its text comes from.
    feeders: Vec<(String, BTreeSet<String>)>,
    /// The parents of embedded paths a stage computes. Replacing one can drop the text, which
    /// only a replacement of the view document clears.
    containers: BTreeSet<String>,
}

impl Bounded {
    fn overwrites_container(&self, changed: &[String]) -> bool {
        changed.iter().any(|path| self.containers.iter().any(|container| container == path || is_below(container, path)))
    }
}

/// The fields computed so far, with the source fields each comes from.
type Computed = BTreeMap<String, BTreeSet<String>>;

/// The reference's `doDerive`.
fn bounded(stages: &[Document], embedded: &[&str], copied: &[&str]) -> Option<Bounded> {
    let mut computed = Computed::new();
    let mut triggers = BTreeSet::new();
    for stage in stages {
        let mut entries = stage.iter();
        let (Some((name, Bson::Document(body))), None) = (entries.next(), entries.next()) else { return None };
        match name.as_str() {
            "$addFields" | "$set" => {
                // Every field of one stage reads the stage's input.
                let mut outputs = Computed::new();
                for (path, value) in body {
                    outputs.insert(path.clone(), resolve(references(value)?, &computed));
                }
                // A new value replaces what earlier stages computed below it.
                computed.retain(|path, _| outputs.contains_key(path) || !outputs.keys().any(|output| is_below(path, output)));
                computed.extend(outputs);
            }
            "$match" => triggers.extend(resolve(references(&Bson::Document(body.clone()))?, &computed)),
            _ => return None,
        }
    }
    let one = |path: &str| resolve(BTreeSet::from([path.to_owned()]), &computed);
    let feeders = embedded.iter().map(|path| ((*path).to_owned(), one(path))).collect();
    let containers = embedded
        .iter()
        .filter(|path| computed.contains_key(**path))
        .filter_map(|path| path.rsplit_once('.').map(|(parent, _)| parent.to_owned()))
        .collect();
    // A `$set` copies what a computed copied field is now but cannot drop one the view dropped.
    for path in copied {
        if computed.keys().any(|key| key == path || is_below(path, key)) {
            triggers.extend(one(path));
        } else {
            triggers.extend(computed.iter().filter(|(key, _)| is_below(key, path)).flat_map(|(_, feeders)| feeders.iter().cloned()));
        }
    }
    Some(Bounded { triggers: outermost(triggers), feeders, containers })
}

/// `resolveRefs`: the source fields behind referenced fields. A field computed at or above the
/// reference stands for what it was computed from; one computed below it adds to it.
fn resolve(references: BTreeSet<String>, computed: &Computed) -> BTreeSet<String> {
    let mut resolved = BTreeSet::new();
    for reference in references {
        let covering = computed
            .iter()
            .filter(|(key, _)| **key == reference || is_below(&reference, key))
            .max_by_key(|(key, _)| key.split('.').count());
        match covering {
            Some((_, feeders)) => resolved.extend(feeders.iter().cloned()),
            None => {
                resolved.insert(reference.clone());
            }
        }
        resolved.extend(computed.iter().filter(|(key, _)| is_below(key, &reference)).flat_map(|(_, feeders)| feeders.iter().cloned()));
    }
    outermost(resolved)
}

/// `canonicalize`: the paths without one below another of them.
fn outermost(paths: BTreeSet<String>) -> BTreeSet<String> {
    paths.iter().filter(|path| !paths.iter().any(|other| is_below(path, other))).cloned().collect()
}

/// `RefCollector`: the fields an expression reads, or `None` when it reads the whole document
/// or names fields in a way that cannot be followed.
fn references(expression: &Bson) -> Option<BTreeSet<String>> {
    let mut found = BTreeSet::new();
    collect(expression, &mut found).then_some(found)
}

fn collect(expression: &Bson, found: &mut BTreeSet<String>) -> bool {
    match expression {
        Bson::String(text) => {
            if text == "$$CURRENT" || text == "$$ROOT" {
                return false;
            }
            // Other variables are bound to expressions that are read where they are defined.
            let field = text
                .strip_prefix("$$CURRENT.")
                .or_else(|| text.strip_prefix("$$ROOT."))
                .or_else(|| text.strip_prefix('$').filter(|rest| !rest.starts_with('$')));
            found.extend(field.filter(|field| !field.is_empty()).map(str::to_owned));
            true
        }
        Bson::Document(document) => document
            .iter()
            .filter(|(key, _)| *key != "$literal")
            .all(|(key, value)| !matches!(key.as_str(), "$getField" | "$setField" | "$unsetField") && collect(value, found)),
        Bson::Array(values) => values.iter().all(|value| collect(value, found)),
        _ => true,
    }
}

/// `ChangeStreams.filterFieldPath`: the path up to its first array index.
fn above_indexes(path: &str) -> String {
    let is_index = |segment: &&str| !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit());
    let segments: Vec<&str> = path.split('.').collect();
    match segments.iter().position(is_index) {
        Some(0) => segments.first().map(|first| (*first).to_owned()).unwrap_or_default(),
        Some(end) => segments.get(..end).map(|kept| kept.join(".")).unwrap_or_default(),
        None => path.to_owned(),
    }
}

fn hits_any(changed: &[String], targets: &BTreeSet<String>) -> bool {
    changed.iter().any(|path| targets.iter().any(|target| related(path, target)))
}

#[cfg(test)]
#[path = "dependencies_tests.rs"]
mod tests;
