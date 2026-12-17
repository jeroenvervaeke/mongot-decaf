# mongod surface for the cursors area

This file lists the commands mongot sends to mongod that the scenarios in
`scenarios/02-cursors.yaml` depend on, with the exact shapes the recording proxy can assert. Paths
are relative to `src/main/java/com/xgen/mongot/`.

The search command family itself never talks to mongod. `search`, `searchBeta`, `getMore`,
`killCursors`, `planShardedSearch`, `vectorSearch` and `materializeVectorSearch` are answered from
the local Lucene index and the in-memory cursor registry (`cursor/MongotCursorManagerImpl.java`).
A cursor scenario that only runs those commands must therefore produce no proxy traffic beyond
the replication and catalog traffic described below. `cursors.getmore.survives-primary-stepdown`
relies on this: open cursors keep working across a primary change because no getMore reaches
mongod.

## buildInfo at startup

mongot asks mongod for its version once during bootstrap and keeps the answer for the life of the
process (`config/provider/community/OnPremMongotBootstrapper.java:335` calls
`MongoDbMetadataClient.refreshServerInfo`).

Request, on database `admin` (`util/mongodb/MongoDbDatabase.java:49-59`):

```
{ buildInfo: true, $db: "admin", ...driver fields }
```

The reply field read is `versionArray`. Every element is read with `asInt32`
(`util/mongodb/MongoDbDatabase.java:66-73`), so a proxy-served reply must use int32 elements. An
error reply, a missing `versionArray` or a non-int32 element all leave the version unknown
(`getOrLogException` turns the failure into an empty Optional).

In the same call mongot sends `{ replSetGetConfig: 1 }` on `admin` and reads `config._id`
(`util/mongodb/MongoDbDatabase.java:78-85`). The cursor scenarios do not fault it.

What depends on the version: an `explain` with verbosity `executionStats` or `allPlansExecution`
returns a cursor only when the version is at least 8.1.0 or unknown
(`server/command/search/SearchCommand.java:707-724`,
`index/lucene/explain/tracing/Explain.java:43` `FIRST_VERSION_KILLS_CURSORS_EXPLAIN`). The
scenarios `cursors.explain.execution-stats-before-8-1`, `cursors.explain.execution-stats-8-1` and
`cursors.explain.execution-stats-unknown-version` stop mongot, install a buildInfo fault, start
mongot, and can assert:

```yaml
mongod:
  expectReceived:
    match: { command: buildInfo, ns: admin }
    count: { $$gte: 1 }
    last: { buildInfo: true, $db: admin, $$rest: true }
```

## Initial sync collection scan

When an index is created (through `manageSearchIndex` or the setup shortcut), mongot copies the
collection with an `aggregate` on the source collection. The command is built by
`replication/mongodb/initialsync/CollectionScanCursorFactory.java:33-52` and serialized by
`util/mongodb/CollectionScanAggregateCommand.java:202-229`.

```
{
  aggregate: <lastObservedCollectionName>,       # a string, never 1
  pipeline: [
    <optional $sort for the scan order>,
    <optional { $match: { $expr: { $gte: [ "$_id", <lastScannedId> ] } } } when resuming>,
    { $addFields: { "<indexId>._id": "$_id" } },  # MetadataNamespace.forRegularQuery
    <view effectivePipeline stages, unchanged>,   # ViewPipeline.forRegularQuery
    <optional { $project: <indexed fields> }>     # always last
  ],
  cursor: { batchSize?: <n> },
  hint?: ...,
  readConcern: { level: "majority", afterClusterTime: <change stream resume optime> },
  $db: <database>,
  ...driver session fields
}
```

- `MetadataNamespace.forRegularQuery` is `replication/mongodb/common/MetadataNamespace.java:16-17`.
- `ViewPipeline.forRegularQuery` (`replication/mongodb/common/ViewPipeline.java:41-55`) copies
  each view stage as it is. For the `recent` view used in `cursors.view.*` that is
  `{ $match: { $expr: { $gte: [ "$year", 1995 ] } } }`.
- The `$project` stage comes after the view stages because view stages may read fields that are
  not indexed (comment at `util/mongodb/CollectionScanAggregateCommand.java:221-223`).

Scenarios that hold the index in `NOT_STARTED` or `INITIAL_SYNC`
(`cursors.search.index-not-queryable-during-initial-sync` and
`cursors.search.index-unavailable-with-envoy-headers-stays-in-band`) delay every `aggregate` on
`test.movies`, which matches this command, with:

```yaml
fault: { match: { command: aggregate, ns: test.movies }, times: always, delayMs: 120000 }
```

The fault also matches the change stream below, which is fine: neither may finish while the index
must stay unavailable.

