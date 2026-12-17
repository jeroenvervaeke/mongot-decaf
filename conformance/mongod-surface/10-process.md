# mongod surface: process lifecycle

This file lists what a community mongot sends to the replica set at startup, on fixed periods
and at shutdown, independent of any index. Scenarios in `scenarios/10-process.yaml` assert these
commands from the proxy's recording with `expectReceived`. Index-specific traffic (collection
scans, change streams, synonym syncs, auto-embedding) is documented by the replication areas.

All paths are relative to `src/main/java/com/xgen/mongot/`. Line numbers are from the commit the
conformance suite was written against.

## Who sends what

mongot does not talk to mongod with hand-written wire messages. Every command goes through the
MongoDB Java driver (`org.mongodb:mongodb-driver-sync` 5.11.1,
`bazel/java/maven_search_systems.MODULE.bazel:90`). The driver owns the connection handshake,
SDAM monitoring and authentication. mongot code owns the commands it runs and the client options
it sets. A Rust mongot uses a different driver, so the suite asserts the mongot-owned parts
exactly and the driver-owned parts only as far as they are observable and stable.

### Driver-owned parts

| What | Shape in a recording | Notes |
|---|---|---|
| Connection handshake | `isMaster: 1, helloOk: true, client: {...}` | The Java driver sends `hello` only with a Stable API or load balancing. mongot sets neither. Scenarios match the name with `^(hello|isMaster)$`. |
| Client metadata | `client.application.name: "mongot <description>"` | The name comes from mongot (see below), the rest of `client` from the driver. |
| SCRAM auth | `speculativeAuthenticate: {saslStart: 1, mechanism: "SCRAM-SHA-256", db: <authSource>, ...}` in the handshake, then `saslContinue` on `<authSource>` | No explicit mechanism is set in the URI, so the driver negotiates and uses SCRAM-SHA-256 against a current server. |
| x509 auth | `speculativeAuthenticate: {authenticate: 1, mechanism: "MONGODB-X509", db: "$external"}` in the handshake | Requires TLS. |
| Monitoring | `hello` (after `helloOk`) on dedicated monitor connections, with `topologyVersion` and `maxAwaitTimeMS` against 4.4+ servers | Unauthenticated. Frequency is set per client by mongot (below). |

## Clients mongot creates

`MongoClientBuilder` sets `applicationName` to `"mongot " + description`
(`util/mongodb/MongoClientBuilder.java:223`). Defaults for non-replication clients: socket timeout
10 s (`MongoClientBuilder.java:456`), single-thread clients have at most 20 connections
(`:454`). Direct connections whose URI has no read preference get `retryWrites=false`, because
writes to the `local` database cannot be retried (`:333-337`).

| appName | Created in | Connects to | Purpose |
|---|---|---|---|
| `mongot initial sync host provider` | `config/provider/community/InitialSyncHostProvider.java:374` | the configured seed list, SDAM | Discovers members, picks the host for scans. `heartbeatFrequencyMS=5000`, `minHeartbeatFrequencyMS=500`, `localThresholdMS=100` (`:376-378`). |
| `mongot server info resolver` | `util/mongodb/MongoDbMetadataClient.java:71` | the selected member, `directConnection=true` | `buildInfo`, `replSetGetConfig`, `listCollections`, `replSetGetStatus`. |
| `mongot database metadata resolver` | `util/mongodb/MongoDbMetadataClient.java:63` | router if configured, else the replica set | Collection metadata that must go through mongos when sharded. |
| `mongot MongodTopologyMonitor` | `catalogservice/MongodTopologyMonitor.java:40` | the cluster | `getCmdLineOpts` probe. |
| `mongot mongot metadata service` | `catalogservice/DefaultMetadataService.java:13` | the cluster | Reads and writes `__mdb_internal_search`. The description already starts with "mongot", so the name repeats it. |
| `mongot initial sync and session refresh` | `replication/mongodb/MongoDbReplicationManager.java:678` | the selected member | Created with the replication manager. |
| `mongot steady state sync` | `replication/mongodb/MongoDbReplicationManager.java:798` | the cluster | Change streams. |
| `mongot mongos synonym sync` | `replication/mongodb/MongoDbReplicationManager.java:786` | router | Only with a router. |
| `mongot periodic optime fetcher` | `replication/mongodb/common/ReplicationOptimeUpdater.java:156` | the selected member | Replication lag. |

### Connection string options

