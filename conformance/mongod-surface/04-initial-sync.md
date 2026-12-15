# mongod surface: initial sync

What mongot sends to mongod while it builds a new index generation, the exact command bodies,
what it reads from the replies, and how each reply or error changes what it does next. The
scenarios in [`../scenarios/04-initial-sync.yaml`](../scenarios/04-initial-sync.yaml) assert on
the proxy recording against this document.

Paths are relative to `src/main/java/com/xgen/mongot/`. Line numbers are at commit `f3e432cb`.

## Configuration that shapes the traffic

Community mongot (`CommunityConfig`) exposes only part of the initial sync configuration. The
rest is fixed at its defaults.

| Setting | Community YAML path | Default | Source |
|---|---|---|---|
| Natural-order scan | `advancedConfigs.replication.initialSync.bufferless.enableNaturalOrderScan` | `true` in community | `config/provider/community/CommunityReplicationConfig.java:255`, `config/provider/community/InitialSyncConfigMapper.java:19` |
| Parallel natural-order scan | not exposed | `false` | `replication/mongodb/initialsync/config/InitialSyncConfig.java:196`, mapper passes `Optional.empty()` |
| Partition count | not exposed | 4, clamped to [2, 32] | `InitialSyncConfig.java:115`, `InitialSyncPartitionPlanner.java` (`MIN_PARTITION_COUNT`, `MAX_PARTITION_COUNT`) |
| Scan window (`collectionScanTime`) | not exposed | 5 min | `InitialSyncConfig.java:106` |
| Change stream catch-up timeout | not exposed | 5 min | `InitialSyncConfig.java:109` |
| Change stream lag target | not exposed | 1 min | `InitialSyncConfig.java:112` |
| `avoidNaturalOrderScanSyncSourceChangeResync` | not exposed | `false` | `InitialSyncConfig.java:195` |
| Commit interval | `durability.commitIntervalMs` | 60 000 ms | `config/provider/community/CommunityDurabilityConfig.java:21`, `replication/mongodb/DurabilityConfig.java` |
| Concurrent initial syncs | `advancedConfigs.replication.mongodb.numConcurrentInitialSyncs` | `min(cpus, 2)` | `replication/mongodb/common/MongoDbReplicationConfig.java:421` |
| Pause all initial syncs | `advancedConfigs.replication.mongodb.pauseAllInitialSyncs` | `false` | `CommunityReplicationConfig.java:135`, `InitialSyncQueue.java:819` |
| Pause per index id | `advancedConfigs.replication.mongodb.pauseInitialSyncOnIndexIds` | `[]` | `InitialSyncQueue.java:510` |
| Excluded change stream fields | `advancedConfigs.replication.mongodb.excludedChangestreamFields` | `[]` | `ChangeStreamAggregateCommandFactory.java:86` |
| `matchCollectionUUIDForUpdateLookup` | not exposed | `true` in community | `replication/mongodb/common/CommonReplicationConfig.java:85` |
| `$changeStreamSplitLargeEvent` in initial sync | not exposed | `false` in community (steady state: `true`) | `CommonReplicationConfig.java:85` (4th argument) |
| Lucene field limit | `advancedConfigs.indexing.lucene.fieldLimit` | none, minimum 3 | `config/provider/community/CommunityIndexingConfig.java:96` |

Hard-coded delays that scenarios must wait out:

| Delay | Value | Source |
|---|---|---|
| Backoff before a resync (`REQUIRES_RESYNC`, `DOES_NOT_EXIST` without the feature flag) | 30 s | `replication/mongodb/ReplicationIndexManager.java:76`, `:1300` |
| Backoff before a resume (`RESUMABLE_TRANSIENT`) | 30 s, or a random full-jitter duration in `[0, 100 ms]` for code 462 | `ReplicationIndexManager.java:863`, `:1192`, `MongoDbReplicationConfig.java:28` |
| Session refresh period | 10 min | `replication/mongodb/common/DefaultSessionRefresher.java:34` |
| Shutdown wait for a scan, apply or commit worker before halting | 1 min | `replication/mongodb/initialsync/InitialSyncManager.java` (`SHUTDOWN_TIMEOUT`) |
| Partition planning budget | 5 s | `InitialSyncPartitionPlanner.java` (`STAGE_BUDGET`) |
| `$sample` `maxTimeMS` | 30 000 | `replication/mongodb/common/CollectionSamplingMongoClient.java` (`SAMPLING_MAX_TIME_MS`) |

