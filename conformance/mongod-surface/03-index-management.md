# mongod surface: index management

This file lists every command mongot sends to mongod for index management and the index
lifecycle, with the exact fields mongot controls. The scenarios that check these shapes are in
`../scenarios/03-index-management.yaml`. Citations are `path:line` relative to
`src/main/java/com/xgen/mongot/`.

Fields the Java driver adds to every command (`lsid`, `$clusterTime`, `txnNumber`,
`$readPreference`, `apiVersion` and similar) are outside the contract. A rewrite may send them or
not. The scenarios match command bodies with `$$partial` wherever the driver may add such
fields, and spell out every field that mongot itself decides.

## Clients

| Client | Built at | Application name | Target |
|---|---|---|---|
| Metadata client | `catalogservice/DefaultMetadataService.java:66-79` | `mongot metadata service` (`DefaultMetadataService.java:13`) | `syncSource.router` cluster URI if configured, else the replica set cluster URI (`util/mongodb/MongoClientBuilder.java:121-127`) |
| Topology monitor client | `catalogservice/MongodTopologyMonitor.java:40` | `MongodTopologyMonitor` | the mongod cluster |

The metadata client sends every catalog command to the database `__mdb_internal_search`
(`catalogservice/MetadataClient.java:38`). Every collection handle uses write concern
`{w: "majority"}` and read preference `primary` (`MetadataClient.java:273-278`). Metadata reads
set no read concern, so mongod applies its default.

## Collections

| Collection | Owner | Document shape |
|---|---|---|
| `indexCatalog` | `catalogservice/DefaultAuthoritativeIndexCatalog.java` | `catalogservice/schema/IndexEntry.java` |
| `indexStats` | `catalogservice/DefaultIndexStats.java` | `catalogservice/schema/IndexStatsEntry.java` |
| `serverState` | `catalogservice/DefaultServerState.java` | `catalogservice/schema/ServerStateEntry.java` |

### indexCatalog document

```
{
  _id: { collectionUuid: <Binary subtype 4>, indexName: <string> },   // unknown _id fields rejected
  indexId: <ObjectId>,
  schemaVersion: 1,                                                     // int32, CURRENT_WRITTEN_VERSION
  definition: <internal definition, see below>,
  customerDefinition: <the user's definition document>                  // optional on read, always written
}
```

The entry reader allows unknown top-level fields but not unknown `_id` fields
(`IndexEntry.java:33-37`, `IndexEntry.java:93-100`). An entry whose `_id` does not parse is
skipped with an error log, so it is invisible to every command.

The internal search definition written by mongot (`index/definition/SearchIndexDefinition.java:372-406`)
has, in this order: `indexID`, `name`, `database`, `lastObservedCollectionName`,
`collectionUUID` (Binary subtype 4), `view` (optional, `{name, effectivePipeline, exists}`),
`numPartitions` (always written), `mappings` (`{dynamic, fields}`), `analyzer`, `searchAnalyzer`,
`analyzers`, `synonyms`, `indexFeatureVersion` (4), `storedSource`, `typeSets`, `sort`,
`definitionVersion` (Int64), `definitionVersionCreatedAt` (string `yyyy-MM-dd'T'HH:mm:ss'Z'` in
GMT, `index/definition/IndexDefinition.java:112`), `definitionVersionId`,
`indexIDAtCreationTime` (omitted when equal to `indexID`), `autoEmbeddingDefinitionVersion`,
`materializedViewNameFormatVersion` (Int64 1). Optional fields are omitted when empty. The
scenarios pin only the fields listed in each scenario and use `$$partial` for the rest of the
internal definition, because the exact internal form of `mappings.fields` is a storage detail
that a rewrite may represent differently as long as it reads its own and Java's output.

### indexStats document

