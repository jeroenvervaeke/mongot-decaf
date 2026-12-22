//! Whether mongod is part of a sharded cluster, and the guard that stops catalog access when
//! that does not match the configuration (`MongodTopologyMonitor`, `CatalogAccessGuard`).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use bson::doc;

const REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const EXPIRY: Duration = Duration::from_secs(180);
const PROBE_WAIT: Duration = Duration::from_secs(2);

/// Why the catalog may not be used now. The text is shown to users.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TopologyError {
    #[error("cluster topology mismatch: cluster is sharded but syncSource.router is not configured in the mongot")]
    Sharded,
    #[error("cluster topology mismatch: cluster is a replica set but syncSource.router is configured in the mongot")]
    NotSharded,
    // The reference reports its driver exception with the class name.
    #[error("com.mongodb.MongoException: Topology cache is unavailable.")]
    Unavailable,
}

/// The last answer of mongod to `getCmdLineOpts`, refreshed every minute.
pub struct Topology {
    client: mongodb::Client,
    router_configured: bool,
    /// Whether the cluster is sharded, and when mongod said so.
    cache: Mutex<Option<(bool, Instant)>>,
}

impl Topology {
    pub fn new(client: mongodb::Client, router_configured: bool) -> Self {
        Self { client, router_configured, cache: Mutex::default() }
    }

    /// Asks mongod now and then every minute, until the task is aborted.
    pub async fn monitor(&self) {
        loop {
            self.probe().await;
            tokio::time::sleep(REFRESH_INTERVAL).await;
        }
    }

    /// Fails when the cluster is sharded and no router is configured, or the reverse, or when
    /// mongod has not answered for three minutes.
    pub async fn require_match(&self) -> Result<(), TopologyError> {
        if self.cached().is_none() {
            // A timeout leaves the cache empty, which is reported below.
            drop(tokio::time::timeout(PROBE_WAIT, self.probe()).await);
        }
        match self.cached().filter(|(_, at)| at.elapsed() <= EXPIRY) {
            None => Err(TopologyError::Unavailable),
            Some((sharded, _)) if sharded == self.router_configured => Ok(()),
            Some((true, _)) => Err(TopologyError::Sharded),
            Some((false, _)) => Err(TopologyError::NotSharded),
        }
    }

    fn cached(&self) -> Option<(bool, Instant)> {
        self.cache.lock().ok().and_then(|cache| *cache)
    }

    async fn probe(&self) {
        let reply = self.client.database("admin").run_command(doc! {"getCmdLineOpts": 1}).await;
        match (reply, self.cache.lock()) {
            (Ok(reply), Ok(mut cache)) => {
                let sharded = reply.get_document("parsed").is_ok_and(|p| p.contains_key("sharding"));
                *cache = Some((sharded, Instant::now()));
            }
            (Err(e), _) => {
                crate::error!("com.xgen.mongot.catalogservice.MongodTopologyMonitor", "Periodic topology refresh failed.", "stack_trace" => crate::log::chain(&e));
            }
            (Ok(_), Err(_)) => {}
        }
    }
}