Community feature flags that change the outcome (`featureflag/FeatureFlags.java:288`):
`SHUT_DOWN_REPLICATION_WHEN_COLLECTION_NOT_FOUND` is on, so a collection that cannot be resolved
at the start of a sync is terminal (`DOES_NOT_EXIST`, no retry). `RETAIN_FAILED_INITIAL_SYNC_DATA_ON_DISK`
is off, so every `REQUIRES_RESYNC` variant resyncs after the backoff and `FAILED` drops the index.
`PARALLEL_CHANGE_STREAM_READERS` is off, so steady state resumes with `startAfter`.

## Command envelope

Every command goes through the Java sync driver's `MongoDatabase.runCommand`. The driver adds
`$db`, `lsid` (explicit session for scan and change stream cursors, implicit otherwise) and
`$clusterTime` gossip, and may add `$readPreference` depending on the connection mode. The
scenario assertions in this area match the fields mongot builds and treat the envelope as out of
scope, except where a scenario names `lsid` explicitly. The runner must strip `$db`, `lsid`,
`$clusterTime`, `$readPreference` and `apiVersion` from recorded bodies before matching unless the
`last` document names them.

## Sequence of one sequential initial sync

Natural order is the community default. `_id` order differs only where noted.

| # | Command | Database | Sent by | When |
|---|---|---|---|---|
| 1 | `listCollections` with `filter: {"info.uuid": <collection UUID>}` | index database | `common/DefaultNamespaceResolver.java:32` | dispatcher picks the request (`initialsync/InitialSyncQueue.java:1027`) |
| 2 | `replSetGetStatus: 1` | `admin` | `initialsync/DefaultInitialSyncMongoClient.java:155` | fresh sync only, high water mark T0 (`BufferlessInitialSyncManager.java:235`, `:297`) |
| 3 | `fsync: 1` | `admin` | `DefaultInitialSyncMongoClient.java:169` | natural order only, fresh and resumed syncs (`BufferlessInitialSyncManager.java:327`) |
| 4 | parallel planning, see below | index database | `InitialSyncPartitionPlanner` | parallel enabled and fresh sync only |
| 5 | `listCollections` (same filter) | index database | `CollectionScanCommandMongoClient.java:110` | before each scan cursor is opened |
| 6 | `buildInfo: true` | `admin` | `common/AggregateCommandCollectionScanMongoClient.java:62` | natural order only, before each scan `aggregate` |
| 7 | scan `aggregate` | index database | `AggregateCommandCollectionScanMongoClient.java:53` | one per scan window |
| 8 | scan `getMore` | index database | `CollectionScanCommandMongoClient.java:175` | until cursor id 0 or the 5 min window ends |
| 9 | scan `killCursors` | index database | `CollectionScanCommandMongoClient.java:228` | only if the window ended with the cursor still open |
| 10 | `replSetGetStatus: 1` | `admin` | `BufferlessInitialSyncManager.java:661` | `stopAfterOpTime`, once per apply window |
| 11 | `listCollections` (same filter) | index database | `BufferlessChangeStreamApplier.java:264` | once, before the change stream is first opened |
| 12 | change stream `aggregate` | index database | `common/DefaultChangeStreamMongoClient.java` (`openCursor`) | once per sync attempt |
| 13 | change stream `getMore` | index database | `DefaultChangeStreamMongoClient.java:234` | while `stopAfterOpTime > HWM`; if the scan is unfinished, also until lag <= 1 min or 5 min passed, with a `replSetGetStatus` per check (`BufferlessChangeStreamApplier.java:576`) |
| 14 | repeat 5 to 13 (without 11 and 12) | | | while the scan is unfinished |
| 15 | change stream `killCursors` | index database | `DefaultChangeStreamMongoClient.java:268` | when the applier closes, after the last window |
| 16 | steady state `aggregate` with `$changeStream.startAfter` | index database | steady state area | after the first commit |

Writes from other mongot components (index catalog, `indexStats`, heartbeats) go to the
internal search database and do not match `ns: <db>.<collection>` matchers. `replSetGetStatus`,
`buildInfo` and `listCollections` are also sent by other components (`ReplicationOptimeUpdater`,
`MongoDbMetadataClient`, the community metadata updater), so counts on them use `$$gte`.

