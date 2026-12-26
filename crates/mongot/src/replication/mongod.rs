//! Raw commands to mongod: cursors that live in explicit sessions, and the failure classes.

use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use bson::{Bson, Document, Timestamp, doc};
use mongodb::ClientSession;
use mongodb::action::Action;
use mongodb::error::{Error, ErrorKind};
use mongodb::options::{SelectionCriteria, ServerAddress};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::limits::Wait;
use crate::bsonx::FromRaw;
use crate::metrics::replication::SYNCS;
use crate::metrics::sessions::{self, SESSIONS};
use crate::mongod::{Cluster, command_failed};

/// `Errors.RETRYABLE_ERROR_CODES`.
pub const RETRYABLE_CODES: [i32; 21] =
    [6, 7, 63, 89, 91, 133, 150, 189, 234, 262, 433, 462, 473, 489, 9001, 10107, 11600, 11602, 13388, 13435, 13436];
pub const IDL_FAILED_TO_PARSE: i32 = 40414;
pub const INITIAL_SYNC_ID_MISMATCH: i32 = 8_132_701;
/// Codes of causes that mongot finds itself; mongod never sends them.
pub const UNSUPPORTED_VERSION: i32 = -1;
pub const STREAM_EVENT: i32 = -2;
const NOT_A_COMMAND_ERROR: i32 = 0;
/// `Errors.OVERLOAD_REJECTION_ERROR_CODES`.
const OVERLOAD_CODES: [i32; 3] = [462, 473, 433];

/// Why an attempt failed: an error mongod answered with, or one of mongot's own.
#[derive(Debug, Clone)]
pub struct Cause {
    pub code: i32,
    pub name: String,
    pub message: String,
}

/// Shows the overload rejections of every phase and code from the start, as the reference does.
pub fn show_overload_rejections() {
    for (phase, code) in ["initialSync", "steadyState"].into_iter().flat_map(|phase| OVERLOAD_CODES.map(|code| (phase, code))) {
        drop(crate::metrics::counter("replication.overloadRejections", &[("phase", phase), ("code", &code.to_string())]));
    }
}

impl Cause {
    /// A cause that is not an error of a command.
    pub fn own(code: i32, message: &str) -> Self {
        Self { code, name: String::new(), message: message.to_owned() }
    }

    /// Counts a request that mongod refused because it is overloaded.
    pub fn count_overload(&self, phase: &str) {
        if OVERLOAD_CODES.contains(&self.code) {
            crate::metrics::count("replication.overloadRejections", &[("phase", phase), ("code", &self.code.to_string())]);
        }
    }

    /// True for the error of a server that does not know `matchCollectionUUIDForUpdateLookup`.
    pub fn rejects_match_collection_uuid(&self) -> bool {
        const TEXT: &str = "BSON field '$changeStream.matchCollectionUUIDForUpdateLookup' is an unknown field.";
        self.code == 40415 && self.message.contains(TEXT)
    }
}

/// As the Java driver words a command error.
impl std::fmt::Display for Cause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self { code: ..=NOT_A_COMMAND_ERROR, message, .. } => f.write_str(message),
            Self { code, name, message } => f.write_str(&command_failed(*code, name, message)),
        }
    }
}

/// How a replication attempt ended (`InitialSyncException.Type`).
#[derive(Debug, thiserror::Error)]
pub enum Failure {
    /// Resume from the last position after a backoff.
    #[error("transient error: {0}")]
    Transient(Cause),
    /// Start over from an empty index after a backoff.
    #[error("resync required: {0}")]
    Resync(Cause),
    /// A collection scan is forbidden by `notablescan`; retrying cannot help.
    #[error("replication failed (action=drop): {}", super::NOTABLE_SCAN)]
    NotableScan,
    /// An error outside the known classes: the index is failed and dropped.
    #[error("replication failed (action=drop): {0}")]
    Unexpected(String),
    #[error("Exceeded max limit: {0}")]
    Exceeded(String),
    #[error("the collection was dropped")]
    Dropped,
    #[error("the collection does not exist")]
    DoesNotExist,
    /// The index was retired: the server shuts down or the index is gone. Nothing more is
    /// written to it, so a restart goes on from its last commit.
    #[error("replication was shut down")]
    ShutDown,
    /// The target refused a write for good.
    #[error("{0}")]
    Rejected(String),
    /// A newer writer has written to the target.
    #[error("MV write rejected by fencing: a newer leader has written to this document")]
    Fenced,
}