```
{
  _id: { serverId: <ObjectId>, indexId: <ObjectId> },
  type: "SEARCH" | "VECTOR_SEARCH",                    // upper underscore (IndexStatsEntry.java:38-39)
  mainIndex?: <DetailedIndexStats>,
  stagedIndex?: <DetailedIndexStats>
}

DetailedIndexStats = {
  status: { statusCode: <IndexStatusP.StatusCode>, message?: <string>, optime?: ..., reason?: ... },
  definition: <internal definition>,
  userDefinition?: <the user's definition>,
  synonymDetailedStatusMap?: { <synonym name>: { statusCode: <SynonymStatus>, message?: <string> } }
}
```

`statusCode` values are `UNKNOWN`, `DOES_NOT_EXIST`, `NOT_STARTED`, `INITIAL_SYNC`, `STALE`,
`RECOVERING_TRANSIENT`, `RECOVERING_NON_TRANSIENT`, `STEADY`, `FAILED`
(`catalogservice/schema/IndexStatusP.java:40-50`). An unknown value reads as `UNKNOWN`
(`IndexStatusP.java:67-72`). Search rows always carry `synonymDetailedStatusMap`, empty without
synonyms; vector rows never carry it (`catalogservice/IndexStatsEntryMapper.java:38-50`). A
synthesized FAILED slot for an unreadable catalog definition has no synonym map and uses the
catalog's raw definition with `customerDefinition` as `userDefinition`
(`IndexStatsEntryMapper.java:24-31`, `config/provider/community/CommunityMetadataUpdater.java:514-545`).

### serverState document

```
{ _id: <ObjectId>, serverName: <string>, lastHeartbeatTs: <Date>, ready: <bool>, shutdown: <bool> }
```

`serverName` is `<server.name>.<id hex>` when `server.name` is configured, else the id hex
(`config/provider/community/CommunityServerInfo.java:40`). The server id is persisted in the data
directory, so it survives a restart.

## Commands, by caller

### manageSearchIndex: createSearchIndexes

`server/command/management/aic/AicCreateSearchIndexesCommand.java`

1. Topology guard: no mongod command, reads the cached `getCmdLineOpts` result (see below).
2. `find` on `indexCatalog` with filter `{"_id.collectionUuid": <Binary 4>}`
   (`catalogservice/schema/IndexEntry.java:73`, `DefaultAuthoritativeIndexCatalog.java` `listIndexes(UUID)`).
3. `find` on `indexCatalog` with filter `{}` for the cross-collection invariants
   (`listIndexDefinitions()`).
4. One `insert` on `indexCatalog` per new index, in request order, each with one document:
   `{_id, indexId, schemaVersion: 1, definition, customerDefinition}`
   (`DefaultAuthoritativeIndexCatalog.java:32-35`, `MetadataClient.java:104-105`). Indexes that
   already exist with an equivalent definition are not inserted.
5. After a duplicate key error (11000), another `find` on `indexCatalog` with the UUID filter to
   decide whether the row that won is equivalent.

### manageSearchIndex: $listSearchIndexes

`server/command/management/aic/AicListSearchIndexesCommand.java`

1. `find` on `indexCatalog` with the UUID filter, or with `{}` when the testing flag is set and the
   target is `__mdb_internal_search.indexCatalog` (`AicListSearchIndexesCommand.java:84-87`, `185-188`).
2. `find` on `serverState` with the active-servers filter (`ServerStateEntry.java:62-69`):
   `{$and: [{lastHeartbeatTs: {$gt: <now - 2h>}}, {$or: [{shutdown: false}, {shutdown: null}]}]}`.
3. For each matching index, `find` on `indexStats` with `{"_id.indexId": <ObjectId>}`
   (`IndexStatsEntry.java:98`, `AicListSearchIndexesCommand.java:219-231`).

### manageSearchIndex: updateSearchIndex

`server/command/management/aic/AicUpdateSearchIndexCommand.java`

1. `find` on `indexCatalog` with the UUID filter.
2. `find` on `indexCatalog` with `{}` for the invariants.
3. `update` on `indexCatalog` with one statement:
   `{q: {_id: {collectionUuid, indexName}}, u: <full entry>, upsert: false}`, a replace
   (`DefaultAuthoritativeIndexCatalog.java:43-48`, `MetadataClient.java:116-122`). The new
   `definitionVersion` is the stored one plus 1, or 1 when none is stored
   (`AicUpdateSearchIndexCommand.java:187`).