## Namespace resolution

```
{ listCollections: 1, filter: { "info.uuid": <BinData subtype 4> }, cursor: {} }
```

The filter is built by `util/mongodb/CollectionInfo.java:16`. The driver builds the rest of the
command. mongot reads the result with read concern majority set on the `MongoDatabase`
(`DefaultNamespaceResolver.java:38`); whether the driver sends `readConcern` on
`listCollections` is driver behaviour, so scenarios match this command with `$$partial`.

Outcomes (`DefaultNamespaceResolver.java`, `DefaultInitialSyncMongoClient.java:174`):

- no match: `NamespaceResolutionException`. At sync start it becomes `DOES_NOT_EXIST`
  (`DefaultInitialSyncMongoClient.java:184`), which with the community flag shuts replication down
  and commits a `DOES_NOT_EXIST`/`COLLECTION_NOT_FOUND` state (`ReplicationIndexManager.java:894`,
  `:1391`). Mid-sync (before a scan window, after a failed `getMore`) it becomes `DROPPED`
  (`InitialSyncException.java` `fromNamespaceResolutionException`).
- a different name: before a scan cursor or after a failed `getMore`, `REQUIRES_RESYNC`
  "collection name changed" (`initialsync/InitialSyncNamespaceChangeCheck.java`); before the
  change stream opens, `REQUIRES_RESYNC` "collection name changed after cursor was opened"
  (`DefaultInitialSyncMongoClient.java:134`). The resolved name is stored on the definition, so
  the next attempt scans the new name.
- a `MongoException`: `RESUMABLE_TRANSIENT` (`DefaultNamespaceResolver.java`, catch block).
- a view or timeseries entry: views are parsed but never match a UUID; timeseries collections are
  skipped (`util/mongodb/serialization/MongoDbCollectionInfo.java:36`).

## `replSetGetStatus`

```
{ replSetGetStatus: 1 }    on admin
```

mongot reads `optimes.readConcernMajorityOpTime.ts` (`util/mongodb/MongoDbReplSetStatus.java:24`).
The parser requires all four of `optimes.lastCommittedOpTime`, `readConcernMajorityOpTime`,
`appliedOpTime`, `durableOpTime`, each a document with `ts` (Timestamp) and `t` (Int64)
(`util/mongodb/serialization/MongoDbReplSetGetStatusInfoOpTimesProxy.java:46`,
`MongoDbReplSetGetStatusInfoOpTimesOpTimeProxy.java:29`). A missing or mistyped field is
`MongoDbInvalidReplStatusFormatException`, wrapped as `REQUIRES_RESYNC`
(`DefaultInitialSyncMongoClient.java:160`). A command error goes through the classification
below with phase `MAIN`.

## `fsync`

```
{ fsync: 1 }    on admin
```

Natural order only, once per sync attempt, before planning and before the first scan
(`BufferlessInitialSyncManager.java:327`). A `MongoCommandException` is counted in
`initialSyncManager.fsyncError{errorCode=<code name>,errorType=MongoCommandException}`
and ignored (`BufferlessInitialSyncManager.java:336`). Any other exception (socket,
timeout) fails the attempt through the classification below.

## `buildInfo` and the natural-order version gate

```
{ buildInfo: true }    on admin     (util/mongodb/MongoDbDatabase.java:49)
```

Sent before every natural-order scan `aggregate`. mongot reads `versionArray` as int32s. Any
failure is logged and treated as "no version", which the gate rejects. Natural order is allowed only for 8.0.14+,
8.2.1+, 8.3+ and 9+; 7.x, 8.1.x, 8.0.0-13 and 8.2.0 are rejected
(`AggregateCommandCollectionScanMongoClient.java:115`). A rejection is
`REQUIRES_RESYNC(UnsupportedMongoDbVersionException)`, which the index manager reads as "natural
order failed": it sets `isNaturalOrderScanSupported = false` for this manager and resyncs in
`_id` order after 30 s (`ReplicationIndexManager.java:796`). The flag lives until the manager is
recreated (process restart, index re-add).

The scenarios assume the replica set runs a version that passes this gate.

## Scan `aggregate`