impl Failure {
    pub fn malformed_reply() -> Self {
        Self::Resync(Cause::own(NOT_A_COMMAND_ERROR, "presumed transient issue decoding response from mongod"))
    }
}

impl From<anyhow::Error> for Failure {
    fn from(error: anyhow::Error) -> Self {
        Self::Unexpected(format!("{error:#}"))
    }
}

/// `InitialSyncException.wrapIfThrows`.
impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        let network = matches!(*error.kind, ErrorKind::Io(_) | ErrorKind::ConnectionPoolCleared { .. } | ErrorKind::ServerSelection { .. });
        let cause = match *error.kind {
            ErrorKind::Command(ref command) => {
                Cause { code: command.code, name: command.code_name.clone(), message: command.message.clone() }
            }
            _ => Cause::own(NOT_A_COMMAND_ERROR, &error.to_string()),
        };
        if network || RETRYABLE_CODES.contains(&cause.code) || cause.rejects_match_collection_uuid() {
            Self::Transient(cause)
        } else if cause.code == 291 && cause.message.contains("notablescan") {
            Self::NotableScan
        } else {
            Self::Resync(cause)
        }
    }
}

/// One batch of a cursor reply. The reference's codec requires every field that is not optional.
#[derive(Debug, Deserialize)]
#[serde(bound(deserialize = "T: FromRaw"))]
pub struct Batch<T> {
    id: i64,
    #[serde(rename = "ns")]
    _namespace: String,
    #[serde(alias = "firstBatch", alias = "nextBatch", deserialize_with = "crate::bsonx::raw_list")]
    pub documents: Vec<T>,
    #[serde(rename = "postBatchResumeToken")]
    pub token: Option<Document>,
}

#[derive(Deserialize)]
#[serde(bound(deserialize = "T: FromRaw"))]
struct CursorReply<T> {
    cursor: Batch<T>,
    #[serde(rename = "operationTime")]
    operation_time: Timestamp,
    #[serde(rename = "$clusterTime")]
    _cluster_time: Document,
}

/// A server cursor opened with a raw `aggregate`, read with raw `getMore`s in its own session.
pub struct Cursor {
    mongod: Mongod,
    database: String,
    collection: String,
    id: i64,
    session: ClientSession,
    /// The `operationTime` of the reply that opened the cursor.
    pub operation_time: Timestamp,
    /// The `batchSize` of every `getMore`; mongod's default without one.
    pub batch_size: Option<i32>,
    /// The member that holds the cursor, when the client has more than one.
    member: Option<SelectionCriteria>,
    /// Keeps the session in the set that `refreshSessions` covers.
    _session_id: Arc<Document>,
}

impl Cursor {
    pub fn is_open(&self) -> bool {
        self.id != 0
    }

    pub async fn more<T: FromRaw>(&mut self) -> Result<Batch<T>, Failure> {
        let mut command = doc! {"getMore": self.id, "collection": &self.collection};
        if let Some(size) = self.batch_size {
            command.insert("batchSize", size);
        }
        let session = Some(&mut self.session);
        let reply: CursorReply<T> = self.mongod.run_on(&self.database, command, session, self.member.clone()).await?;
        self.id = reply.cursor.id;
        Ok(reply.cursor)
    }

    /// Kills the cursor if the server still holds it and waits for the reply, whose errors are
    /// ignored as in the reference.
    pub async fn kill(mut self) {
        if self.is_open() {
            let command = self.kill_command();
            drop(self.mongod.run_on::<Document>(&self.database, command, None, self.member.clone()).await);
            self.id = 0;
        }
    }

    fn kill_command(&self) -> Document {
        doc! {"killCursors": &self.collection, "cursors": [self.id]}
    }
}

/// Kills the cursor if the server still holds it, also when its task is aborted. Errors are
/// ignored, as in the reference.
impl Drop for Cursor {
    fn drop(&mut self) {
        if let (true, Ok(runtime)) = (self.is_open(), tokio::runtime::Handle::try_current()) {
            let (mongod, database, member) = (self.mongod.clone(), std::mem::take(&mut self.database), self.member.take());
            let command = self.kill_command();
            // Nothing waits for the kill: the cursor's owner is already gone.
            drop(runtime.spawn(async move { mongod.run_on::<Document>(&database, command, None, member).await }));
        }
    }
}