Built in `config/provider/community/ConnectionInfoFactory.java`:

- Cluster URI: `readPreference=<replicationReader.readPreference>` and `directConnection=false`
  (`:100-101`), plus one `readPreferenceTags` per tag set (`:106-122`).
- Single-host URI for a direct member connection: `directConnection=true` and no read preference
  (`:75-86`).
- SCRAM: `readConcernLevel=majority`, `tls=<scramAuth.tls.enabled>`, username and password from
  `passwordFile` (trimmed, owner-only permissions), `authSource=<scramAuth.authSource>`
  (`:141-157`). `authSource` defaults to `admin`.
- x509: `readConcernLevel=majority`, `tls=true`, `authMechanism=MONGODB-X509`,
  `authSource=$external` (`:161-170`).

## Startup sequence

In `config/provider/community/OnPremMongotBootstrapper.java` order. Nothing is sent to mongod
before step 3.

1. Parse the config and set up logging (`:205-237`). No network.
2. Create `<dataPath>`, read or create `serverId.txt` (`:240-246`). No network.
3. `InitialSyncHostProvider` (`:259`) builds the SDAM client and waits up to 10 s for every seed
   to leave UNKNOWN (`InitialSyncHostProvider.java:306`). Traffic: handshake and monitoring
   `hello` on one connection per member. It logs "Topology discovery complete" or "Timed out
   waiting for full topology discovery; proceeding with partial view", then picks a member that
   matches the read preference ("Selected initial sync host").
4. Prometheus starts (`:279-284`). No network to mongod.
5. `MongoDbMetadataClient.refreshServerInfo` (`:333-335`), on the `server info resolver` client:
   - `{buildInfo: true}` on `admin` (`util/mongodb/MongoDbDatabase.java:57`). mongot reads
     `versionArray`. On failure it logs "failed to retrieve buildInfo from server" and continues.
   - `{replSetGetConfig: 1}` on `admin` (`MongoDbDatabase.java:84`). mongot reads `config._id`.
     On failure it logs "failed to retrieve rsId from server" and continues.
   - Skipped if no member was selected in step 3, because the direct client does not exist yet
     (`MongoDbMetadataClient.java:147-150`).
6. `MongodTopologyMonitor.start` (`:337-341`) schedules the first probe immediately:
   `{getCmdLineOpts: 1}` on `admin` (`catalogservice/MongodTopologyMonitor.java:202`). The cluster
   is sharded when the reply has `parsed.sharding`.
7. Bootstrap topology check (`:345`, `:784-799`). Waits up to 2 s for the probe
   (`MongodTopologyMonitor.java:43`). A mismatch with `syncSource.router` crashes. A driver error
   only logs "Bootstrap topology check skipped. mongod might not be available yet.Continuing
   bootstrap.".
8. Metadata service, config manager, metadata updater, servers (`:359-433`). The config manager
   reads `configJournal.json` and writes `dynamicFeatureFlagsJournal.json`. No network.
9. Start order (`:465-478`): config monitor, metadata updater, gRPC server, FTDC, system metrics,
   health check server. The first two start the periodic traffic below.

## Periodic traffic

| Period | Command | Namespace | Code |
|---|---|---|---|
| SDAM, 5 s per member | `hello` (monitor) | `admin` | `InitialSyncHostProvider.java:376` |
| 1 s | `find {filter: {}}` on the index catalog | `__mdb_internal_search.indexCatalog` | `CommunityConfigUpdater.java:160`, `catalogservice/DefaultAuthoritativeIndexCatalog.java:70-77`, period `OnPremMongotBootstrapper.java:130` |
| 1 s, only while indexes exist | `listCollections` per database used by an index | each user database | `CommunityConfigUpdater.java:307`, `MongoDbDatabase.java:32` |
| 1 min | `{getCmdLineOpts: 1}` | `admin` | `MongodTopologyMonitor.java:41`, `:95-96`, `:202` |
| 30 s, or 2 s with `--internalListAllIndexesForTesting` | metadata updater tick, below | `__mdb_internal_search.*` | `OnPremMongotBootstrapper.java:943-945`, `CommunityMetadataUpdater.java:111-116` |
| 1 h, inside a tick | stale entry cleanup: `delete` on `serverState` and `indexStats` for servers whose heartbeat is older than 2 h | `__mdb_internal_search.serverState`, `.indexStats` | `CommunityMetadataUpdater.java:54`, `catalogservice/schema/ServerStateEntry.java:21` |
| on `/ready` | `find` on `serverState` by `_id`; when not yet ready, `find` on `indexCatalog` and `indexStats` (memoized 10 s), then `update {$set: {ready: true}}` | `__mdb_internal_search.*` | `CommunityReadinessChecker.java:116-167` |

