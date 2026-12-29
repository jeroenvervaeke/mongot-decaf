//! The stream a command arrives on: what its headers say, and which cursors it owns.

use std::sync::Mutex;

use tonic::metadata::MetadataMap;

use crate::errors::CommandError;

/// `SearchEnvoyMetadata`, sent by envoy in `search-envoy-metadata-bin`.
#[derive(Clone, Copy, PartialEq, prost::Message)]
struct SearchEnvoyMetadata {
    /// The stream comes from another shard's mongod, so this node must not answer with its data.
    #[prost(bool, tag = "1")]
    routed_from_another_shard: bool,
}

/// What a command needs to know about the stream it arrived on.
#[derive(Debug, Default)]
pub struct StreamContext {
    /// The unary method has no stream, so it skips the rules on who owns a cursor.
    pub unary: bool,
    /// Envoy sent the command before and it failed.
    pub is_retry: bool,
    pub envoy_in_path: bool,
    /// A router resolved the query before it sent it (`x-mongodb-materialized`).
    pub router_materialized: bool,
    /// `x-envoy-attempt-count` of `x-envoy-max-attempt-count`: envoy can retry while attempts are left.
    pub retries_left: bool,
    pub cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The authority's host ends in `-shadow`: envoy mirrors traffic to warm this node.
    pub shadow: bool,
    pub routed_from_another_shard: bool,
    /// The cursors of the stream's last command that created any.
    pub cursors: Mutex<Vec<i64>>,
}

impl StreamContext {
    pub fn from_request(metadata: &MetadataMap, authority: Option<&str>, unary: bool) -> Self {
        let envoy: Option<SearchEnvoyMetadata> = metadata
            .get_bin("search-envoy-metadata-bin")
            .and_then(|value| value.to_bytes().ok())
            .and_then(|bytes| prost::Message::decode(bytes).ok());
        // Both counts are 1 when absent or malformed, the maximum also when below 1.
        let count = |key: &str| metadata.get(key).and_then(|v| v.to_str().ok()?.parse::<i32>().ok());
        let attempts = count("x-envoy-max-attempt-count").filter(|max| *max >= 1).unwrap_or(1);
        let attempt = count("x-envoy-attempt-count").unwrap_or(1);
        Self {
            unary,
            is_retry: attempt > 1,
            envoy_in_path: metadata.contains_key("x-envoy-attempt-count"),
            router_materialized: metadata.contains_key("x-mongodb-materialized"),
            retries_left: attempt < attempts,
            cancelled: std::sync::Arc::default(),
            shadow: authority.is_some_and(is_shadow_authority),
            routed_from_another_shard: envoy.is_some_and(|e| e.routed_from_another_shard),
            cursors: Mutex::default(),
        }
    }

    /// `ServerCallHandler.handleMessage`: a command that addresses cursors runs only on a
    /// stream that created cursors, and only for the cursors of its last such command.
    pub fn check_owned(&self, command: &str, ids: &[i64]) -> Result<(), CommandError> {
        let owned = self.cursors.lock().map(|c| c.clone()).unwrap_or_default();
        if self.unary || (!owned.is_empty() && ids.iter().all(|id| owned.contains(id))) {
            return Ok(());
        }
        Err(CommandError::Message(match owned.is_empty() {
            true => "gRPC stream is broken".to_owned(),
            false => {
                format!("{command} addresses a cursor that was not created by this gRPC stream")
            }
        }))
    }
}

/// `SearchEnvoyMetadataInterceptor.isShadowAuthority`: the host, without a numeric port.
fn is_shadow_authority(authority: &str) -> bool {
    let numeric = |port: &str| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
    let host = authority.rsplit_once(':').filter(|(host, port)| !host.is_empty() && numeric(port));
    host.map_or(authority, |(host, _)| host).ends_with("-shadow")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case("mongot-shadow:27028", true)]
    #[case("mongot-shadow", true)]
    #[case("mongot-shadow:abc", false)]
    #[case("mongot:27028", false)]
    #[case("shadow-mongot", false)]
    fn recognises_shadow_authorities(#[case] authority: &str, #[case] shadow: bool) {
        assert_eq!(is_shadow_authority(authority), shadow);
    }
}
