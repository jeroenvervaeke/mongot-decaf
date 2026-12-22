//! What the commands share: the parts of the server they can reach.

use crate::bulkhead::Bulkhead;
use crate::cursor::Cursors;
use crate::health::Health;
use crate::stream::StreamContext;

/// Everything a command can reach.
pub struct App {
    pub config: crate::config::Config,
    pub health: Health,
    pub store: crate::store::Store,
    pub indexes: std::sync::Arc<crate::indexes::Indexes>,
    pub topology: std::sync::Arc<crate::topology::Topology>,
    /// The embedding provider, when auto-embedding is on; it embeds query texts.
    pub embedder: Option<std::sync::Arc<crate::embedding::Embedder>>,
    /// The version of mongod at startup, when it could be read.
    pub mongod_version: Option<[i32; 3]>,
    pub server_state: std::sync::Arc<crate::server_state::ServerState>,
    /// Every open stream holds a clone, so the count of clones tells shutdown when they are done.
    pub open_streams: std::sync::Arc<()>,
    /// Set by the test health hook: from then on the health state follows the hook only.
    pub health_forced: std::sync::atomic::AtomicBool,
    pub cursors: Cursors,
    pub bulkhead: Bulkhead,
}

impl App {
    /// Kills the cursors a stream created, after a cancel or on a shadow stream.
    pub fn kill_stream_cursors(&self, context: &StreamContext) {
        if let Ok(owned) = context.cursors.lock() {
            owned.iter().for_each(|id| self.cursors.kill(*id));
        }
    }
}