### manageSearchIndex: dropSearchIndex

`server/command/management/aic/AicDropSearchIndexCommand.java`

1. `find` on `indexCatalog` with the UUID filter.
2. `delete` on `indexCatalog` with one statement `{q: {_id: {collectionUuid, indexName}}, limit: 1}`
   (`DefaultAuthoritativeIndexCatalog.java:60-61`, `MetadataClient.java:145-146`).

The local index and this server's `indexStats` row go later, through the config monitor and the
metadata updater.

### Config monitor (every 1 s)

`config/provider/community/CommunityConfigUpdater.java`

- `listCollections` on each database that has a view-backed index, with no filter
  (`util/mongodb/MongoDbDatabase.java:32`, `CommunityConfigUpdater.java:294-343`). When a view
  changed and is now invalid, `delete` on `indexCatalog` by key. When it changed and is still
  valid, `update` on `indexCatalog`: `{q: {_id: <key>}, u: {$set: {definition: <new internal definition>}}}`
  (`IndexEntry.java:91`, `DefaultAuthoritativeIndexCatalog.java:51-56`).
- `find` on `indexCatalog` with `{}` (`CommunityConfigUpdater.java:160`).

### Metadata updater (every 2 s with `--internalListAllIndexesForTesting`, else 30 s)

`config/provider/community/CommunityMetadataUpdater.java`; period chosen at
`config/provider/community/OnPremMongotBootstrapper.java:945`.

First successful run:

1. `createIndexes` on `indexStats`, twice, `{key: {"_id.serverId": 1}, background: true}` then
   `{key: {"_id.indexId": 1}, background: true}`, default names (`DefaultIndexStats.java:96-102`).
2. `find` on `serverState` with `{_id: <ObjectId>}`, then `update` on `serverState`:
   `{q: {_id}, u: {_id, serverName, lastHeartbeatTs, ready, shutdown: false}, upsert: true}`.
   `ready` is kept true only when the stored row says so and the server is still ready
   (`CommunityMetadataUpdater.java:196-204`, `CommunityServerInfo.java:52-55`).
3. `find` on `indexStats` with `{"_id.serverId": <ObjectId>}` to seed the cache.

Every run:

- Heartbeat: `update` on `serverState`, `{q: {_id}, u: {$set: {lastHeartbeatTs: <Date>}}}`
  (`ServerStateEntry.java:83-87`).
- Stats, only when the local stats changed: one unordered `delete` with a `{q: {_id: {serverId, indexId}}, limit: 1}`
  statement per removed index (`DefaultIndexStats.java:66-69`), and one unordered `update` with a
  `{q: {_id: {serverId, indexId}}, u: <full row>, upsert: true}` statement per changed index
  (`DefaultIndexStats.java:37-58`, `MetadataClient.java:168-178`). Failed writes are retried on
  the next run.
- Dropped collections, through `DroppedCollectionIndexCleaner`
  (`CommunityMetadataUpdater.java:97-99`, `:602-605`,
  `config/provider/community/DroppedCollectionIndexCleaner.java:62-190`): for indexes whose local
  status is `DOES_NOT_EXIST`, `find` on `serverState` with the active-servers filter
  (`DroppedCollectionIndexCleaner.java:84-91`), then `find` on `indexStats` with
  `{"_id.indexId": <ObjectId>}` (`DroppedCollectionIndexCleaner.java:136`). Only when every
  active server has a row whose main and staged slots are absent or `DOES_NOT_EXIST`, it runs
  `listCollections` on the index's database and sends a `delete` on `indexCatalog` by key for each
  index whose collection UUID is gone (`DroppedCollectionIndexCleaner.java:166-189`). With no
  active servers it does nothing.
- Stale servers, on the first run and then once an hour (`CommunityMetadataUpdater.java:104-105`,
  `245-275`): `find` on `serverState` with `{lastHeartbeatTs: {$lt: <now - 2h>}}`, then per stale
  server `delete` on `indexStats` with `{q: {"_id.serverId": <ObjectId>}, limit: 0}` and `delete`
  on `serverState` with `{q: {_id}, limit: 1}`.

