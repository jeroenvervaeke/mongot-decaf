//! Values captured by earlier steps of a scenario, for `$$ref`.

use std::collections::HashMap;

use bson::Bson;

/// The values a scenario captured so far, by name.
#[derive(Debug, Default, Clone)]
pub struct Captures(HashMap<String, Bson>);

/// A `$$ref` to a name no earlier step captured.
#[derive(Debug, thiserror::Error)]
#[error("`$$ref: {0}` names a value that no earlier step captured")]
pub struct UnknownCapture(pub String);

impl Captures {
    pub fn get(&self, name: &str) -> Result<&Bson, UnknownCapture> {
        self.0
            .get(name)
            .ok_or_else(|| UnknownCapture(name.to_owned()))
    }

    pub fn insert(&mut self, name: String, value: Bson) {
        self.0.insert(name, value);
    }
}