Built by `util/mongodb/CollectionScanAggregateCommand.java:202` and serialized by
`util/mongodb/serialization/AggregateCommandProxy.java:88`, in this field order:

```
{
  aggregate: "<collection>",
  cursor: {},                                            # batchSize only for auto-embedding
  pipeline: [ <stages> ],
  hint: { $natural: 1 } | { _id: 1 },
  readConcern: { level: "majority", afterClusterTime: <HWM Timestamp> },
  $_requestResumeToken: true,                            # natural order only
  $_startAt: { $recordId: <Int64>, $initialSyncId: <UUID> }   # natural order, once a token exists
}
```

Pipeline (`CollectionScanAggregateCommand.java:221`, `initialsync/CollectionScanCursorFactory.java`):

| Order | Stage | Present |
|---|---|---|
| 1 | `{ $sort: { _id: 1 } }` | `_id` order |
| 2 | `{ $match: { $expr: { $gte: [ "$_id", <last _id> ] } } }`, `MinKey` on a fresh sync | `_id` order |
| 3 | `{ $addFields: { "<indexId hex>._id": "$_id" } }` | always (`common/MetadataNamespace.java`) |
| 4 | view stages, unchanged | index on a view (`common/ViewPipeline.java` `forRegularQuery`) |
| 5 | `{ $project: { <indexed paths>: 1, _id: 1, "<indexId hex>": 1 } }` | only when the definition allows a projection (`common/Projection.java`): not for `dynamic: true`, not for `storedSource: true` |

The `_id` lower bound is inclusive, so the last document of the previous window is read twice.
`$expr` is used so the comparison is not type bracketed (comment at
`CollectionScanAggregateCommand.java:205`).

The cursor runs inside an explicit `ClientSession` that is registered with the session refresher
(`DefaultInitialSyncMongoClient.java:252`) because `aggregate` has no `noCursorTimeout`
(comment in `CollectionScanCursorFactory.java`).

Reply handling (`AggregateCommandCollectionScanMongoClient.java:53`):

- `ok`, `operationTime`, `$clusterTime` and `cursor.{ns,id,firstBatch}` are required by the
  response codec (`util/mongodb/serialization/AggregateResponseProxy.java:30`). A missing one
  fails decoding; the driver surfaces it as a codec error, which is `REQUIRES_RESYNC` "presumed
  transient issue decoding response from mongod" (`InitialSyncException.java:210`).
- `cursor.id == 0`: the cursor is finished, and mongot re-runs namespace resolution because an
  empty first batch can mean the collection was dropped or renamed (`:91`).
- natural order and no `cursor.postBatchResumeToken`: `IDLFailedToParse` (40414) "Missing field
  postBatchResumeToken", built locally (`CollectionScanCommandMongoClient.java:274`), which is
  "natural order failed".
- resumed natural scan: the first token's `$initialSyncId` must be BinData and equal to the
  `$_startAt` one, else "Missing field initialSyncId" (natural order failed) or
  `InitialSyncIdMismatch` (8132701, resync in natural order) (`:255`).

## Scan `getMore`

```
{ getMore: <Int64 cursor id>, collection: "<collection>" }
```

No `batchSize` (only auto-embedding sets one), no `maxTimeMS`
(`util/mongodb/serialization/GetMoreCommandProxy.java:42`). Sent with the scan session. Reply
fields `ok`, `operationTime`, `$clusterTime`, `cursor.{ns,id,nextBatch}` are required
(`GetMoreResponseProxy.java:40`). In natural order every batch must carry a
`postBatchResumeToken` whose `$initialSyncId` is BinData and equal to the previous one
(`CollectionScanCommandMongoClient.java:200`, `:255`).

On any `MongoException` mongot runs namespace resolution before rethrowing (`:204`), so a drop
becomes `DROPPED` and a rename `REQUIRES_RESYNC` regardless of the error code mongod returned.

## Scan `killCursors`

```
{ killCursors: "<collection>", cursors: [ <Int64> ] }
```

Sent without the scan session, errors ignored (`CollectionScanCommandMongoClient.java:228`). Not
sent when the cursor reported id 0, because the client is then in state `CLOSED`.

## Resume token fields mongot decodes

### Natural-order scan token (`postBatchResumeToken` of a scan cursor)

mongot treats it as a document and reads two fields:

