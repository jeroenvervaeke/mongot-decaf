//! A real 3-node replica set in containers: start, reset between scenarios, data and admin steps.

mod commands;
mod data;
mod lifecycle;
mod members;
mod reset;

use std::time::Duration;

use mongodb::Client;

pub use commands::CommandError;
pub use data::{UpdateSpec, WriteOp};
pub(crate) use lifecycle::MEMBERS;
pub use lifecycle::{MemberTls, StartError};
pub use members::{MemberError, Target};
pub use reset::ResetError;

/// The replica set name.
pub const SET_NAME: &str = "rs0";
/// The user mongot authenticates as. Its password is a fixed test value.
pub const MONGOT_USER: &str = "mongotUser";
pub const MONGOT_PASSWORD: &str = "mongot-conformance";
/// The user the runner authenticates as.
const ROOT_USER: &str = "root";
const ROOT_PASSWORD: &str = "root-conformance";
/// The shared key file content for internal authentication.
const KEY_FILE: &str = "conformancekeyfileconformancekeyfile";
/// The port mongod listens on inside its container.
pub const MONGOD_PORT: u16 = 27017;
/// The oplog size every member starts with, in MB.
pub const OPLOG_SIZE_MB: u32 = 990;
/// How long any single command to mongod may take.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

/// A running replica set.
pub struct ReplicaSet {
    prefix: String,
    image: String,
    network: String,
    members: Vec<Member>,
    changed_parameters: Vec<reset::ChangedParameter>,
    /// Whether a scenario set query settings, which outlive the databases a reset drops.
    query_settings_set: bool,
}

/// One member: its container, its name on the network and a direct client from the host.
pub struct Member {
    pub container: String,
    /// The host name other containers use, such as `m1`.
    pub alias: String,
    /// The published port on the host.
    pub host_port: u16,
    client: Client,
    running: bool,
}

impl ReplicaSet {
    pub fn network(&self) -> &str {
        &self.network
    }

    pub fn members(&self) -> &[Member] {
        &self.members
    }

    /// `host:port` of each member as the replica set config names it.
    pub fn internal_hosts(&self) -> Vec<String> {
        self.members
            .iter()
            .map(|m| format!("{}:{MONGOD_PORT}", m.alias))
            .collect()
    }
}
