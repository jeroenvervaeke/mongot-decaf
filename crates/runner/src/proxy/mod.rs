//! The wire proxy between mongot and the replica set: one listener per member. It forwards
//! frames, rewrites `hello` replies to its own addresses, records every command and injects
//! faults.

mod connection;
mod rules;
mod tls;
pub mod wire;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;

pub use rules::{CommandMatcher, FaultAction, FaultRule, Recorded, Remaining, Transform};
pub use tls::{ProxyTls, TlsError};

/// The host name mongot uses for the proxy; the runner maps it to the proxy's address.
pub const PROXY_HOST: &str = "proxy";

/// A running proxy.
pub struct Proxy {
    state: Arc<State>,
    ports: Vec<u16>,
    listeners: Vec<JoinHandle<()>>,
}

/// State shared by the listeners and connections.
struct State {
    /// Where each member is reachable from the runner's host.
    upstreams: Mutex<Vec<SocketAddr>>,
    /// `host:port` of each member as the replica set config names it, and the proxy address
    /// that replaces it in `hello` replies.
    host_map: Mutex<Vec<(String, String)>>,
    faults: Mutex<Vec<FaultRule>>,
    /// Wakes the requests a fault is still delaying, when the faults are cleared.
    released: tokio::sync::Notify,
    recording: Mutex<Vec<Recorded>>,
    marks: Mutex<HashMap<String, u64>>,
    next_seq: AtomicU64,
    next_connection: AtomicU64,
    /// Bumped by `reset`, which ends every open connection.
    epoch: watch::Sender<u64>,
    /// Terminates TLS when a client opens with a TLS handshake.
    tls: Option<ProxyTls>,
}

/// The proxy could not start.
#[derive(Debug, thiserror::Error)]
#[error("cannot listen on {address}: {source}")]
pub struct BindError {
    address: String,
    source: std::io::Error,
}

impl Proxy {
    /// Listens on `bind_ip` with one port per member. `internal_hosts` are the members' names in
    /// the replica set config; `upstreams` are their addresses from the host.
    pub async fn start(
        bind_ip: &str,
        internal_hosts: Vec<String>,
        upstreams: Vec<SocketAddr>,
        tls: Option<ProxyTls>,
    ) -> Result<Self, BindError> {
        let (epoch, _) = watch::channel(0);
        let state = Arc::new(State {
            upstreams: Mutex::new(upstreams),
            host_map: Mutex::new(Vec::new()),
            faults: Mutex::new(Vec::new()),
            released: tokio::sync::Notify::new(),
            recording: Mutex::new(Vec::new()),
            marks: Mutex::new(HashMap::new()),
            next_seq: AtomicU64::new(0),
            next_connection: AtomicU64::new(0),
            epoch,
            tls,
        });
        let mut ports = Vec::new();
        let mut listeners = Vec::new();
        let mut host_map = Vec::new();
        for (member, internal) in internal_hosts.into_iter().enumerate() {
            let address = format!("{bind_ip}:0");
            let listener = TcpListener::bind(&address)
                .await
                .map_err(|source| BindError {
                    address: address.clone(),
                    source,
                })?;
            let port = listener
                .local_addr()
                .map_err(|source| BindError {
                    address: address.clone(),
                    source,
                })?
                .port();
            ports.push(port);
            host_map.push((internal, format!("{PROXY_HOST}:{port}")));
            listeners.push(tokio::spawn(connection::accept_loop(
                listener,
                member,
                Arc::clone(&state),
            )));
        }
        *lock(&state.host_map) = host_map;
        Ok(Self {
            state,
            ports,
            listeners,
        })
    }

    /// `proxy:<port>` for each member, the seed list mongot gets.
    pub fn seed_list(&self) -> Vec<String> {
        self.ports
            .iter()
            .map(|p| format!("{PROXY_HOST}:{p}"))
            .collect()
    }

    /// Points a member at a new address, after its container restarted on a new port.
    pub fn set_upstream(&self, member: usize, address: SocketAddr) {
        if let Some(slot) = lock(&self.state.upstreams).get_mut(member) {
            *slot = address;
        }
    }

    pub fn arm(&self, rule: FaultRule) {
        lock(&self.state.faults).push(rule);
    }

    /// Removes every armed fault and ends the delays of requests faults are holding, which then
    /// get their fault reply or go to the member.
    pub fn clear_faults(&self) {
        lock(&self.state.faults).clear();
        self.state.released.notify_waiters();
    }

    /// Names the current point of the recording.
    pub fn mark(&self, name: &str) {
        let seq = self.state.next_seq.load(Ordering::SeqCst);
        lock(&self.state.marks).insert(name.to_owned(), seq);
    }

    /// The sequence number of a mark, or `None` if no step set it.
    pub fn mark_seq(&self, name: &str) -> Option<u64> {
        lock(&self.state.marks).get(name).copied()
    }

    /// Every command recorded since `seq`, in order.
    pub fn recorded_since(&self, seq: u64) -> Vec<Recorded> {
        lock(&self.state.recording)
            .iter()
            .filter(|r| r.seq >= seq)
            .cloned()
            .collect()
    }

    /// The last `n` recorded commands, for failure reports.
    pub fn tail(&self, n: usize) -> Vec<Recorded> {
        let recording = lock(&self.state.recording);
        recording
            .iter()
            .skip(recording.len().saturating_sub(n))
            .cloned()
            .collect()
    }

    /// Clears faults, the recording and marks, and closes every open connection.
    pub fn reset(&self) {
        self.clear_faults();
        lock(&self.state.recording).clear();
        lock(&self.state.marks).clear();
        self.state.epoch.send_modify(|e| *e += 1);
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        for listener in &self.listeners {
            listener.abort();
        }
        self.state.epoch.send_modify(|e| *e += 1);
    }
}

/// Locks a mutex. A poisoned lock still holds consistent data here, because no code panics
/// while holding one.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
