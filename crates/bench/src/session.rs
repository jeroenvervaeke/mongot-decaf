//! `benchmarks/session.yaml`: the hosts, hardware and images of one benchmark session.

use std::path::{Path, PathBuf};

use serde::Deserialize;

/// The marker for a value that still has to be filled in.
const FILL: &str = "FILL";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Session {
    pub hosts: Hosts,
    pub instance_type: String,
    pub container: Container,
    pub mongod: Mongod,
    pub images: Images,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Hosts {
    /// SSH target of the host that runs mongot.
    pub mongot: String,
    pub replica_set: [String; 3],
    pub load_generator: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Container {
    pub cpus: f64,
    pub memory: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mongod {
    pub version: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Images {
    pub reference: String,
    pub candidate: String,
}

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("cannot read {0}: {1}")]
    Read(PathBuf, std::io::Error),
    #[error("{0} is not a session file: {1}")]
    Parse(PathBuf, serde_norway::Error),
    #[error("{0} still has FILL in: {1}")]
    Unfilled(PathBuf, String),
}

impl Session {
    /// Reads the session file; every `FILL` must have been replaced.
    pub fn load(path: &Path) -> Result<Self, SessionError> {
        let text =
            std::fs::read_to_string(path).map_err(|e| SessionError::Read(path.to_owned(), e))?;
        let session: Self =
            serde_norway::from_str(&text).map_err(|e| SessionError::Parse(path.to_owned(), e))?;
        let unfilled = session.unfilled();
        if unfilled.is_empty() {
            Ok(session)
        } else {
            Err(SessionError::Unfilled(path.to_owned(), unfilled.join(", ")))
        }
    }

    /// Reads the session file and accepts `FILL` values, for a run on one machine that does not
    /// use the hosts.
    pub fn load_unchecked(path: &Path) -> Result<Self, SessionError> {
        let text =
            std::fs::read_to_string(path).map_err(|e| SessionError::Read(path.to_owned(), e))?;
        serde_norway::from_str(&text).map_err(|e| SessionError::Parse(path.to_owned(), e))
    }

    /// The keys that still say `FILL`.
    pub fn unfilled(&self) -> Vec<&'static str> {
        let values = [
            ("hosts.mongot", self.hosts.mongot.as_str()),
            ("hosts.replicaSet[0]", self.hosts.replica_set[0].as_str()),
            ("hosts.replicaSet[1]", self.hosts.replica_set[1].as_str()),
            ("hosts.replicaSet[2]", self.hosts.replica_set[2].as_str()),
            ("hosts.loadGenerator", self.hosts.load_generator.as_str()),
            ("instanceType", self.instance_type.as_str()),
            ("mongod.version", self.mongod.version.as_str()),
            ("images.reference", self.images.reference.as_str()),
            ("images.candidate", self.images.candidate.as_str()),
        ];
        values
            .into_iter()
            .filter(|(_, v)| *v == FILL)
            .map(|(k, _)| k)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_committed_session_lists_what_is_unfilled() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../benchmarks/session.yaml");
        match Session::load(&path) {
            Err(SessionError::Unfilled(_, keys)) => {
                assert!(keys.contains("hosts.mongot"));
                assert!(keys.contains("images.candidate"));
                assert!(!keys.contains("images.reference"));
            }
            other => panic!("expected unfilled keys, got {other:?}"),
        }
    }
}
