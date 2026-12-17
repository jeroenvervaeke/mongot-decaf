# Mongod surface: steady-state replication and synonym sync

This page lists the commands mongot sends to mongod after initial sync: the steady-state change
stream, its getMore and killCursors, the mode selector's collStats and `$sample`, the synonym
collection scan and synonym change stream, and session refresh. For each one it gives the exact
shape mongot builds and how mongot reacts to the reply. Scenarios in
`../scenarios/05-steady-state.yaml` assert these shapes against the proxy recording.

The server's replies (event contents, resume token encoding, split fragments, invalidate
sequences) come from the real replica set and are not specified here.

Paths are relative to `src/main/java/com/xgen/mongot/`.

## Conventions

- "mongot sets" means the field is built by mongot code. The Java driver adds `$db`, `lsid`,
  `$clusterTime` and sometimes `$readPreference` to every command. Assertions should match those
  with `$$partial` at the top level and never pin them.
- Driver-built commands (getMore and killCursors on the steady-state cursor) are described from
  the driver's behaviour for the arguments mongot passes. The driver version is 5.11.1. Where a
  driver detail was not verified, it says so.

## Clients

| Use | Client | Read concern | Source |
| --- | --- | --- | --- |
| Steady-state change stream | `BatchMongoClient` built by `MongoClientBuilder.buildSyncBatchClient` | `majority` | `util/mongodb/MongoClientBuilder.java:281` |
| Synonym scan and synonym change stream | `MongoClient`, commands sent through `runCommand` | `majority` on the find only, set in the command body | `replication/mongodb/synonyms/SynonymSyncMongoClient.java:47-51` |
| Mode selector collStats and `$sample` | `runCommand` | `local` on `$sample`, none on collStats | `replication/mongodb/common/HeuristicChangeStreamModeSelector.java:204-221` |
| Session refresh | `runCommand` on `admin` | none | `replication/mongodb/common/DefaultSessionRefresher.java:145` |

All clients connect to `syncSource.replicaSet.hostAndPort`, which in the suite is the proxy seed
list, and the replication clients use read preference primary from
`syncSource.replicationReader.readPreference`, as set in `../base-config.yaml`.

## Steady-state change stream aggregate

One aggregate per index generation. With parallel readers on, one per partition (see below).

```js
{
  aggregate: "<collection>",            // the index's last observed collection name
  pipeline: [
    { $changeStream: {
        fullDocument: "updateLookup",             // ChangeStreamAggregateOperationFactory.java:56
        showMigrationEvents: true,                // ChangeStreamAggregateOperationFactory.java:60
        matchCollectionUUIDForUpdateLookup: true, // see "matchCollectionUUIDForUpdateLookup"
        startAfter: <resume token document>       // ChangeStreamAggregateOperationFactory.java:91
    } },
    { $addFields: { "fullDocument.<indexId hex>._id": "$fullDocument._id" } },   // MetadataNamespace.java:21
    /* view stages, if the index is on a view */
    /* indexed-fields $project, only in INDEXED_FIELDS mode */
    /* exclusion $project, only if excludedChangestreamFields is set */
    { $changeStreamSplitLargeEvent: {} }
  ],
  cursor: { batchSize: 0 },               // ChangeStreamAggregateOperationFactory.java:55
  maxTimeMS: <changeStreamMaxTimeMs>,     // default 1000
  readConcern: { level: "majority" }
}
```

Stage order is fixed in `replication/mongodb/common/ChangeStreamAggregateOperationBuilder.java:210-223`:
`$changeStream`, partition `$match`, metadata `$addFields`, view stages, indexed-fields `$project`,
exclusion `$project`, `$changeStreamSplitLargeEvent`.

Details:

- The `$changeStream` options are written in the order the factory sets them, so `startAfter`
  (or `startAtOperationTime`) comes last
  (`ChangeStreamAggregateOperationBuilder.java:229-268`).
- `startAfter` is always used for a single reader, including the first open after initial sync
  and every reopen. `startAtOperationTime` and `resumeAfter` are never sent by a single reader.
- `showExpandedEvents` is never set. The builder has a setter
  (`ChangeStreamAggregateOperationBuilder.java:254-256`) that steady state does not call.
