//! The meters of the query pool, the cursors and the connections to mongod.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use mongodb::event::EventHandler;
use mongodb::event::cmap::CmapEvent;

use super::{Counter, Gauge, Tags, Timer, counter, counter_in, gauge, gauge_in, meters, timer_without_unit};

/// The pool's name in the tags of Micrometer's `ExecutorServiceMetrics`.
const POOL: Tags = &[("name", "executorMetrics")];
/// The pool's name in our own meters.
const EXECUTOR: Tags = &[("executor", "blocking-server-worker")];

meters! {
    /// What runs in this server.
    SERVER: Server {
        cursors: Arc<Gauge> = gauge("cursorManager.trackedCursors", &[]);
        running: Arc<Gauge> = pool("threads", "active");
        waiting: Arc<Gauge> = pool("tasks", "queued");
        room: Arc<Gauge> = pool("tasks", "queue.remaining");
        completed: Arc<Counter> = counter_in("tasks", &executor("completed"), POOL);
        waited: Timer = timer_without_unit(&executor("idle"), POOL);
        ran: Timer = timer_without_unit("blocking.server.worker.executor", POOL);
        rejected: Arc<Counter> = counter("loadShedding.rejected", EXECUTOR);
        cancelled: Arc<Counter> = counter("loadShedding.skippedDueToCancelledStream", EXECUTOR);
    }
}

fn executor(meter: &str) -> String {
    format!("blocking.server.worker.executor.{meter}")
}

fn pool(unit: &'static str, meter: &str) -> Arc<Gauge> {
    gauge_in(unit, &executor(meter), POOL)
}

impl Server {
    /// Shows how many queries can run and how many can wait. All workers exist from the start.
    pub fn set_pool_size(&self, workers: usize, queue: usize) {
        ["pool.core", "pool.max", "pool.size"].iter().for_each(|meter| pool("threads", meter).set_count(workers));
        self.room.set_count(queue);
    }
}

/// Counts the connections of the client `name` from the driver's events, in meters whose names
/// start with `prefix`. It has a pool per member, which are shown together, and clients with the
/// same name and prefix share their meters (`InstrumentedConnectionPoolListenerFactory`).
pub fn connection_meters(prefix: &str, name: &str) -> EventHandler<CmapEvent> {
    let tags = [("Scope", "replication"), ("clientName", name)];
    let meter = |meter: &str| gauge(&format!("{prefix}mongoClient.connectionPool.{meter}"), &tags);
    meter("minSize");
    let (max_size, open, used) = (meter("maxSize"), meter("connections"), meter("connectionsCheckedOut"));
    // The pools of one client have the same size, so a closed one takes off what it added.
    let size = AtomicU32::new(0);
    EventHandler::callback(move |event| match event {
        CmapEvent::PoolCreated(pool) => {
            let added = pool.options.and_then(|options| options.max_pool_size).unwrap_or(0);
            size.store(added, Ordering::Relaxed);
            max_size.add(added.into());
        }
        CmapEvent::PoolClosed(_) => max_size.add(-f64::from(size.load(Ordering::Relaxed))),
        CmapEvent::ConnectionCreated(_) => open.add(1.0),
        CmapEvent::ConnectionClosed(_) => open.add(-1.0),
        CmapEvent::ConnectionCheckedOut(_) => used.add(1.0),
        CmapEvent::ConnectionCheckedIn(_) => used.add(-1.0),
        _ => {}
    })
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use bson::Document;
    use mongodb::options::{ClientOptions, ServerAddress};

    use crate::fake_mongod::{self, hello};
    use crate::metrics::replication::Filled;

    struct Hello;

    impl fake_mongod::Answer for Hello {
        async fn answer(&self, _: Document, address: SocketAddr) -> Document {
            hello(address)
        }
    }

    #[tokio::test]
    async fn the_pools_of_materialized_views_count_apart() {
        let address = ServerAddress::parse(fake_mongod::start(Arc::new(Hello)).await.to_string()).unwrap();
        let client = |filled: Filled, connections| {
            crate::mongod::replication_client(ClientOptions::default(), address.clone(), "pools test", connections, filled.prefix())
                .unwrap()
        };
        let (indexes, views) = (client(Filled::Indexes, 8), client(Filled::Views, 4));
        for client in [&indexes, &views] {
            client.database("admin").run_command(bson::doc! {"ping": 1}).await.unwrap();
        }
        let text = crate::metrics::render();
        let tags = "{Scope=\"replication\",clientName=\"mongot pools test\"}";
        assert!(text.contains(&format!("\nmongot_mongoClient_connectionPool_maxSize{tags} 8.0\n")), "{text}");
        assert!(text.contains(&format!("\nmongot_autoEmbedding_mongoClient_connectionPool_maxSize{tags} 4.0\n")));
        assert!(text.contains(&format!("\nmongot_autoEmbedding_mongoClient_connectionPool_connections{tags} 1.0\n")));
    }
}