/// The member of the replica set that replication reads from. The clients have connections of
/// their own for change streams, because those keep one busy for most of the time.
#[derive(Clone)]
pub struct Member {
    /// The host name of the member, without the port.
    pub host: String,
    /// For initial syncs, synonyms and everything else.
    pub sync: Mongod,
    pub streams: Mongod,
    /// "periodic optime fetcher" of the indexes' replication (`ReplicationOptimeUpdater`).
    pub optime: Mongod,
}

impl Member {
    pub fn new(host: String, sync: mongodb::Client, streams: Mongod) -> Self {
        let sync = Mongod::new(sync);
        let streams = Mongod { sessions: sync.sessions.clone(), ..streams };
        let optime = sync.clone();
        sessions::watch(&sync.sessions, open_sessions);
        Self { host, sync, streams, optime }
    }

    /// The same member, with its own client for the optime and the oplog window.
    pub fn with_optime(self, client: mongodb::Client) -> Self {
        Self { optime: Mongod::new(client), ..self }
    }

    /// The same member, for the replication of materialized views, whose sessions count apart.
    pub fn for_views(mut self) -> Self {
        (self.sync.for_views, self.streams.for_views) = (true, true);
        self
    }
}

/// The ids of the sessions that open cursors use, and whether a materialized view opened them.
type Sessions = Mutex<Vec<(Weak<Document>, bool)>>;

/// A connection pool of one client.
#[derive(Clone)]
pub struct Mongod {
    pub client: mongodb::Client,
    /// Picks the member for each cursor; `None` for a client of one member.
    cluster: Option<Cluster>,
    sessions: Arc<Sessions>,
    for_views: bool,
}

impl Mongod {
    pub fn new(client: mongodb::Client) -> Self {
        Self { client, cluster: None, sessions: Arc::default(), for_views: false }
    }

    /// Cursors on the member that the read preference allows when each opens, as the
    /// reference's steady state client over the whole replica set has them.
    pub fn over(cluster: Cluster) -> Self {
        Self { cluster: Some(cluster.clone()), ..Self::new(cluster.client) }
    }

    /// Runs a command body as it is and reads the reply as `T`.
    pub async fn run<T: DeserializeOwned>(
        &self,
        database: &str,
        command: Document,
        session: Option<&mut ClientSession>,
    ) -> Result<T, Failure> {
        self.run_on(database, command, session, None).await
    }

    /// `run` on the member that `member` selects; the primary without one.
    async fn run_on<T: DeserializeOwned>(
        &self,
        database: &str,
        command: Document,
        session: Option<&mut ClientSession>,
        member: Option<SelectionCriteria>,
    ) -> Result<T, Failure> {
        let _wait = Wait::on(&format!("the reply to {}", command.keys().next().map_or("a command", String::as_str)));
        let database = self.client.database(database);
        let action = database.run_command(command).optional(member, |action, member| action.selection_criteria(member));
        // The raw reply is read once, straight into `T`.
        let reply = match session {
            Some(session) => action.session(session).as_raw().await?,
            None => action.as_raw().await?,
        };
        bson::deserialize_from_slice(reply.as_bytes()).map_err(|_| Failure::malformed_reply())
    }

