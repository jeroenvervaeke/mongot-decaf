//! The refreshes of the sessions that keep the cursors of replication alive
//! (`DefaultSessionRefresher`).

use std::sync::{Arc, Weak};

use super::{Counter, Gauge, Quantiles, Timer, before_reading, counter, gauge, meters, timer};

const SCOPE: (&str, &str) = ("Scope", "replication");

meters! {
    SESSIONS: Sessions {
        refreshes: Arc<Counter> = counter("replication.sessionRefresher.refreshes", &[]);
        failed: Arc<Counter> = counter("replication.sessionRefresher.failedSessionRefreshes", &[SCOPE]);
        durations: Timer = timer("replication.sessionRefresher.sessionRefreshDurations", "seconds", &[SCOPE], Quantiles::Hidden);
        open: Arc<Gauge> = of_type("DEFAULT");
        views: Arc<Gauge> = of_type("AUTO_EMBEDDING");
    }
}

/// Shows how many sessions `count` finds while `owner` lives: the open ones of the sync source, of
/// indexes and of materialized views.
pub fn watch<T: Send + Sync + 'static>(owner: &Arc<T>, count: fn(&T) -> [usize; 2]) {
    let owner = Arc::downgrade(owner);
    before_reading(std::time::Duration::ZERO, move || {
        if let Some(owner) = Weak::upgrade(&owner) {
            let [open, views] = count(&owner);
            SESSIONS.open.set_count(open);
            SESSIONS.views.set_count(views);
        }
    });
}

fn of_type(kind: &str) -> Arc<Gauge> {
    gauge("replication.sessionRefresher.sessions", &[("replicationType", kind)])
}