- `$changeStreamSplitLargeEvent` is always present in community, because community fixes
  `enableSplitLargeChangeStreamEvents` to true
  (`replication/mongodb/common/CommonReplicationConfig.java:85`,
  `config/provider/community/MongoDbReplicationConfigMapper.java:34`).
- `maxTimeMS` comes from `advancedConfigs.replication.mongodb.changeStreamMaxTimeMs`, default 1000
  (`replication/mongodb/common/MongoDbReplicationConfig.java:23`). It is passed to the driver
  through `TimeoutSettings.withMaxTimeMS` (`util/mongodb/BatchMongoClient.java:123-125`), so the
  driver writes the field. Whether it is int32 or int64 on the wire was not verified.
- The aggregate goes to the database of the index's namespace.

### matchCollectionUUIDForUpdateLookup

Sent as `true` while the factory flag is on and the index manager has not removed it
(`replication/mongodb/steadystate/changestream/ChangeStreamMongoClientFactory.java:227-231`).
The builder omits the field when the value is false
(`ChangeStreamAggregateOperationBuilder.java:257-263`).

If the aggregate fails with code 40415 and a message containing
`BSON field '$changeStream.matchCollectionUUIDForUpdateLookup' is an unknown field.`
(`util/mongodb/Errors.java:155-161`), the index manager sets `removeMatchCollectionUuid`
(`replication/mongodb/ReplicationIndexManager.java:1136-1139`). Every later aggregate for that
manager omits the field.

### View stages

Built by `replication/mongodb/common/ViewPipeline.java`. Only `$addFields`, `$set` and `$match`
are supported view stages.

| View stage | Change stream stage | Source |
| --- | --- | --- |
| `{ $addFields: { f: e, g: h } }` or `{ $set: ... }` | `{ $addFields: { "fullDocument.f": { $let: { vars: { CURRENT: "$fullDocument" }, in: e } }, "fullDocument.g": { $let: ... } } }`, one stage per view stage, fields kept grouped | `ViewPipeline.java:81-108` |
| `{ $match: {} }` | nothing | `ViewPipeline.java:114-117` |
| `{ $match: { $expr: x } }` | `{ $addFields: { "fullDocument.<indexId>.deleted": { $cond: [ "$fullDocument.<indexId>.deleted", true, { $not: { $let: { vars: { CURRENT: "$fullDocument" }, in: x } } } ] } } }` | `ViewPipeline.java:111-153` |

A document whose metadata `deleted` flag is true is treated as a DELETE
(`replication/mongodb/common/ChangeStreamDocumentUtils.java:532-533`).

### Indexed-fields projection

Added only when the mode selector picks `INDEXED_FIELDS`
(`ChangeStreamAggregateOperationFactory.java:63`). The projection includes, with value 1:

- `fullDocument.<path>` for each indexed or stored path,
- `fullDocument._id`, `operationType`, `resumeToken`, `ns`, `documentKey`, `clusterTime`,
  `updateDescription`, `to` (`replication/mongodb/common/Projection.java:50-65`),
- `fullDocument.<indexId>` (`Projection.java:80`).

No projection is built when the root mapping is dynamic (`Projection.java:116-118`) or when stored
source includes every field.

The mode selector (`replication/mongodb/common/HeuristicChangeStreamModeSelector.java`) runs
every minute (line 34), but only for generations that have no mode yet (line 148). Once a
mode is chosen it sends nothing more for that generation. When no projection can be built it
picks `ALL_FIELDS` without sending anything (lines 177-187). Otherwise it sends collStats, and if
the count is at least 10,000 (lines 116, 244) it sends a `$sample` of 100 documents (line 119). It picks `INDEXED_FIELDS` when the average full
document is more than 8 times the average projected document (lines 130, 250). A view with a
`$match` skips sampling and stays `ALL_FIELDS`. When the mode changes, the client stack is rebuilt,
so the old cursor is killed and a new aggregate is sent with `startAfter`.

### Exclusion projection