    /// Runs an `aggregate` or `find` command body and returns its cursor and first batch.
    pub async fn open<T: FromRaw>(&self, database: &str, command: Document) -> Result<(Cursor, Batch<T>), Failure> {
        let collection = command.values().next().and_then(Bson::as_str).unwrap_or_default().to_owned();
        // The command bodies carry their own read concern.
        let mut session = self.client.start_session().causal_consistency(false).await?;
        let session_id = Arc::new(session.id().clone());
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.retain(|(id, _)| id.strong_count() > 0);
            sessions.push((Arc::downgrade(&session_id), self.for_views));
        }
        // Waits for a member until server selection times out, as the reference does.
        let member = self.cluster.as_ref().map(|cluster| at(cluster.allowed().into_iter().next()));
        let reply: CursorReply<T> = self.run_on(database, command, Some(&mut session), member.clone()).await?;
        let cursor = Cursor {
            mongod: self.clone(),
            database: database.to_owned(),
            collection,
            id: reply.cursor.id,
            session,
            operation_time: reply.operation_time,
            batch_size: None,
            member,
            _session_id: session_id,
        };
        Ok((cursor, reply.cursor))
    }

    /// The current name of the collection with this UUID, `None` when it does not exist. Every
    /// error is transient (`DefaultNamespaceResolver`).
    pub async fn collection_name(&self, database: &str, uuid: bson::Uuid) -> Result<Option<String>, Failure> {
        let command = doc! {"listCollections": 1, "filter": {"info.uuid": uuid}, "cursor": {}};
        let found: CursorReply<Document> = match self.run(database, command, None).await {
            Err(Failure::Resync(cause)) => return Err(Failure::Transient(cause)),
            listed => listed?,
        };
        let is_collection = |info: &&Document| info.get_str("type").is_ok_and(|t| t == "collection");
        let collection = found.cursor.documents.iter().find(is_collection);
        Ok(collection.and_then(|info| info.get_str("name").ok()).map(str::to_owned))
    }

    /// The majority-committed optime of the sync source.
    pub async fn majority_optime(&self) -> Result<Timestamp, Failure> {
        let status: Document = self.run("admin", doc! {"replSetGetStatus": 1}, None).await?;
        let optimes = status.get_document("optimes");
        let majority = optimes.and_then(|optimes| optimes.get_document("readConcernMajorityOpTime"));
        majority.and_then(|optime| optime.get_timestamp("ts")).map_err(|_| Failure::malformed_reply())
    }

    /// Forces a checkpoint, which natural-order record ids need. A command error is counted
    /// and ignored, as in the reference.
    pub async fn fsync(&self) -> Result<(), Failure> {
        let _wait = Wait::on("the reply to fsync");
        let started = Instant::now();
        let Err(error) = self.client.database("admin").run_command(doc! {"fsync": 1}).await else {
            SYNCS.fsyncs.since(started);
            return Ok(());
        };
        SYNCS.failed_fsyncs.since(started);
        let ErrorKind::Command(ref command) = *error.kind else {
            return Err(error.into());
        };
        let tags = [("errorCode", &*command.code_name), ("errorType", "MongoCommandException")];
        crate::metrics::count("initialSyncManager.fsyncError", &tags);
        Ok(())
    }

    /// `versionArray` of `buildInfo`; any failure reads as no version.
    pub async fn version(&self) -> Option<Vec<i32>> {
        let info: Document = self.run("admin", doc! {"buildInfo": true}, None).await.ok()?;
        info.get_array("versionArray").ok()?.iter().map(Bson::as_i32).collect()
    }

    /// Extends the life of the sessions of open cursors. A failure is left to the next period.
    pub async fn refresh_sessions(&self) {
        let open = self.sessions.lock().map(|sessions| sessions.clone()).unwrap_or_default();
        let ids: Vec<Document> = open.iter().filter_map(|(id, _)| id.upgrade()).map(|id| (*id).clone()).collect();
        if ids.is_empty() {
            return;
        }
        SESSIONS.refreshes.inc();
        let started = Instant::now();
        let refreshed = self.run::<Document>("admin", doc! {"refreshSessions": ids}, None).await;
        SESSIONS.durations.since(started);
        if refreshed.is_err() {
            SESSIONS.failed.inc();
        }
    }
}

/// The sessions of cursors that are still open: of indexes, and of materialized views.
fn open_sessions(sessions: &Sessions) -> [usize; 2] {
    let open = |views: bool| move |(id, of_views): &&(Weak<Document>, bool)| *of_views == views && id.strong_count() > 0;
    sessions.lock().map_or([0, 0], |sessions| [sessions.iter().filter(open(false)).count(), sessions.iter().filter(open(true)).count()])
}

