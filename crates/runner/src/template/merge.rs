use serde_norway::{Mapping, Value};

const MERGE_KEY: &str = "<<";

/// A `<<` merge key whose value is not a mapping or a list of mappings.
#[derive(Debug, thiserror::Error)]
#[error("the value of a `<<` merge key must be a mapping or a list of mappings")]
pub struct MergeError;

/// Resolves YAML merge keys (`<<: *anchor`) everywhere in `value`.
///
/// Merged keys take the place of the `<<` key, so a merged command name stays the first key of
/// a document. A key written next to `<<` overrides the merged value in its merged position.
pub fn apply_merge_keys(value: Value) -> Result<Value, MergeError> {
    match value {
        Value::Mapping(mapping) => merge_mapping(mapping).map(Value::Mapping),
        Value::Sequence(items) => items
            .into_iter()
            .map(apply_merge_keys)
            .collect::<Result<_, _>>()
            .map(Value::Sequence),
        Value::Tagged(tagged) => apply_merge_keys(tagged.value),
        other @ (Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)) => Ok(other),
    }
}

fn merge_mapping(mapping: Mapping) -> Result<Mapping, MergeError> {
    let explicit: Vec<&Value> = mapping
        .keys()
        .filter(|k| k.as_str() != Some(MERGE_KEY))
        .collect();
    let mut merged = Mapping::new();
    for (key, value) in &mapping {
        if key.as_str() == Some(MERGE_KEY) {
            for source in merge_sources(value.clone())? {
                for (k, v) in source {
                    if !explicit.contains(&&k) && !merged.contains_key(&k) {
                        merged.insert(k, v);
                    }
                }
            }
        } else {
            merged.insert(key.clone(), apply_merge_keys(value.clone())?);
        }
    }
    Ok(merged)
}

fn merge_sources(value: Value) -> Result<Vec<Mapping>, MergeError> {
    match apply_merge_keys(value)? {
        Value::Mapping(m) => Ok(vec![m]),
        Value::Sequence(items) => items
            .into_iter()
            .map(|item| match item {
                Value::Mapping(m) => Ok(m),
                Value::Null
                | Value::Bool(_)
                | Value::Number(_)
                | Value::String(_)
                | Value::Sequence(_)
                | Value::Tagged(_) => Err(MergeError),
            })
            .collect(),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Tagged(_) => {
            Err(MergeError)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merged(src: &str) -> Value {
        apply_merge_keys(serde_norway::from_str(src).unwrap()).unwrap()
    }

    fn keys(value: &Value) -> Vec<&str> {
        value
            .as_mapping()
            .unwrap()
            .keys()
            .map(|k| k.as_str().unwrap())
            .collect()
    }

    #[test]
    fn merged_keys_take_the_place_of_the_merge_key() {
        let v = merged("a: &a {search: m, q: 1}\nb: {<<: *a, extra: 2}\n");
        assert_eq!(keys(&v["b"]), ["search", "q", "extra"]);
    }

    #[test]
    fn explicit_keys_override_merged_values() {
        let v = merged("a: &a {search: m, q: 1}\nb: {q: 9, <<: *a}\n");
        assert_eq!(v["b"]["q"], Value::from(9));
        assert_eq!(keys(&v["b"]), ["q", "search"]);
    }

    #[test]
    fn merges_inside_merged_values_and_lists_are_resolved() {
        let v = merged("a: &a {x: 1}\nb: &b {<<: *a, y: 2}\nc: [{<<: [*b, {z: 3}]}]\n");
        assert_eq!(keys(&v["c"][0]), ["x", "y", "z"]);
    }

    #[test]
    fn rejects_a_scalar_merge_value() {
        let v: Value = serde_norway::from_str("b: {<<: 1}").unwrap();
        assert!(apply_merge_keys(v).is_err());
    }
}
