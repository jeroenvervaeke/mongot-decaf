# mongod surface: query features

What mongot sends to mongod for the features in
[`../scenarios/07a-query-features.yaml`](../scenarios/07a-query-features.yaml) to
[`07d`](../scenarios/07d-query-features.yaml): scores, count, sort, pagination, facets, search
aggregation, highlight, stored source, returnScope, embeddedDocuments, scoreDetails, tracking,
explain, mappings, numeric and date encodings, and views.

Query execution sends nothing to mongod. A `$search` or `$searchMeta` request, its `getMore`s and
explain are answered from the local Lucene index. What these features need from mongod is
indirect: the replication pipelines decide which fields reach the index (mappings and stored
source) and which documents reach a view index, `listCollections` keeps view definitions current,
and `buildInfo` decides the shape of explain replies. Paths are relative to
`src/main/java/com/xgen/mongot/`.

All commands go through the Java driver, so they also carry driver fields (`lsid`,
`$clusterTime`, `$db`, `readConcern` details and so on). Scenarios match those with `$$partial`.

## Queries: nothing is sent

`SearchCommand`, `GetMoreCommand` and the explain path read the index through `IndexCatalog`
(`catalog/DefaultIndexCatalog.java:48-69`) and the cursor manager
(`cursor/MongotCursorManagerImpl.java:136-209`). None of the code they reach opens a mongod
connection. A scenario that wants to prove this can add
`mongod: { expectReceived: { match: { command: aggregate, ns: test.items }, count: 0 } }` after
its query steps, as long as no replication event is pending.

The reply namespace is built locally: `"<db>.<viewName>"` when the request carries `viewName`,
otherwise `"<db>.<collection>"` (`cursor/NamespaceBuilder.java:7-9`). mongod is not asked whether
the view exists.

## Explain: cached server version

Explain at `executionStats` or `allPlansExecution` returns a cursor only when the cached mongod
version is at least 8.1.0, or when no version is cached
(`server/command/search/SearchCommand.java:707-724`,
`Explain.FIRST_VERSION_KILLS_CURSORS_EXPLAIN` at `index/lucene/explain/tracing/Explain.java:43-44`).
The version comes from `getCachedMongoDbServerInfo()` (`SearchCommand.java:226-230`), which is
filled by `MongoDbMetadataClient.refreshServerInfo` (`util/mongodb/MongoDbMetadataClient.java:147-185`).
That sends:

| Command | Database | Shape | Field read | Source |
|---|---|---|---|---|
| `buildInfo` | `admin` | `{ buildInfo: true }` | `versionArray` | `util/mongodb/MongoDbDatabase.java:47-72` |

`queryPlanner` never returns a cursor, whatever the version (`SearchCommand.java:714-719`).

Scenarios: `query.explain.query-planner`, `query.explain.execution-stats`,
`query.explain.all-plans-execution`. The last two need the replica set to run 8.1 or later, which
they declare with `setup.mongod.minVersion: "8.1"`. Against an older replica set the explain reply
has no `cursor` and `vars`.

## Replication: which fields reach the index

The fields a query can see are decided when documents are read from mongod. Both the initial
sync collection scan and the change stream add the same stages, in this order:

| Stage | Initial sync (`aggregate` on the collection) | Change stream (`aggregate` with `$changeStream`) |
|---|---|---|
| Metadata namespace | `{ $addFields: { "<indexId>._id": "$_id" } }` | `{ $addFields: { "fullDocument.<indexId>._id": "$fullDocument._id" } }` |
| View stages | Copied from the view's effective pipeline | Rewritten, see the views section |
| Projection | `$project` from `Projection.forRegularQuery` | `$project` from `Projection.forChangeStream` |

Sources: `replication/mongodb/common/MetadataNamespace.java`,
`replication/mongodb/initialsync/CollectionScanCursorFactory.java:33-48`,
`util/mongodb/CollectionScanAggregateCommand.java:221-230`,
`replication/mongodb/common/ChangeStreamAggregateOperationFactory.java:55-76`,
`util/mongodb/ChangeStreamAggregateCommand.java:265-273`. The projection runs after the view
stages, so view stages see the whole document (comment at
`CollectionScanAggregateCommand.java:227-228`). The change stream adds the projection only in
`INDEXED_FIELDS` mode (`ChangeStreamAggregateOperationFactory.java:63-69`).

`Projection` (`replication/mongodb/common/Projection.java:101-201`) decides the `$project`:

| Index definition | `$project` |
|---|---|
| `storedSource: true` | None, the whole document is read (line 105) |
| `mappings.dynamic` is `true` or a typeSet | None (line 117) |
| Static mappings, no or `include` stored source | Inclusion of the indexed paths, the stored paths, `_id` (or `fullDocument._id` plus the change event fields) and the `<indexId>` namespace (lines 151-167, defaults at 46-81) |
| Static mappings, `exclude` stored source | Exclusion of the excluded paths that are not related to an indexed path, sorted; none if that leaves nothing (lines 169-200) |

This is why the stored source scenarios (`query.stored.include`, `query.stored.exclude`,
`query.stored.nested-include`) return exactly the configured fields: mongot never receives the
other fields for an include definition. Scenarios that want to pin the projection itself can use

```yaml
- mongod:
    expectReceived:
      match: { command: aggregate, ns: test.items }
      last: { pipeline: [ { $$rest: true } ] }
```

with the expected `$project` as the last element. The exact projection document is owned by the
initial sync and steady state chapters (`04-initial-sync.md`, `05-steady-state.md`).

## Views