/// Selects the member at `address`, or none at all.
fn at(address: Option<ServerAddress>) -> SelectionCriteria {
    SelectionCriteria::Predicate(Arc::new(move |server| Some(server.address()) == address.as_ref()))
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::*;
    use crate::fake_mongod::{self, cursor, hello};

    struct OpenCursor;

    impl fake_mongod::Answer for OpenCursor {
        async fn answer(&self, command: Document, address: SocketAddr) -> Document {
            match command.keys().next().map(String::as_str) {
                Some("find") => cursor(7, vec![]),
                Some("killCursors") | Some("refreshSessions") => doc! {"ok": 1.0},
                _ => hello(address),
            }
        }
    }

    /// Remembers which member got each cursor command.
    #[derive(Default)]
    struct Recorded(std::sync::Mutex<Vec<(String, u16)>>);

    impl fake_mongod::Answer for Recorded {
        async fn answer(&self, command: Document, address: SocketAddr) -> Document {
            let name = command.keys().next().cloned().unwrap_or_default();
            self.0.lock().unwrap().push((name.clone(), address.port()));
            match name.as_str() {
                "find" => cursor(7, vec![]),
                _ => doc! {"cursor": {"id": 0_i64, "ns": "test.c", "nextBatch": []}},
            }
        }
    }

    #[tokio::test]
    async fn a_cursor_of_the_cluster_is_read_from_the_member_the_reader_allows() {
        let recorded = Arc::new(Recorded::default());
        let set = fake_mongod::replica_set(2, recorded.clone()).await;
        let options = mongodb::options::ClientOptions::builder().hosts(vec![ServerAddress::parse(set[0].to_string()).unwrap()]).build();
        let reader =
            crate::config::ReplicationReader { read_preference: crate::config::ReadPreference::SecondaryPreferred, tag_sets: vec![] };
        let cluster = Cluster::new(options, Some(reader), "test", 2).unwrap();
        while cluster.allowed().first() != Some(&ServerAddress::parse(set[1].to_string()).unwrap()) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let (mut cursor, _) = Mongod::over(cluster).open::<Document>("test", doc! {"find": "c"}).await.unwrap();
        cursor.more::<Document>().await.unwrap();
        let commands = recorded.0.lock().unwrap().clone();
        let cursor_commands: Vec<_> = commands.into_iter().filter(|(name, _)| name == "find" || name == "getMore").collect();
        assert_eq!(cursor_commands, [("find".to_owned(), set[1].port()), ("getMore".to_owned(), set[1].port())]);
    }

    #[tokio::test]
    async fn the_sessions_of_open_cursors_are_counted_and_refreshed() {
        let mongod = Mongod::new(fake_mongod::client(fake_mongod::start(Arc::new(OpenCursor)).await, 1));
        let (open, _) = mongod.open::<Document>("test", doc! {"find": "c"}).await.unwrap();
        let views = Mongod { for_views: true, ..mongod.clone() };
        let (of_view, _) = views.open::<Document>("test", doc! {"find": "c"}).await.unwrap();
        assert_eq!(open_sessions(&mongod.sessions), [1, 1]);
        let (refreshes, timed) = (SESSIONS.refreshes.get(), SESSIONS.durations.count());
        mongod.refresh_sessions().await;
        assert!(SESSIONS.refreshes.get() > refreshes && SESSIONS.durations.count() > timed);
        drop(open);
        assert_eq!(open_sessions(&mongod.sessions), [0, 1]);
        drop(of_view);
    }

    fn reply() -> Document {
        doc! {
            "cursor": {"id": 7_i64, "ns": "test.movies", "firstBatch": [{"_id": 1}], "postBatchResumeToken": {"a": 1}},
            "ok": 1.0,
            "operationTime": Timestamp { time: 1, increment: 1 },
            "$clusterTime": {"clusterTime": Timestamp { time: 1, increment: 1 }},
        }
    }

    #[test]
    fn reads_a_cursor_reply() {
        let reply: CursorReply<Document> = bson::deserialize_from_document(reply()).unwrap();
        assert_eq!(reply.cursor.id, 7);
        assert_eq!(reply.cursor.documents, vec![doc! {"_id": 1}]);
        assert_eq!(reply.cursor.token, Some(doc! {"a": 1}));
    }

    /// The reference reads such a document with a field `$numberLong`, as it is.
    #[test]
    fn a_document_that_looks_like_extended_json_is_read_as_it_is() {
        let tricky = doc! {"_id": 1, "n": {"$numberLong": "5"}, "d": [{"$date": "2020-01-01T00:00:00Z"}]};
        let mut reply = reply();
        reply.insert("cursor", doc! {"id": 0_i64, "ns": "test.c", "nextBatch": [tricky.clone()]});
        let bytes = bson::serialize_to_vec(&reply).unwrap();
        let read: CursorReply<Document> = bson::deserialize_from_slice(&bytes).unwrap();
        assert_eq!(read.cursor.documents, vec![tricky]);
    }

    #[rstest::rstest]
    #[case("operationTime")]
    #[case("$clusterTime")]
    #[case("cursor")]
    fn a_cursor_reply_needs_every_field(#[case] field: &str) {
        let mut reply = reply();
        reply.remove(field);
        assert!(bson::deserialize_from_document::<CursorReply<Document>>(reply).is_err());
    }
}