If `advancedConfigs.replication.mongodb.excludedChangestreamFields` is non-empty, mongot adds
`{ $project: { <field>: 0, ... } }` in configuration order, after the indexed-fields projection
and before the split stage (`ChangeStreamAggregateOperationFactory.java:78-84`).

## Steady-state getMore and killCursors

The steady-state cursor is a driver `BatchCursor` opened by `BatchMongoClient.openCursor`. Each
poll is one driver `tryNext`, which issues at most one getMore.

```js
{ getMore: <cursor id, int64>, collection: "<collection>" }
```

- No `batchSize`: search indexes pass no getMore batch size
  (`ChangeStreamMongoClientFactory.java:160`). Only auto-embedding indexes set one
  (`replication/mongodb/common/ChangeStreamMongoCursorClient.java:199`).
- `maxTimeMS` on getMore follows the driver's `maxAwaitTimeMS`, which mongot never sets. I expect
  the field to be absent but did not verify it on the wire.

Mongot closes the cursor, and the driver sends
`{ killCursors: "<collection>", cursors: [ <id> ] }`, when:

- the TTL expires: after a batch, if the client is older than `changeStreamCursorMaxTimeSec`
  (default 1800, jittered by 10%,
  `ChangeStreamMongoClientFactory.java:272-274`), it closes and reopens with `startAfter` set to
  the batch's postBatchResumeToken
  (`replication/mongodb/steadystate/changestream/TimedChangeStreamClient.java:50-51`);
- the mode selector changes mode;
- the index manager shuts down or handles a steady-state exception.

## Parallel change stream readers

Only with the static feature flag `enableParallelChangeStreamReaders`
(`featureflag/Feature.java:102`), which is disabled by default and cannot be enabled from the
community config (`featureflag/FeatureFlags.java:288`). The default is 3 readers
(`replication/mongodb/common/MongoDbReplicationConfig.java:69`).

Each reader `i` of `N` sends the same aggregate with a partition stage right after `$changeStream`
(`ChangeStreamAggregateOperationBuilder.java:157-189`):

```js
{ $match: { $expr: { $cond: [
    { $in: [ "$operationType", [ "insert", "update", "replace", "delete" ] ] },
    { $eq: [ { $abs: { $mod: [
        { $toHashedIndexKey: { $_internalKeyStringValue: { input: "$documentKey._id" } } }, N ] } }, i ] },
    true ] } } }
```

Non-document events (drop, rename, invalidate) pass every reader's filter.

Readers open with `startAtOperationTime` set to the shared resume token's cluster time. If the
token comes from an invalidate event, they open with `startAfter` that token instead, so the
lifecycle event is not replayed
(`ChangeStreamMongoClientFactory.java:300-316, 363-389`).

## Reply handling

### Batches and resume tokens

Mongot reads `cursor.firstBatch` or `cursor.nextBatch`, `cursor.id` and
`cursor.postBatchResumeToken`. A batch without `postBatchResumeToken` is an error
(a `ChangeStreamCursorClientException`, handled as TRANSIENT).

The token committed after a batch
(`replication/mongodb/steadystate/changestream/ChangeStreamIndexManager.java:308-355`):

- empty batch: the postBatchResumeToken (lines 308-311);
- last event does not invalidate: the postBatchResumeToken;
- otherwise: the `_id` of the last non-invalidating event, so a DROP, DROP_DATABASE or RENAME is
  replayed on resume together with its INVALIDATE (lines 316-327).

While a split event is partially buffered, the token is the `_id` of the last complete event
(`replication/mongodb/common/SplitEventChangeStreamClient.java:128-140`).

### Events

Within a batch, events are applied newest first, keeping one per `documentKey`
(`ChangeStreamDocumentUtils.java:454-473`). An UPDATE that touches only paths that are neither
indexed nor stored is skipped and does not mark the key as processed, so an older event for the
same key in the batch still applies (`ChangeStreamDocumentUtils.java:575-590`). On a view every
update counts as applicable (`replication/mongodb/common/ChangeStreams.java:50-52`). An UPDATE
whose metadata `_id` is missing, which happens when `fullDocument` is null, is applied as a DELETE
(`ChangeStreamDocumentUtils.java:541-556`).

### Lifecycle events