| Field | Type mongot expects | Use |
|---|---|---|
| `$recordId` | Int64, or null at end of scan on 8.2.1+ | stored as the resume position; a null `$recordId` is never stored, the previous token is kept (`initialsync/BufferlessCollectionScanner.java:246`) |
| `$initialSyncId` | BinData UUID (subtype 4) | must be present and constant across batches; missing or non-binary means "natural order failed"; a change means `InitialSyncIdMismatch` |

The whole document is sent back verbatim as `$_startAt` on resume
(`BufferlessCollectionScanner.java:169`). Parallel scans build `$_startAt` themselves from a
`$recordId` Int64 and the plan's `$initialSyncId` (`ParallelCollectionScanner.java:222`).

### Change stream token (`postBatchResumeToken` of the change stream cursor, `_data`)

`common/ResumeTokenUtils.java` decodes `_data` as hex:

- byte 0 must be `0x82` (KeyString Timestamp type byte); fewer than 9 bytes or another first byte
  is an error (`:23`, `:154`).
- bytes 1 to 8 are the cluster time as a big-endian Int64 (seconds in the high 32 bits, increment
  in the low 32 bits) (`:166`).
- `tryParseResumeTokenPrefix` also reads, after the timestamp: a version (KeyString non-negative
  int, at most 2); for version 0 one more integer; for versions 1 and 2 a token type (0 high water
  mark or 128 event), a `txnOpIndex`, and a `fromInvalidate` boolean byte (`0x6E` false, `0x6F`
  true). Everything after is opaque (`:66`, `:77`).

Uses during initial sync: after every change stream batch the high water mark is set to the
token's cluster time (`common/ChangeStreamDocumentUtils.java:273`). A token that does not decode
halts the JVM ("failed to parse optime out of resume token"). When the sync hands over,
`resumeSteadyState` decodes the final token again and publishes `inc - 1` as the replication
optime; failure there halts too ("failed to parse resume token",
`ReplicationIndexManager.java` `resumeSteadyState`).

Tokens are compared only for ordering in steady state (`BY_STREAM_POSITION`, case-insensitive
hex).

## Change stream `aggregate`

Built by `common/ChangeStreamAggregateCommandFactory.java:64` and
`util/mongodb/ChangeStreamAggregateCommand.java:239`:

```
{
  aggregate: "<collection>",
  cursor: { batchSize: 0.0 },              # Double, see AggregateCommandProxy.CursorProxy
  pipeline: [
    { $changeStream: {
        startAtOperationTime: <Timestamp>,
        fullDocument: "updateLookup",
        showMigrationEvents: true,
        matchCollectionUUIDForUpdateLookup: true } },     # dropped after the server rejects it
    { $addFields: { "fullDocument.<indexId hex>._id": "$fullDocument._id" } },
    <view stages rewritten for fullDocument>,             # index on a view
    { $project: { <excluded fields>: 0 } }                # excludedChangestreamFields non-empty
  ]
}
```

No `hint`, no `readConcern`, no `showExpandedEvents`, no indexed-fields `$project` (initial sync
uses `ChangeStreamMode.ALL_FIELDS`, `BufferlessChangeStreamApplier.java:287`), no
`$changeStreamSplitLargeEvent` in community.

`startAtOperationTime` (`BufferlessChangeStreamApplier.java:302`):

- fresh sync: T0 with `inc + 1`. The scan read a majority snapshot at or after T0, so events at
  T0 are already in it.
- resumed sync: the committed HWM, inclusive, because one transaction's events share an optime.

The change stream is opened once per attempt, on the first apply window, and kept for the whole
attempt. The initial reply must have an empty `firstBatch`; a non-empty one is an
`IllegalStateException` "aggregation response cursor had events even though batchSize 0 was
specified" (`DefaultChangeStreamMongoClient.java:218`), which is not an `InitialSyncException`, so
the index is failed and dropped.

## Change stream `getMore`

```
{ getMore: <Int64>, collection: "<collection>" }
```

No `batchSize` (only auto-embedding sets one) and no `maxTimeMS`, so the server's default await
applies (`DefaultChangeStreamMongoClient.java:234`). Every batch sets the resume info to its
`postBatchResumeToken` and the HWM to that token's time.

Events (`BufferlessChangeStreamApplier.java:490`):

