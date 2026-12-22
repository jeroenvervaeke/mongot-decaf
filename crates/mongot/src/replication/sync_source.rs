//! The member of the replica set that replication reads from. It is replaced once the read
//! preference has not allowed it for a while; everything that replicates then goes on from its
//! committed position (`CommunityConfigUpdater.getRefreshedSyncSourceConfig`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use mongodb::options::ServerAddress;
use tokio::sync::watch;

use super::limits::Wait;
use super::mongod::Member;
use crate::mongod::SyncHosts;
use crate::panics;

const CONFIG_CYCLE: Duration = Duration::from_secs(1);
/// How many config cycles in a row a member may be disallowed before it is replaced.
const MISSES: u32 = 5;
const SESSION_REFRESH_PERIOD: Duration = Duration::from_secs(600);

/// The clients for the member to read from now, `None` while no member matches the read
/// preference.
#[derive(Clone)]
pub struct SyncSource<T = Member>(watch::Receiver<Option<T>>);

/// What the clients of a member do every ten minutes.
pub trait Clients: Clone + Send + Sync + 'static {
    fn refresh(&self) {}
}

impl Clients for Member {
    fn refresh(&self) {
        let member = self.clone();
        drop(tokio::spawn(async move { member.sync.refresh_sessions().await }));
    }
}

impl<T: Clients> SyncSource<T> {
    /// Starts with `host` and follows `hosts` until the process ends. `connect` makes the
    /// clients for a member.
    pub fn follow(
        hosts: Arc<SyncHosts>,
        host: Option<ServerAddress>,
        connect: impl Fn(ServerAddress) -> Option<T> + Send + Sync + 'static,
    ) -> Self {
        let (current, source) = watch::channel(host.clone().and_then(&connect));
        drop(panics::spawn("failed to watch the sync source", watch_member(hosts, host, connect, current)));
        Self(source)
    }

    /// A source that always has this member.
    #[cfg(test)]
    pub fn fixed(member: T) -> Self {
        Self(watch::channel(Some(member)).1)
    }

    /// A source that never has a member, so that nothing replicates.
    #[cfg(test)]
    pub fn none() -> Self {
        Self(watch::channel(None).1)
    }

    /// The clients for the member now, if there is one.
    pub fn now(&self) -> Option<T> {
        self.0.borrow().clone()
    }

    /// The member to read from, once there is one.
    pub async fn member(&mut self) -> T {
        let _wait = Wait::on("a member of the replica set to read from");
        loop {
            if let Some(member) = self.0.borrow_and_update().clone() {
                return member;
            }
            self.replaced().await;
        }
    }

    /// Waits until another member takes over from the one that `member` gave last.
    pub async fn replaced(&mut self) {
        if self.0.changed().await.is_err() {
            // Nothing replaces the member any more: the process is ending.
            std::future::pending().await
        }
    }
}

async fn watch_member<T: Clients>(
    hosts: Arc<SyncHosts>,
    mut host: Option<ServerAddress>,
    connect: impl Fn(ServerAddress) -> Option<T>,
    current: watch::Sender<Option<T>>,
) {
    let (mut misses, mut refreshed) = (0, Instant::now());
    loop {
        tokio::time::sleep(CONFIG_CYCLE).await;
        let is_allowed = host.as_ref().is_some_and(|host| hosts.allows(host));
        misses = if is_allowed { 0 } else { misses + 1 };
        if host.is_none() || misses >= MISSES {
            misses = 0;
            // Without another member the old one stays: it may come back.
            if let Some(selected) = hosts.select() {
                host = Some(selected.clone());
                current.send_replace(connect(selected));
            }
        }
        if refreshed.elapsed() >= SESSION_REFRESH_PERIOD {
            refreshed = Instant::now();
            if let Some(member) = current.borrow().as_ref() {
                member.refresh();
            }
        }
    }
}