Checked on the last two events of a batch
(`replication/mongodb/steadystate/changestream/DecodingExecutorChangeStreamIndexManager.java:475-537`):

| Events | Result | What mongot sends next |
| --- | --- | --- |
| `drop` or `dropDatabase` | DROPPED: status DOES_NOT_EXIST, reason INDEX_DROPPED, manager shut down (`ReplicationIndexManager.java:1652-1673`) | nothing more for this index |
| `rename` whose `to` is this index's namespace | DROPPED "collection overwritten" (`DecodingExecutorChangeStreamIndexManager.java:516-526`) | nothing more |
| `rename` to another namespace, then `invalidate` | RENAMED with the invalidate token (`ChangeStreamIndexManager.java:362-374`) | new aggregate on the destination collection with `startAfter` the invalidate token (`ReplicationIndexManager.java:1151-1174`) |
| `rename`, then anything but `invalidate` | REQUIRES_RESYNC "witnessed event of type %s after RENAME, expected INVALIDATE" | initial sync |
| `rename` with no destination | NON_INVALIDATING_RESYNC | rebuild, see below |
| `invalidate` alone | INVALIDATED | new aggregate with `startAfter` the invalidate token |

### Errors

`replication/mongodb/common/SteadyStateException.java:167-178` and
`ReplicationIndexManager.java:1052-1190`:

| Error | Classification | Effect |
| --- | --- | --- |
| 10334 BSONObjectTooLarge | NON_INVALIDATING_RESYNC with `BSON_TOO_LARGE_MESSAGE` | status RECOVERING_NON_TRANSIENT (external STALE, then BUILDING once a rebuild is staged), index stays queryable, rebuild by a new initial sync (`ReplicationIndexManager.java:1229`) |
| 136, 280, 286 (`Errors.java:140-145`) | NON_INVALIDATING_RESYNC | same as above |
| a split event that cannot be reassembled | NON_INVALIDATING_RESYNC | same as above |
| 40415 with the unknown-field message | TRANSIENT | as below, and `matchCollectionUUIDForUpdateLookup` is dropped from later aggregates |
| any other `MongoException`, a closed connection, a missing postBatchResumeToken | TRANSIENT | status unchanged, except that code 411 and, on a view, a non-retryable command error set RECOVERING_TRANSIENT with the error message (`ReplicationIndexManager.java:1107-1131`); new aggregate with `startAfter` the in-memory resume token after 30 s, or a random delay up to 100 ms for code 462 (`ReplicationIndexManager.java:81`, `:1192-1196`) |
| 462 or 433 on getMore, with `retryThrottledGetMoreOnSameCursor` on | throttled | getMore retried on the same cursor, up to 5 times (`util/mongodb/Errors.java:115-116`, `replication/mongodb/common/ChangeStreamThrottlingRetry.java:35`) |

A failed aggregate is not retried on the same client
(`ChangeStreamMongoCursorClient.java:160-164`). It goes through the TRANSIENT path.

## Synonym collection sync

Each synonym mapping `{ name, analyzer, source: { collection } }` syncs its source collection, in
the index's database, independently of the index's change stream.

### Scan

```js
{ find: "<synonym collection>", noCursorTimeout: true, readConcern: { level: "majority" } }
```

Built by `replication/mongodb/synonyms/SynonymSyncMongoClient.java:47-51`. `FindCommandProxy`
writes only the fields that are set (`util/mongodb/serialization/FindCommandProxy.java:95-120`), so
there is no `filter`, `sort`, `projection`, `batchSize` or `limit`. Further batches are getMores
on that cursor. Every scan reads the whole collection.

### Change stream

```js
{
  aggregate: "<synonym collection>",
  pipeline: [ { $changeStream: { startAtOperationTime: <Timestamp> } } ],   // or { startAfter: <token> }
  cursor: { batchSize: 1.0 }
}
```

- `batchSize` is a BSON double (`util/mongodb/serialization/AggregateCommandProxy.java:81`).
  The value is 1 (`SynonymSyncMongoClient.java:62`).
- `startAtOperationTime` is the scan's operation time (line 66). `startAfter` is the last
  postBatchResumeToken (line 70).
