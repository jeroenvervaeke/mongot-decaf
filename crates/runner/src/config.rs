//! Renders mongot's config: `base-config.yaml`, deep-merged with a scenario's config, with the
//! runner's placeholders filled in.

use std::collections::BTreeMap;

use serde_norway::{Mapping, Value};

/// The placeholder that becomes a list when it is a whole list value.
const SEED_LIST: &str = "<proxySeedList>";

/// Values for the placeholders of the format.
#[derive(Debug, Clone)]
pub struct Placeholders {
    /// `host:port` entries of `<proxySeedList>`.
    pub seed_list: Vec<String>,
    /// Every other placeholder, such as `<dataDir>`, with its replacement.
    pub values: BTreeMap<String, String>,
}

impl Placeholders {
    /// Replaces every placeholder inside a string. `<proxySeedList>` becomes the entries joined
    /// with commas.
    pub fn fill(&self, text: &str) -> String {
        let mut out = text.replace(SEED_LIST, &self.seed_list.join(","));
        for (name, value) in &self.values {
            out = out.replace(name, value);
        }
        out
    }

    /// Fills a command-line argument. One that names `<proxySeedList>` becomes one argument per
    /// entry, because picocli takes a list option once per value and does not split on commas.
    pub fn fill_arg(&self, arg: &str) -> Vec<String> {
        if !arg.contains(SEED_LIST) {
            return vec![self.fill(arg)];
        }
        self.seed_list
            .iter()
            .map(|entry| self.fill(&arg.replace(SEED_LIST, entry)))
            .collect()
    }

    /// Replaces placeholders everywhere in a YAML value. A string that is exactly
    /// `<proxySeedList>` becomes a list.
    pub fn fill_value(&self, value: Value) -> Value {
        match value {
            Value::String(s) if s == SEED_LIST => {
                Value::Sequence(self.seed_list.iter().cloned().map(Value::String).collect())
            }
            Value::String(s) => Value::String(self.fill(&s)),
            Value::Sequence(items) => {
                Value::Sequence(items.into_iter().map(|v| self.fill_value(v)).collect())
            }
            Value::Mapping(m) => Value::Mapping(
                m.into_iter()
                    .map(|(k, v)| (k, self.fill_value(v)))
                    .collect(),
            ),
            Value::Tagged(t) => self.fill_value(t.value),
            other @ (Value::Null | Value::Bool(_) | Value::Number(_)) => other,
        }
    }
}

/// Merges `overlay` into `base`: mappings merge key by key, anything else replaces, and a null
/// in `overlay` removes the key.
pub fn deep_merge(base: Value, overlay: Value) -> Value {
    match (base, overlay) {
        (Value::Mapping(mut base), Value::Mapping(overlay)) => {
            for (key, value) in overlay {
                if value.is_null() {
                    base.remove(&key);
                    continue;
                }
                let merged = match base.remove(&key) {
                    Some(old) => deep_merge(old, value),
                    None => value,
                };
                base.insert(key, merged);
            }
            Value::Mapping(base)
        }
        (_, overlay) => overlay,
    }
}

/// Removes a dotted path such as `server.grpc.address` from a config.
pub fn remove_path(value: &mut Value, path: &str) {
    let mut keys = path.split('.').peekable();
    let mut current = value;
    while let Some(key) = keys.next() {
        let Some(map) = current.as_mapping_mut() else {
            return;
        };
        if keys.peek().is_none() {
            map.remove(key);
            return;
        }
        match map.get_mut(key) {
            Some(next) => current = next,
            None => return,
        }
    }
}

/// Renders a config as YAML text, in JSON form. mongot reads it with SnakeYAML, a YAML 1.1
/// parser, which reads plain `yes`, `no`, `on` and `off` as booleans; a YAML 1.2 writer leaves
/// those strings unquoted, while JSON quotes every string.
pub fn to_yaml(value: &Value) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(value)
}

/// An empty mapping, for scenarios without a config.
pub fn empty() -> Value {
    Value::Mapping(Mapping::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn yaml(text: &str) -> Value {
        serde_norway::from_str(text).unwrap()
    }

    fn placeholders() -> Placeholders {
        Placeholders {
            seed_list: vec!["proxy:1".to_owned(), "proxy:2".to_owned()],
            values: BTreeMap::from([
                ("<dataDir>".to_owned(), "/data/mongot".to_owned()),
                ("<grpcPort>".to_owned(), "27028".to_owned()),
            ]),
        }
    }

    #[test]
    fn seed_list_becomes_a_list_or_a_joined_string() {
        let filled =
            placeholders().fill_value(yaml("{a: <proxySeedList>, b: 'x=<proxySeedList>'}"));
        assert_eq!(
            filled,
            yaml("{a: [proxy:1, proxy:2], b: 'x=proxy:1,proxy:2'}")
        );
    }

    #[test]
    fn a_seed_list_argument_repeats_per_entry() {
        assert_eq!(
            placeholders().fill_arg("--replicaSetHostPorts=<proxySeedList>"),
            [
                "--replicaSetHostPorts=proxy:1",
                "--replicaSetHostPorts=proxy:2"
            ]
        );
        assert_eq!(
            placeholders().fill_arg("--x=<dataDir>"),
            ["--x=/data/mongot"]
        );
    }

    #[test]
    fn placeholders_are_replaced_inside_strings() {
        let filled =
            placeholders().fill_value(yaml("{a: '0.0.0.0:<grpcPort>', d: ['<dataDir>/x']}"));
        assert_eq!(filled, yaml("{a: '0.0.0.0:27028', d: ['/data/mongot/x']}"));
    }

    #[test]
    fn merge_is_deep_replaces_scalars_and_lists_and_null_removes() {
        let merged = deep_merge(
            yaml("{a: {b: 1, c: 2}, l: [1, 2], gone: 1}"),
            yaml("{a: {c: 3, d: 4}, l: [9], gone: null}"),
        );
        assert_eq!(merged, yaml("{a: {b: 1, c: 3, d: 4}, l: [9]}"));
    }

    #[test]
    fn yaml_1_1_boolean_words_stay_strings() {
        let text = to_yaml(&yaml("metrics: {enabled: \"yes\", other: \"off\"}")).unwrap();
        assert_eq!(
            text,
            "{\n  \"metrics\": {\n    \"enabled\": \"yes\",\n    \"other\": \"off\"\n  }\n}"
        );
    }

    #[test]
    fn removes_a_dotted_path() {
        let mut value = yaml("{server: {grpc: {address: x, tls: {mode: disabled}}}}");
        remove_path(&mut value, "server.grpc.address");
        remove_path(&mut value, "missing.path");
        assert_eq!(value, yaml("{server: {grpc: {tls: {mode: disabled}}}}"));
    }
}
