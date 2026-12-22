//! Views that an index is built on: the stored form, what mongod says a view is now, and the
//! check that its pipeline can be replicated (`ViewDefinition`, `ViewValidator`).

use bson::{Bson, Document, doc};
use mongodb::results::{CollectionSpecification, CollectionType};
use serde::Deserialize;

/// The view an index is defined on, as stored in the index definition.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    pub name: String,
    /// The pipelines of the view and of the views it is built on, source first.
    #[serde(default, deserialize_with = "crate::bsonx::documents")]
    pub effective_pipeline: Option<Vec<Document>>,
    pub exists: bool,
}

/// Why an index cannot be built on a view. The text is shown to users.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum InvalidView {
    #[error("Cannot create or update index as the view '{0}' was deleted or its source collection has changed")]
    Missing(String),
    #[error("Cannot create or update index as the view pipeline is incompatible with Atlas Search: {0}")]
    IncompatiblePipeline(String),
}

impl View {
    pub fn existing(name: &str, pipeline: Vec<Document>) -> Self {
        Self { name: name.to_owned(), effective_pipeline: Some(pipeline), exists: true }
    }

    pub fn to_document(&self) -> Document {
        let mut view = doc! {"name": &self.name, "exists": self.exists};
        view.extend(self.effective_pipeline.as_ref().map(|stages| ("effectivePipeline".to_owned(), stages.into())));
        view
    }

    /// What the view `name` is now, given the collections of its database. A view that is gone,
    /// or that no longer ends at the collection `source`, does not exist.
    pub fn resolve(name: &str, source: bson::Uuid, collections: &[CollectionSpecification]) -> Self {
        let find = |name: &str| collections.iter().find(|c| c.name == name);
        let is_view = |c: &&CollectionSpecification| c.collection_type == CollectionType::View;
        let mut pipeline = Vec::new();
        let mut current = find(name).filter(is_view);
        while let Some(view) = current {
            pipeline.splice(0..0, view.options.pipeline.clone().unwrap_or_default());
            let parent = view.options.view_on.as_deref().and_then(find);
            let uuid = parent.and_then(|p| p.info.uuid.as_ref()?.to_uuid().ok());
            if uuid == Some(source) && parent.is_some_and(|p| !is_view(&p)) {
                return Self::existing(name, pipeline);
            }
            current = parent.filter(is_view);
        }
        Self { name: name.to_owned(), effective_pipeline: None, exists: false }
    }

    /// Fails when the view is gone or its pipeline has a stage that replication cannot apply.
    pub fn validate(&self) -> Result<(), InvalidView> {
        let Some(pipeline) = self.effective_pipeline.as_ref().filter(|_| self.exists) else {
            return Err(InvalidView::Missing(self.name.clone()));
        };
        let checked = pipeline.iter().try_for_each(check_stage);
        checked.map_err(InvalidView::IncompatiblePipeline)
    }
}

fn check_stage(stage: &Document) -> Result<(), String> {
    let keys: Vec<&str> = stage.keys().map(String::as_str).collect();
    let [name] = keys.as_slice() else {
        return Err(format!("single stage contains multiple keys: [{}]", keys.join(", ")));
    };
    let body = stage.get_document(name).cloned().unwrap_or_default();
    match *name {
        "$addFields" | "$set" if body.contains_key("_id") => Err("modifying _id field is not allowed".to_owned()),
        "$match" if !body.is_empty() && (!body.contains_key("$expr") || body.len() > 1) => {
            Err("$match stage may only contain $expr, e.g. $match: { $expr: { <expression> } }".to_owned())
        }
        "$addFields" | "$set" | "$match" => check_value(&Bson::Document(body)),
        _ => Err(format!("{name} stage is not supported")),
    }
}

/// Rejects operators and variables whose value differs between mongod and a later replay.
fn check_value(value: &Bson) -> Result<(), String> {
    const UNSTABLE: [&str; 3] = ["$$NOW", "$$CLUSTER_TIME", "$$USER_ROLES"];
    match value {
        Bson::Document(document) => document.iter().try_for_each(|(key, value)| {
            check_value(value)?;
            if matches!(key.as_str(), "$rand" | "$function") {
                return Err(format!("{key} is not allowed"));
            }
            let variables = value.as_document().and_then(|options| options.get_document("vars").ok()).filter(|_| key == "$let");
            if variables.is_some_and(|variables| variables.contains_key("CURRENT")) {
                return Err("overriding the CURRENT variable is not allowed".to_owned());
            }
            Ok(())
        }),
        Bson::Array(elements) => elements.iter().try_for_each(check_value),
        Bson::String(expression) if UNSTABLE.iter().any(|v| expression.contains(v)) => Err(
            "using variables like $$NOW, $$CLUSTER_TIME or $$USER_ROLES is not allowed as replication might produce unstable or incorrect results".to_owned(),
        ),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use bson::doc;
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(doc! {"$group": {"_id": "$year"}}, "$group stage is not supported")]
    #[case(doc! {"$match": {"year": 1}}, "$match stage may only contain $expr, e.g. $match: { $expr: { <expression> } }")]
    #[case(doc! {"$set": {"_id": 1}}, "modifying _id field is not allowed")]
    #[case(doc! {"$match": {"$expr": true}, "$set": {"a": 1}}, "single stage contains multiple keys: [$match, $set]")]
    #[case(doc! {"$addFields": {"r": {"$rand": {}}}}, "$rand is not allowed")]
    #[case(doc! {"$set": {"a": {"$let": {"vars": {"CURRENT": "$b"}, "in": 1}}}}, "overriding the CURRENT variable is not allowed")]
    #[case(doc! {"$addFields": {"seen": ["$$NOW"]}}, "using variables like $$NOW, $$CLUSTER_TIME or $$USER_ROLES is not allowed as replication might produce unstable or incorrect results")]
    fn rejects_pipelines_replication_cannot_apply(#[case] stage: Document, #[case] reason: &str) {
        let view = View::existing("v", vec![stage]);
        assert_eq!(view.validate(), Err(InvalidView::IncompatiblePipeline(reason.to_owned())));
    }

    #[test]
    fn accepts_an_empty_match_and_plain_added_fields() {
        let view = View::existing("v", vec![doc! {"$match": {}}, doc! {"$set": {"a": "$b"}}]);
        assert_eq!(view.validate(), Ok(()));
    }
}