- No `fullDocument`, `showMigrationEvents` or other options, no other stages
  (`util/mongodb/ChangeStreamAggregateCommand.java:263-274`) and no `maxTimeMS`
  (lines 276-285). The driver may add `readConcern` from client defaults, which I did not verify.

The first poll reads the aggregate's `firstBatch`. A later poll sends
`{ getMore: <int64>, collection: "<synonym collection>" }` with no `batchSize` or `maxTimeMS`
(`replication/mongodb/common/DefaultChangeStreamMongoClient.java:234-238`). Before each poll the
client is reset if the high-water mark changed
(`replication/mongodb/synonyms/ResettableChangeStreamClient.java:99-112`), which sends
`{ killCursors: "<synonym collection>", cursors: [ <id> ] }`
(`DefaultChangeStreamMongoClient.java:273-277`) and opens a new aggregate with `startAfter`.
An empty poll stores its postBatchResumeToken as the new mark
(`replication/mongodb/synonyms/SynonymChangeStreamRequest.java:75`), so in practice most polls
reopen the stream.

Polls run every 10 s (`replication/mongodb/synonyms/SynonymMappingManager.java:38`).

### Reactions

| Outcome | Effect | Source |
| --- | --- | --- |
| Poll returns any event | mapping goes to READY_UPDATING (from INVALID: SYNC_ENQUEUED), then a full scan | `SynonymChangeStreamRequest.java:67-73`, `SynonymMappingManager.java:352` |
| Scan finds an invalid synonym document | mapping INVALID, external FAILED, message from `SynonymMappingException`; polling continues so a fix is picked up | `SynonymDocumentIndexer.java:164-167`, `SynonymMappingManager.java:404-411` |
| Scan exceeds the per-collection document limit | same as invalid, message `Synonym document field limit exceeded: %s > %s` | `SynonymDocumentIndexer.java:58-65` |
| Error 26 NamespaceNotFound | mapping cleared and READY | `SynonymSyncException.java:33-34`, `SynonymMappingManager.java:418-434` |
| Retryable codes, 43, 136, 280, 286, 175, ShardNotFound, or any other Mongo error | TRANSIENT: mapping unchanged, full scan after 30 s | `SynonymSyncException.java:40-49, 175-186`, `SynonymMappingManager.java:39, 444-447` |

Synonym mappings keep no durable state, so every start begins with a scan
(`SynonymMappingManager.java:264-267`).

## Mode selector commands

```js
{ collStats: "<collection>" }
```

From `replication/mongodb/common/CollectionStatsMongoClient.java:22-25` and
`util/mongodb/serialization/CollectionStatsCommandProxy.java:10`.

```js
{
  aggregate: "<collection>",
  pipeline: [ { $sample: { size: 100 } }, /* view $addFields/$set stages */, { $project: { ... } } ],
  cursor: { batchSize: 100 },
  readConcern: { level: "local" },
  maxTimeMS: NumberLong(30000)
}
```

From `replication/mongodb/common/CollectionSamplingMongoClient.java:18, 40-59` and
`util/mongodb/SamplingAggregateCommand.java:110-137`. `maxTimeMS` is int64 here because mongot
writes it itself (`AggregateCommandProxy.java:111`). Only sent when collStats reports at least
10,000 documents. The cursor batch size type follows `AggregateCommandProxy.java:81`, so it is a
double.

## Session refresh

```js
{ refreshSessions: [ <session id document>, ... ] }   // on admin
```

Sent every 10 minutes (`replication/mongodb/common/DefaultSessionRefresher.java:34, 145`,
`util/mongodb/serialization/RefreshSessionsCommandProxy.java:31`). Scenarios do not assert it,
but the proxy recording will contain it in long runs.

## Ambiguities

- The BSON width of `maxTimeMS` on the steady-state aggregate is chosen by the driver. Scenarios
  only check presence.
- Whether the driver adds `maxTimeMS` to steady-state getMores was not verified on the wire.
- Fixed collection UUIDs require the runner to create collections with a chosen UUID, for example
  through `applyOps` with `ui`, which needs `enableTestCommands`.