Readiness and shutdown:

- Each HTTP `/ready` request, until one returns ready, runs `find` on `serverState` with
  `{_id: <ObjectId>}`. If the stored row is not yet ready, it also runs `find` on `indexCatalog`
  and on `indexStats` with `{}`, each cached for 10 s
  (`config/provider/community/CommunityReadinessChecker.java:52-55`, `:79-84`, `:116`, `:305`,
  `:323`). After the first ready answer it sends nothing.
- `update` on `serverState`, `{$set: {ready: true}}`, once the server is ready
  (`config/provider/community/CommunityReadinessChecker.java:164-167`).
- `update` on `serverState`, `{$set: {shutdown: true}}`, on a graceful stop
  (`CommunityMetadataUpdater.java:636-641`). A killed process sends nothing.

### Topology monitor

`catalogservice/MongodTopologyMonitor.java`

- `getCmdLineOpts: 1` on `admin`, at start and every 60 s (`MongodTopologyMonitor.java:95-96`,
  `198-203`). The cluster counts as sharded when the reply has `parsed.sharding`. The cached
  answer expires after 3 minutes. Every manage command and every metadata updater run checks it
  first (`catalogservice/CatalogAccessGuard.java:34-47`); a mismatch with `syncSource.router` fails
  the command with code 125 and skips the updater run. At bootstrap a mismatch crashes the
  process (`OnPremMongotBootstrapper.java:787-792`).

### Index builds

Building a generation scans the collection with an `aggregate` on the user collection under read
concern `majority`, and follows changes with change streams. The exact pipelines belong to the
replication area and are only matched here by `{command: aggregate, ns: <collection>}`, to delay a
staged build. `$listCatalog` and the oplog reads are out of scope for this area.

## Fault mapping used by the scenarios

| Fault | Mechanism | Expected mongot result |
|---|---|---|
| `insert` on `indexCatalog` fails | proxy reply `{ok: 0, code: 8000, errmsg}` | create: 125, `Error creating index '<name>': <driver message>` |
| `insert` returns `writeErrors` 11000 without a row | proxy reply | create re-reads and reports 125 |
| `update` on `indexCatalog` fails | proxy reply | update: 125 with the driver message |
| `delete` on `indexCatalog` fails | proxy reply | drop: 125 with the driver message |
| `find` on `indexCatalog`, `serverState` or `indexStats` fails | proxy reply, `times: always` | list: 125 with the driver message |
| `update` on `indexStats` always fails | proxy reply | no stats row, list shows `PENDING` with an empty `statusDetail` |
| `getCmdLineOpts` reports `parsed.sharding` | proxy reply, `times: 1` | 125 topology mismatch until the next refresh |
| `getCmdLineOpts` keeps failing | proxy reply, `times: always` | after 3 minutes, 125 `com.mongodb.MongoException: Topology cache is unavailable.` |
| collection scan held | proxy `delayMs` on the first `aggregate` on the collection | staged generation stays `PENDING` or `BUILDING` while main serves |

## Gaps in the scenario format

These came up while writing the scenarios. [scenario-format.md](../scenario-format.md) now covers
fixed collection UUIDs, `clearFaults`, `noStart`, `logs` matching, `$$ref` in `mongod` steps,
`$$repeat`, polling `expectReceived` through `wait.until`, the `hello` rewrite in the proxy and the
`hook: { health: unhealthy }` step. What is left:

- There is no step to create a view after setup or to change one with `collMod`. Views come only
  from `setup.mongod.views`; `dropCollection` drops them.
- Steps cannot run concurrently beyond one `async` client send per stream, so create races cannot
  be driven from outside.
- There is no "now" placeholder for dates, so simulated servers use a heartbeat in 2100 to stay
  active.
- The `ns` matcher is ambiguous for commands that target a database, such as `listCollections`
  and `getCmdLineOpts`; those scenarios match `$db` instead.
