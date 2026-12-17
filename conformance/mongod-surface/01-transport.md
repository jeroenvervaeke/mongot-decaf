# mongod surface: transport

The commands mongot sends to mongod that the transport scenarios in
[`../scenarios/01-transport.yaml`](../scenarios/01-transport.yaml) rely on or assert through
`expectReceived`. The transport area itself does not talk to mongod. What it needs from mongod is
indirect: health depends on replication being initialized, readiness reads and writes the
`__mdb_internal_search` metadata collections, and startup reads server info and topology.

All commands go through the Java driver, so each one also carries driver fields (`lsid`,
`$clusterTime`, `$db`, `txnNumber` for retryable writes, `ordered`, and so on). The scenarios match
those with `$$partial` and only pin the fields below, which come from mongot code. Paths are
relative to `src/main/java/com/xgen/mongot/`.

## Startup: server info

Sent by `MongoDbMetadataClient.refreshServerInfo` over the direct mongod connection, during
bootstrap and later refreshes.

| Command | Database | Shape mongot builds | Field mongot reads from the reply | Source |
|---|---|---|---|---|
| `buildInfo` | `admin` | `{ buildInfo: true }` (BSON boolean, from `new Document("buildInfo", true)`) | `versionArray`, each element read as int32 | `util/mongodb/MongoDbDatabase.java:47-72` |
| `replSetGetConfig` | `admin` | `{ replSetGetConfig: 1 }` (int32) | `config._id` as a string (the replica set name) | `util/mongodb/MongoDbDatabase.java:74-86` |

Failures of either are logged and turn into an empty value (`getOrLogException`,
`MongoDbDatabase.java:88-96`); they do not stop startup.

Scenario: `transport.startup.mongod-handshake`.

## Startup and periodic: topology

| Command | Database | Shape | Field read | Source |
|---|---|---|---|---|
| `getCmdLineOpts` | `admin` | `{ getCmdLineOpts: 1 }` (int32) | `parsed.sharding` present means sharded | `catalogservice/MongodTopologyMonitor.java:196-204` |

`MongodTopologyMonitor` refreshes every minute (`DEFAULT_REFRESH_INTERVAL`, line 41) and treats a
result older than three minutes as expired (`DEFAULT_EXPIRY`, line 42). `CatalogAccessGuard`
compares the result with `syncSource.router` before any catalog access, and the readiness check
calls it too (`config/provider/community/CommunityReadinessChecker.java:105-113`). On a replica
set `parsed` has no `sharding` key, which matches the base config (no `router`).

Scenario: `transport.startup.mongod-handshake`.

## Readiness and server state

Database `__mdb_internal_search` (`catalogservice/MetadataClient.java:38`). Collection names:
`serverState` (`catalogservice/DefaultServerState.java:20`), `indexCatalog`
(`catalogservice/AuthoritativeIndexCatalog.java:12`), `indexStats`
(`catalogservice/DefaultIndexStats.java:22`).

A server state document (`catalogservice/schema/ServerStateEntry.java:34-48`):

```
{ _id: <ObjectId, this server's id>, serverName: <string>, lastHeartbeatTs: <date>,
  ready: <bool>, shutdown: <bool> }
```

| When | Command | Shape mongot builds | Source |
|---|---|---|---|
| `/ready`, each call until ready | `find` on `serverState` | filter `{ _id: <serverId> }` | `CommunityReadinessChecker.java:115-116`, `DefaultServerState.java:75-78`, `ServerStateEntry.serverIdFilter` |
| `/ready`, a new server with no persisted readiness | `find` on `indexCatalog` | filter `{}` (list all definitions); memoized for 10 s | `CommunityReadinessChecker.java:52-53, 301-317` |
| `/ready`, same, when the server has indexes | `find` on `indexStats` | filter `{}`; memoized for 10 s | `CommunityReadinessChecker.java:54-55, 319-334` |
| `/ready` turns true | `update` on `serverState` | `updates: [ { q: { _id: <serverId> }, u: { $set: { ready: true } } } ]` | `CommunityReadinessChecker.java:164-170`, `ServerStateEntry.updateReadinessStatus` |
| metadata updater start, each run until it succeeds | `update` on `serverState` (driver `replaceOne` with upsert) | `updates: [ { q: { _id: <serverId> }, u: <full ServerStateEntry with shutdown false>, upsert: true } ]`; `ready` is the previous entry's `ready`, kept only if its heartbeat is under 15 minutes old | `config/provider/community/CommunityMetadataUpdater.java:194-206`, `DefaultServerState.java:34-36`, `ServerStateEntry.java:22, 108-120` |
| metadata updater, every run | `update` on `serverState` | `u: { $set: { lastHeartbeatTs: <now as date> } }` | `CommunityMetadataUpdater.java:285-288`, `ServerStateEntry.updateHeartbeatTs` |
| graceful stop | `update` on `serverState` | `u: { $set: { shutdown: true } }`, best effort | `CommunityMetadataUpdater.java:636-641`, `ServerStateEntry.updateShutdownStatus` |

`find` replies are parsed with `ServerStateEntry.fromBson`; documents that do not parse are skipped
with a warning (`DefaultServerState.java:53-66`), so a malformed entry reads as "no entry" and
`/ready` answers 503. Any error from the `find` itself propagates out of `isReady` and `/ready`
answers 500 (`server/http/ReadinessCheckRequestHandler.java:50-53`). Scenarios
`transport.ready.metadata-read-failure` and `transport.ready.sticky` inject that error with a proxy
fault on `find` against `__mdb_internal_search.serverState`; any non-retryable error reply works.

Scenarios: `transport.ready.no-indexes`, `transport.ready.metadata-read-failure`,
`transport.ready.sticky`, `transport.shutdown.marks-server-state`.

## Holding an index in initial sync

`transport.ready.index-building` and `transport.envoy.index-unavailable-retry-flag-off` need an
index that stays in `INITIAL_SYNC`. They delay every `find` and `aggregate` on `test.movies` by
120 s through the proxy. Which of the two commands the initial sync scan uses, and its exact shape,
is documented by the replication area (`replication/mongodb/common/FindCommandCollectionScanMongoClient.java`,
`replication/mongodb/common/AggregateCommandCollectionScanMongoClient.java`); the transport
scenarios only need both to be held. The change stream `aggregate` on the same namespace is held
too, which is harmless here because the index never leaves initial sync during the scenario.

## Health

`HealthManager` turns healthy once `ConfigManager.isReplicationInitialized()` is true
(`server/grpc/HealthManager.java:52-64`), which holds as soon as no live index has status
`UNKNOWN` (`config/manager/DefaultConfigManager.java:601-613`). With no indexes that needs nothing
from mongod. With indexes it depends on replication reaching mongod; see the replication area.