Every catalog operation first calls `CatalogAccessGuard.requireTopologyMatch`. A tick is skipped
with a log line when the topology is unknown or does not match, so the catalog commands above
stop while `getCmdLineOpts` fails.

### Metadata updater tick

All writes use `w: majority` and all reads use primary read preference
(`catalogservice/MetadataClient.java:277-278`).

First successful tick (`CommunityMetadataUpdater.java:140-150`):

1. Two `createIndexes` on `__mdb_internal_search.indexStats`, one per key, in this order
   (`catalogservice/DefaultIndexStats.java:96-103`):
   - `{key: {"_id.serverId": 1}, name: "_id.serverId_1", background: true}`
   - `{key: {"_id.indexId": 1}, name: "_id.indexId_1", background: true}`

   A failure logs "Failed creating index stats indexes. This typically indicates mongod has not
   started yet. We will backoff and retry on next run." and the tick ends.
2. `find {_id: <serverId>}` on `serverState`, then a replacement upsert
   (`catalogservice/DefaultServerState.java:34-35`):
   `update: "serverState", updates: [{q: {_id: <serverId>}, u: {_id: <serverId>, serverName,
   lastHeartbeatTs: <now>, ready: <prev.ready and heartbeat younger than 15 min>, shutdown:
   false}, upsert: true}]`. `serverName` is `<server.name>.<serverIdHex>`, or the id hex alone
   when `server.name` is unset.
3. Load this server's `indexStats` entries (`find {"_id.serverId": <serverId>}`) into the cache
   (`CommunityMetadataUpdater.java:221-229`).

Every later tick:

- `update: "serverState", updates: [{q: {_id: <serverId>}, u: {$set: {lastHeartbeatTs: <now>}}}]`
  (`CommunityMetadataUpdater.java:281-297`). Failure logs "error updating server status".
- `indexStats` upserts and deletes for this server's indexes whose status changed.
- Dropped collection cleanup, which may call `listCollections` on the databases of indexes
  (`DroppedCollectionIndexCleaner.java:170`).

### Other reads on the direct member connection

- `{replSetGetStatus: 1}` on `admin` (`util/mongodb/MongoDbReplSetStatus.java:41-46`) when a
  caller of `ReadConcernMajorityOpTimeProvider` needs the majority optime.

## Shutdown

The shutdown hook (`OnPremMongotBootstrapper.java:447-462`) stops components in this order. The
mongod-visible parts:

1. gRPC server stops accepting calls and drains for up to 60 s. No mongod traffic.
2. `metadataUpdater.stop()` sends one best-effort
   `update: "serverState", updates: [{q: {_id: <serverId>}, u: {$set: {shutdown: true}}}]`
   (`CommunityMetadataUpdater.java:119-124`).
3. `configManager.close()` stops replication, which closes change stream cursors
   (`killCursors`) and client sessions (`endSessions`), both driver-generated.
4. Metadata service, initial sync host provider and topology monitor clients close. The driver
   sends `endSessions` for pooled sessions.

A crash (`Crash.now`) halts the JVM without running the hook, so no `shutdown: true` update and no
`endSessions` are sent.

## Failure behaviour the recording can show

| Situation | What mongot sends | What mongot does |
|---|---|---|
| All members down at startup | Handshake attempts every 5 s per member (SDAM), no commands | Bootstrap continues after the 10 s discovery wait; catalog ticks log "Waiting for database to startup to initialize indexes..." |
| Wrong password or wrong `authSource` | Handshake with `speculativeAuthenticate`, then a failed `saslContinue` | `getCmdLineOpts` never succeeds, so catalog access is skipped and `/ready` stays 503 |
| User without `getCmdLineOpts` privilege | `getCmdLineOpts` fails with Unauthorized | Same as above; `createSearchIndexes` returns CommandFailed "com.mongodb.MongoException: Topology cache is unavailable." |
| Primary steps down | The next metadata writes go to the new primary after the driver rediscovers the topology | Heartbeats continue |
| `syncSource.router` set against a replica set | `getCmdLineOpts` without `parsed.sharding` | Crash at bootstrap |