A search index on a view is created through `manageSearchIndex` with
`view: { name, effectivePipeline }` (`server/command/management/aic/AicCreateSearchIndexesCommand.java:115-127`).
The pipeline in that request is the one mongot uses; mongot does not read the view from mongod at
create time. `ViewValidator.validate` (`config/util/ViewValidator.java:31-58`) rejects unsupported
pipelines before anything is stored, with
`{ ok: 0, code: 2, codeName: "BadValue", errmsg: "Cannot create or update index as the view pipeline is incompatible with Atlas Search: ..." }`
(`index/definition/InvalidViewDefinitionException.java:19-23`). Supported stages are `$addFields`,
`$set` and `$match` with only `$expr` (`index/definition/ViewDefinition.java:44`).

### Initial sync

`ViewPipeline.forRegularQuery` (`replication/mongodb/common/ViewPipeline.java:41-60`) copies each
stage as is into the collection scan `aggregate`. A document that fails the `$match` never reaches
mongot.

### Change stream

`ViewPipeline.forChangeStream` (`ViewPipeline.java:63-152`) rewrites each stage:

- `$addFields` and `$set` become one `$addFields` whose keys are prefixed with `fullDocument.` and
  whose values are wrapped in `{ $let: { vars: { CURRENT: "$fullDocument" }, in: <expr> } }`. The
  grouping of fields per stage is kept.
- `$match: { $expr: E }` becomes
  `{ $addFields: { "fullDocument.<indexId>.deleted": { $cond: [ "$fullDocument.<indexId>.deleted", true, { $not: { $let: { vars: { CURRENT: "$fullDocument" }, in: E } } } ] } } }`.
  mongot treats a document with the flag set as deleted from the view index. An empty `$match`
  is skipped.

This is what makes `query.view.update-moves-document-in`, `query.view.update-moves-document-out`,
`query.view.insert-and-delete` and `query.view.set-follows-source-updates` work: the change event
carries the post-image (`fullDocument: updateLookup`, `ChangeStreamAggregateOperationFactory.java:56`)
and the rewritten stages recompute the view on it. Because mongot overrides `CURRENT`, the
validator forbids user pipelines from overriding it (`ViewValidator.java:107-124`).

### View refresh

`CommunityConfigUpdater.updateIndexesWithViews` (`config/provider/community/CommunityConfigUpdater.java:293-345`)
runs on each config cycle for indexes that have a view:

| Command | Database | Shape | Used for | Source |
|---|---|---|---|---|
| `listCollections` | each database that holds a view index | Driver `listCollections()` with no filter | `type`, `options.viewOn`, `options.pipeline`, `info.uuid` | `util/mongodb/MongoDbDatabase.java:24-40`, `util/mongodb/MongoDbMetadataClient.java:82-105` |

It goes to mongos when one is configured, otherwise to the replica set
(`MongoDbMetadataClient.java:101-118`). `ViewDefinition.fromCollectionInfos`
(`index/definition/ViewDefinition.java:107-150`) follows `viewOn` until it reaches a collection,
concatenating pipelines. If the view is gone or the chain ends at a collection with another UUID,
the view is "missing". If the resolved view differs from the stored one, mongot validates it again
and either updates the index definition or drops the index from the catalog
(`CommunityConfigUpdater.java:318-344`).

None of the 07 scenarios change a view after the index exists. That path is covered by
`index-management.view.*` in `03-index-management.yaml`.

### Querying a view index

mongod sends the query to mongot with the source collection in `search`, the source collection's
`collectionUUID` and the view in `viewName`. mongot looks the index up by name and collection UUID
and then requires the index's view name to equal `viewName` when `viewName` is present
(`catalog/DefaultIndexCatalog.java:56-62`). A mismatch looks like a missing index and returns the
empty reply with `count: { total: 0 }`. Without `viewName` the view index is still used
(`server/command/search/SearchCommand.java:678-683` counts this as a query against the source
collection). Scenarios: `query.view.wrong-view-name-empty`,
`query.view.source-collection-without-view-name`.

## Embedded documents, facets and sort

These need no mongod commands beyond replication. Two definition details change what replication
reads:

- `Projection` reads only the root `storedSource` (`Projection.java:103`). An
  `embeddedDocuments` field reaches mongot through the indexed-path walk
  (`Projection.java:245-285`), which projects the field or its mapped subfields. No code in
  `Projection` adds the paths of an embedded `storedSource` on their own, so an embedded stored
  path that is neither mapped nor under a mapped path is not replicated. In
  `query.embedded.return-scope` the stored paths `sku` and `qty` are also mapped, so they arrive.
- Numeric representation (`double` or `int64`), `indexDoubles` and `indexIntegers` are applied
  when mongot writes the Lucene document
  (`index/lucene/document/single/LuceneSearchIndexFieldValueHandler.java:143-265`,
  `index/lucene/document/single/IndexableFieldFactory.java:859-871`). mongod sends the BSON value
  unchanged. A conformance run relies on the real mongod keeping the BSON type of each test value
  (int32, int64, double, `-0.0`), which it does for inserts written in canonical EJSON.

## Gaps

- The 07 scenarios hardcode `collectionUUID` in `send`. The runner creates each collection with
  the scenario's UUID through `applyOps`, or, if the server rejects that, replaces the UUID in the
  scenario with the real one ("Fixed collection UUIDs" in the format).
- `DRILL_SIDEWAYS_FACETING` is a dynamic feature flag that is off by default
  (`featureflag/dynamic/DynamicFeatureFlags.java:32`). Community has no config key for dynamic
  flags, so `query.facet.drill-sideways-on` needs the test-only `dynamicFeatureFlags` override and
  is tagged `needs-hook`.
