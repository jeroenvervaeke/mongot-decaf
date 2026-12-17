# mongod surface: analyzers and synonyms

Analysis itself sends nothing to mongod. Analyzers, normalizers and autocomplete analyzers are
built inside mongot from the index definition, and every token is produced from documents that
replication has already read. The only mongod traffic in this area comes from synonym mappings:
for each mapping, mongot scans the source collection and then watches it with a change stream. The
scenarios in [`../scenarios/08d-analyzers-synonyms.yaml`](../scenarios/08d-analyzers-synonyms.yaml)
assert on the proxy recording against this document.

Paths are relative to `src/main/java/com/xgen/mongot/`. Line numbers are at commit `f3e432cb`.

## Which collection is read

A synonym mapping names only a collection (`synonyms[].source.collection`). The database is the
database of the index, so the namespace is `<index database>.<source.collection>`
(`replication/mongodb/synonyms/SynonymSourceNamespace.java:24`). For an auto-embedding derived
index the database is that of the original user definition, not the materialized view database.
The source collection does not need to exist: a scan of a missing collection returns no
documents and the mapping becomes READY with no synonyms.

## Sync loop

Each mapping runs its own loop, driven by `SynonymMappingManager`:

1. Collection scan (`find`) of the whole source collection. The operation time of the scan becomes
   the high-water mark (`replication/mongodb/synonyms/SynonymCollectionScanRequest.java:90`).
2. Change stream (`aggregate` with `$changeStream`) from that high-water mark.
3. If the change stream batch is empty, the high-water mark moves to the post-batch resume token
   (`SynonymChangeStreamRequest.java:75`) and step 2 runs again after the scheduling delay.
4. If the batch contains any event at all, mongot does not apply it. It calls
   `observeChange` (`SynonymChangeStreamRequest.java:70`) and goes back to step 1, a full rescan.

| Delay | Value | Source |
|---|---|---|
| Between change stream polls | 10 s | `replication/mongodb/synonyms/SynonymMappingManager.java:38` |
| After a transient error | 30 s | `SynonymMappingManager.java:39` |

Scenarios that change the source collection therefore wait up to about 10 s for the next poll,
plus one scan. They use `wait: until` on a search result rather than a fixed sleep.

## Collection scan: `find`

Built by `SynonymSyncMongoClient.collectionScanFindCommand`
(`replication/mongodb/synonyms/SynonymSyncMongoClient.java:47`) and encoded by
`FindCommandProxy` (`util/mongodb/serialization/FindCommandProxy.java:19`).

```
{ find: "<source.collection>",
  noCursorTimeout: true,                  // SynonymSyncMongoClient.java:49
  readConcern: { level: "majority" },     // SynonymSyncMongoClient.java:50
  $db: "<index database>", lsid: ... }
```

There is no filter, sort, hint, projection, limit or batch size. The cursor is drained with
`getMore` on the same namespace. The command runs in a session that `DefaultSessionRefresher`
keeps alive (`SynonymSyncMongoClient.java:79-80`).

What mongot reads from each document is defined by `SynonymDocument.fromBson`
(`index/synonym/SynonymDocument.java:149`): `mappingType` (`equivalent` or `explicit`, required),
`synonyms` (non-empty array of non-blank strings), `input` (required for `explicit`, ignored for
`equivalent`) and `_id` (only for error messages). Unknown fields are allowed. A document that does
not parse, or whose words analyze to nothing, makes the mapping INVALID, which
`$listSearchIndexes` reports as `synonymMappingStatus: FAILED`
(`replication/mongodb/synonyms/SynonymDocumentIndexer.java:164`). The loop then continues with the
change stream, so fixing or deleting the document recovers the mapping.

## Change stream: `aggregate`

Built by `SynonymSyncMongoClient.changeStreamAggregateCommand` (`SynonymSyncMongoClient.java:54`)
and encoded by `ChangeStreamAggregateCommand.toProxy` (`util/mongodb/ChangeStreamAggregateCommand.java:239`).

```
{ aggregate: "<source.collection>",
  pipeline: [ { $changeStream: { startAtOperationTime: <scan operation time> } } ],
  cursor: { batchSize: 1 },               // SynonymSyncMongoClient.java:62
  $db: "<index database>", lsid: ... }
```

After a poll that returned no events, the stage uses `startAfter: <post-batch resume token>`
instead of `startAtOperationTime` (`SynonymSyncMongoClient.java:66`, `:70`). The two are never
sent together. No `fullDocument` option is sent, because the synonym command never asks for
`updateLookup` (`ChangeStreamAggregateCommand.java:247`), and the pipeline has no further stages.
Event contents are never read: one event of any type is enough to trigger a rescan.

## Errors from mongod

| Reply | Effect | Source |
|---|---|---|
| `NamespaceNotFound` (26) | Treated as a dropped collection. The mapping is cleared, stays READY, and has no synonyms. | `replication/mongodb/common/SynonymSyncException.java:33`, `:103`, `index/lucene/synonym/LuceneSynonymRegistry.java:264` |
| A drop event on the change stream | Like any event, it triggers a rescan. The scan of the missing collection returns no documents, so the mapping is READY with no synonyms. | `SynonymChangeStreamRequest.java:70` |
| Other errors | Transient: retried after 30 s with a new scan or change stream. | `SynonymMappingManager.java:39` |

## Sharded clusters only: `listShards`

Before every collection scan, a sharded deployment first runs
`{ listShards: 1, $db: "admin" }` and fails the attempt as transient if no shard is listed
(`SynonymSyncMongoClient.java:106`, `:118`, called from `SynonymCollectionScanRequest.java:76`).
A replica set never sends `listShards`.

## Not sent

- Nothing for analyzer, normalizer, autocomplete or multi definitions.
- Nothing at query time: synonym expansion uses the in-memory synonym map, and a query on a mapping
  that is not READY fails inside mongot with
  `synonym mapping "<name>" is in state <STATE> and is not ready to service queries`.
- No writes. Synonym source collections are read only.