| `operationType` | Effect |
|---|---|
| `insert`, `replace`, `delete` | applied |
| `update` | applied only if `updateDescription` touches an indexed path (`ChangeStreams.updateDescriptionAppliesToIndex`); the indexed copy is the `updateLookup` `fullDocument` |
| `drop`, `dropDatabase` | `DROPPED` |
| `rename` that overwrote this collection | `DROPPED` |
| any other `rename` | `REQUIRES_RESYNC` "collection was renamed" |
| `invalidate` | `REQUIRES_RESYNC` "witnessed invalidate event" |
| unknown type | `REQUIRES_RESYNC` "witnessed unknown change stream event: <type>" |

## Sessions and `refreshSessions`

Each scan window and the change stream cursor start their own `ClientSession` and register its
server session id with `DefaultSessionRefresher`. Every 10 min (fixed delay, first run 10 min
after the refresher starts) it sends, without a session:

```
{ refreshSessions: [ { id: <BinData subtype 4> }, ... ] }    on admin
```

(`common/DefaultSessionRefresher.java`, `util/mongodb/serialization/RefreshSessionsCommandProxy.java`).
Nothing is sent while no session is registered. Failures are counted and ignored. A session is
deregistered when its cursor client closes.

## Parallel natural-order scan (not reachable from community config)

Planning (`initialsync/InitialSyncPartitionPlanner.java`), fresh sync only, after `fsync`:

1. `{ collStats: "<collection>" }` (`util/mongodb/serialization/CollectionStatsCommandProxy.java`).
   Count below 30 000: sequential.
2. `{ find: "<collection>", hint: { $natural: 1 }, limit: 1, readConcern: { level: "majority", afterClusterTime: T0 }, $_requestResumeToken: true }`
   (`common/PartitionPlanningMongoClient.java` `captureInitialSyncId`; field order from
   `FindCommandProxy.java:91`). No BinData UUID `$initialSyncId` in the token: sequential.
3. `{ aggregate: "<collection>", cursor: { batchSize: 1000.0 }, pipeline: [ { $sample: { size: 1000 } }, { $project: { _id: 1 } } ], readConcern: { level: "majority" }, maxTimeMS: NumberLong(30000) }`
   (`CollectionSamplingMongoClient.java`, `util/mongodb/SamplingAggregateCommand.java`).
4. `{ find: "<collection>", projection: { _id: { $literal: 1 } }, filter: { _id: { $in: [ ... ] } }, limit: 1000, batchSize: 1000, readConcern: { level: "majority", afterClusterTime: T0 }, showRecordId: true }`
   in chunks of at most 5 MiB of `_id`s. Fewer than 800 resolved: redraw, up to 5 draws.
5. K-1 cut points; partition `i` scans `(lower, upper]`.

Every planning failure falls back to the sequential scan and is counted in
`initialSyncManager.partitionPlanningOutcome{outcome}`. The plan is committed at once.

Each window then runs one scan `aggregate` per unfinished partition, the same shape as the
sequential natural-order scan, with `$_startAt: { $recordId: <resume or lower bound>, $initialSyncId: <plan id> }`
and no `$_startAt` for the first partition's first window.

## Error classification

`InitialSyncException.wrapIfThrows` (`replication/mongodb/common/InitialSyncException.java:181`)
maps exceptions, then `ReplicationIndexManager.handleInitialSyncException`
(`ReplicationIndexManager.java:733`) acts. The driver turns a `{ok: 0}` reply into
`MongoCommandException`, except that "not primary" codes become `MongoNotPrimaryException`,
"node is recovering" codes become `MongoNodeIsRecoveringException` and 50 becomes
`MongoExecutionTimeoutException`. `MongoCursorNotFoundException` is never raised for these
`runCommand` cursors, so code 43 is an ordinary `MongoCommandException`.

