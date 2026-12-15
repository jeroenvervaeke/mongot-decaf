# mongod surface: operators

The operator scenarios in `../scenarios/06a-operators-text.yaml`, `06b-operators-term-level.yaml`,
`06c-operators-typed.yaml` and `06d-operators-structure.yaml` send `$search` queries and check the
reply. Running a query sends nothing to mongod. Everything mongot needs from mongod for these
scenarios happens before the first query: replicating the collection data, and for the synonym
scenarios, reading the synonym source collection. Paths are relative to
`src/main/java/com/xgen/mongot/`.

All commands go through the Java driver, so each one also carries driver fields (`lsid`,
`$clusterTime`, `$db` and so on). A scenario that asserts one of them with `expectReceived` should
match with `$$partial` and pin only the fields listed here.

## Query path

`SearchCommand` reads the mongod version from a cache
(`metadata.mongoDbServerInfoProvider().getCachedMongoDbServerInfo()`,
`server/command/search/SearchCommand.java:228-230`) to decide whether to populate the cursor result.
`VectorSearchCommand` does the same (`server/command/search/VectorSearchCommand.java:212`). The cache
is filled at startup by `buildInfo` and `replSetGetConfig` on `admin`, described in
`01-transport.md`. No operator scenario expects a command to reach mongod while a query runs, and the
query itself causes no command on the recording proxy. The format could assert that with a `mark`
step and an `expectReceived` with `since` and `count: 0`, but change stream `getMore`s and
heartbeat writes run in the background during the same window, so the operator files do not assert
it.

## Collection data

Every scenario declares its documents under `setup.mongod.collections`. The runner inserts them into
the real replica set and mongot reads them with its usual initial sync and change stream commands,
covered in `04-initial-sync.md` and `05-steady-state.md`. The operator scenarios rely on that path
and add no commands of their own. They do rely on these replication facts:

- The index must reach a queryable state before the first `client` step. The runner waits for
  that as part of setup.
- Documents 1 to 10 of `test.movies`, 1 to 8 of `test.typed` and so on are all present when the
  first query runs. A scenario never inserts data between queries, so result sets do not depend on
  replication timing.

## Synonym source collection

The synonym scenarios (`operators.text.synonyms-*` and `operators.phrase.synonyms-*` in
`06a-operators-text.yaml`) use an index on `test.cars` with a synonym mapping named `syn` whose
source is the collection `synonyms`. The source namespace is the index database plus
`source.collection` (`replication/mongodb/synonyms/SynonymSourceNamespace.java:24`), so here
`test.synonyms`. mongot reads it with two commands on its own sync client.

| Command | Namespace | Fields mongot sets | Source |
|---|---|---|---|
| `find` | `test.synonyms` | `noCursorTimeout: true`, `readConcern: {level: "majority"}` | `replication/mongodb/synonyms/SynonymSyncMongoClient.java:47-52` |
| `aggregate` with `$changeStream` | `test.synonyms` | cursor `batchSize: 1`; `$changeStream.startAtOperationTime` from the scan's operation time, or `startAfter` with the last resume token | `replication/mongodb/synonyms/SynonymSyncMongoClient.java:54-73` |

The full scan builds the synonym map. The change stream watches for later edits and restarts the
scan when it sees one. Until the first scan finishes the mapping is not ready, and a query that
names `syn` fails. That is why each synonym scenario starts with a `wait: until` step that retries a
`text` query with `synonyms: "syn"` until it returns hits, with a 30 second timeout. The scenarios
do not assert the error text a query gets before the mapping is ready, because when the first query
lands relative to the scan depends on timing.

Synonym documents used by the scenarios:

```json
{"_id": 1, "mappingType": "equivalent", "synonyms": ["car", "automobile"]}
{"_id": 2, "mappingType": "explicit", "input": ["vehicle"], "synonyms": ["car", "truck"]}
```

No operator scenario edits `test.synonyms` after setup, so the change stream returns no events
during these scenarios.

## What the scenarios do not cover

- A synonym source collection that is dropped, renamed or holds an invalid document while queries
  run. Those are replication scenarios and belong with `05-steady-state.yaml`.
- Asserting that the query path sends no command to mongod, for the reason given under "Query
  path".