## Change stream

After the scan, and for steady state, mongot tails the collection with an `aggregate` whose first
stage is `$changeStream`. The command is built by
`replication/mongodb/common/ChangeStreamAggregateCommandFactory.java:60-92` and serialized by
`util/mongodb/ChangeStreamAggregateCommand.java:239-284`.

```
{
  aggregate: <collection name>,                   # BsonInt32 1 only when no collection is set
  pipeline: [
    { $changeStream: {
        startAfter: <resume token> | startAtOperationTime: <timestamp>,   # at most one
        fullDocument: "updateLookup",
        showMigrationEvents: true,
        showExpandedEvents: <bool>?,
        matchCollectionUUIDForUpdateLookup: <bool>?
    } },
    { $addFields: { "fullDocument.<indexId>._id": "$fullDocument._id" } },  # MetadataNamespace.forChangeStream
    <view stages translated by ViewPipeline.forChangeStream>,
    <optional { $project: <indexed fields> }>,
    <optional { $project: { <excluded metadata field>: 0, ... } }>,
    <optional { $changeStreamSplitLargeEvent: {} }>                       # always last
  ],
  cursor: { batchSize: 0 },
  $db: <database>,
  ...driver session fields
}
```

The option names inside `$changeStream` are owned by `ChangeStreamPipelineStageOptionsProxy` and
belong to the replication area; the cursors area asserts only the first-stage name.
`cursors.replication.insert-becomes-searchable` asserts:

```yaml
mongod:
  expectReceived:
    match: { command: aggregate, pipeline0: $changeStream }
    count: { $$gte: 1 }
```

### View stages in the change stream

`ViewPipeline.forChangeStream` (`replication/mongodb/common/ViewPipeline.java:63-150`) rewrites
the view so it runs against change events, where the document lives under `fullDocument`:

- `$addFields` or `$set`: each field `f: expr` becomes
  `"fullDocument.f": { $let: { vars: { CURRENT: "$fullDocument" }, in: expr } }`, keeping the
  original grouping in one `$addFields` stage.
- `$match`: the stage must hold a single `$expr` (`ViewPipeline.java:122`, a view `$match` without
  `$expr` fails the `Check.isNotNull`). It becomes a deleted flag instead of a filter:

  ```
  { $addFields: { "fullDocument.<indexId>.deleted":
      { $cond: [ "$fullDocument.<indexId>.deleted", true,
                 { $not: { $let: { vars: { CURRENT: "$fullDocument" }, in: <expr> } } } ] } } }
  ```

  An empty `$match` is dropped.

`cursors.view.change-stream-filters-new-docs` depends on this: of two documents inserted after the
index is steady, only the one that passes `$expr: { $gte: [ "$year", 1995 ] }` becomes searchable
through the view index, because the other arrives with the deleted flag set.

## Index catalog writes from manageSearchIndex

In community, `manageSearchIndex` changes the index catalog stored in mongod. The catalog is the
collection `__mdb_internal_search.indexCatalog` (`catalogservice/MetadataClient.java:38`,
`catalogservice/AuthoritativeIndexCatalog.java:12`). Writes go through the Java driver's
collection API (`insertOne`, `replaceOne`, `updateOne`, `deleteOne`, `bulkWrite`;
`catalogservice/MetadataClient.java:105-214`), so on the wire they appear as `insert`, `update` or
`delete` commands on that namespace.

The cursors scenarios that use `manageSearchIndex` (view indexes, index drop, initial-sync holds)
assert the gRPC reply and the resulting query behaviour, not the catalog write, because the
document layout in `indexCatalog` belongs to the index-management area. The request envelope they
send is fixed by `server/command/management/definition/ManageSearchIndexCommandDefinition.java:26-46`:

```
{
  manageSearchIndex: <collection>,
  collectionUUID: <UUID string>,                   # encodeAsString
  view?: { name: <view>, effectivePipeline: [ ... ] },
  $db: <database>,
  userCommand: { createSearchIndexes: ..., indexes: [ ... ] } | { dropSearchIndex: ..., name?: ..., id?: ... }
}
```

A create with a `view` whose `effectivePipeline` is empty is rejected with
`View pipeline is required for the create operation` (`ManageSearchIndexCommandDefinition.java:57-60`).

## Commands the proxy must not see

For the cursor protocol the useful negative assertion is that no mongod command is caused by a
cursor operation. After setup has reached steady state, a scenario may record the proxy count of
`getMore` and `killCursors` on the user database before and after a run of gRPC `getMore` and
`killCursors` calls; the two counts must be equal. Any `getMore` the proxy does see on the user
database belongs to the change stream or the initial sync cursor, never to a search cursor.