| Reply | Type | Index manager action (community) |
|---|---|---|
| retryable code: 6, 7, 63, 89, 91, 133, 150, 189, 234, 262, 433, 462, 473, 489, 9001, 10107, 11600, 11602, 13388, 13435, 13436 (`util/mongodb/Errors.java:101`); socket errors, timeouts, pool cleared | `RESUMABLE_TRANSIENT` | wait 30 s (462: random up to 100 ms), then resume from the last commit if it holds initial sync resume info, else a fresh sync |
| 40415 "BSON field '$changeStream.matchCollectionUUIDForUpdateLookup' is an unknown field." | `RESUMABLE_TRANSIENT` | as above, and later change streams of this manager omit the field |
| 10334 `BSONObjectTooLarge` | `REQUIRES_RESYNC`, message "Unrecoverable replication error due to <PHASE> payload exceeding 16MB BSON limit. ..." outside `MAIN` | resync after 30 s |
| 291 with "notablescan" in the message | `FAILED` | index failed and dropped, status `FAILED` "replication failed (action=drop): Initial sync failed because collection scan is not allowed when notablescan is enabled. Disable notablescan and recreate the search index to proceed." |
| 8132701 `InitialSyncIdMismatch`, or a changed `$initialSyncId` | `REQUIRES_RESYNC` | counter `naturalOrderScanRetry{reason=initialSyncIdMismatched}`, resync after 30 s, still natural order |
| 40415 with "BSON field 'aggregate.$_startAt' is an unknown field" or "BSON field 'aggregate.$_requestResumeToken' is an unknown field"; 40414 with "Missing field"; version gate rejection | `REQUIRES_RESYNC` | natural order off for this manager, resync after 30 s in `_id` order |
| 411 `QueryRejectedBySettings` | `REQUIRES_RESYNC` | status message "Replication rejected by query settings: ... Details: <errmsg>" during the backoff, resync after 30 s |
| any non-retryable `MongoCommandException` on an index over a view | `REQUIRES_RESYNC` | status message "View pipeline error: ... :<errmsg>", resync after 30 s |
| 291 without "notablescan" | `REQUIRES_RESYNC` | counter `retriedInitialSyncDueToNoQueryExecutionPlans`, resync after 30 s |
| every other code, including 2, 26, 43, 50, 136, 175, 280, 286 | `REQUIRES_RESYNC` | resync after 30 s |
| malformed reply (missing required field) | `REQUIRES_RESYNC` | resync after 30 s |
| collection not found at start | `DOES_NOT_EXIST` | replication shut down, status `DOES_NOT_EXIST` |
| collection gone mid-sync, `drop`/`dropDatabase` event, rename onto this collection | `DROPPED` | index cleared, status `DOES_NOT_EXIST`, replication shut down |
| field limit exceeded | `FIELD_EXCEEDED` | status `FAILED` "Exceeded max limit: <reason>", marker committed, no retry after restart |
| non-`InitialSyncException` runtime error | none | index failed and dropped, status `FAILED` "replication failed (action=drop): <message>" |
| undecodable change stream token, first commit failure | none | JVM halt |

A resync clears the index and its commit data when the new attempt is enqueued
(`ReplicationIndexManager.java` `enqueueInitialSync`), not when the error happens. Until then the
periodic committer keeps committing while the status is `INITIAL_SYNC`, so a restart during the
backoff resumes from whatever resume info the failed attempt had committed.

## Durability, restart and resume

- Commits happen every `commitIntervalMs` while the status is `INITIAL_SYNC` or `STEADY`
  (`common/PeriodicIndexCommitter.java`). A graceful stop does not commit
  (`setCommitOnClose(false)`, `index/lucene/writer/SingleLuceneIndexWriter.java:202`), so
  `restart` and `kill` resume from the same point.
- Each scan batch stores (natural order) `{HWM, last non-null postBatchResumeToken}` or (`_id`
  order) `{HWM, last _id}`; each change stream batch stores `{HWM after the batch, last scan
  token}` (`BufferlessCollectionScanner.java:263`, `BufferlessChangeStreamApplier.java:584`).
- On start (`ReplicationIndexManager.java` `init`): empty commit data: fresh sync; initial sync
  resume info: resume (no `replSetGetStatus` for T0; scan from the token, change stream from the
  HWM inclusive); change stream resume info: steady state with `startAfter`.
- A natural-order token with natural order now unsupported: clear and fresh sync
  (`ReplicationIndexManager.java:636`). An `_id`-order token always resumes in `_id` order
  (`InitialSyncQueue.java:537`).

## What the proxy needs to record

For the assertions in this area the recording must keep, per command: the first key, `$db`, the
full body, the `lsid`, and the time it was received relative to the scenario steps. Some
scenarios capture values from recorded command bodies (`afterClusterTime`, `$_startAt`) and
compare later commands with them.
