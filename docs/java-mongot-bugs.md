# Bugs found in the Java mongot

The community mongot v1.80.0 (commit f3e432cb) has the faults below. Fault 1 lets anyone who may
create a search index stop the process, also at every later start. Fault 2 lets anyone who may run
a search stop the process with one request. Fault 11 lets anyone who may insert a document stop
search, also at every later start. Fault 12 lets anyone who may create a search index keep search
down from the next start on. All four should be handled privately as security issues.

The faults were found while a replacement mongot, written in Rust, was compared with the Java
mongot. The comparison used a suite of 2,363 scenarios against a three-node replica set, random
commands sent to both implementations, and the Java classes called directly on random input.

Each entry gives the trigger, what happens, the place in the source, and how it was confirmed.
Source paths are relative to `src/main/java/com/xgen/mongot/`. "How it was confirmed" uses three
terms:

- **Official image:** run against `mongodb/mongodb-community-search`, linux/amd64 digest
  `sha256:4eab2db5e2516124ca1a0d7cd28cc7061ac331e05f352a9e99f943c0baba8812`, which reports
  version 1.80.0.
- **Java classes:** mongot's own classes from commit f3e432cb, called directly in a JVM without a
  running server.
- **Source only:** read in the code and not run.

| # | Fault | Severity |
|---|---|---|
| 1 | One `createSearchIndexes` keeps the server down | high |
| 2 | One `regex` search runs the server out of memory | high |
| 3 | An index update is lost when its view changes | medium |
| 4 | An exact vector search ignores its boost | low |
| 5 | An internal error message reaches the client | low |
| 6 | The exit code after SIGTERM varies | low |
| 7 | `ignoreAbove` is accepted and has no effect | low |
| 8 | Sharded paging can repeat a document when sort values tie | low |
| 9 | A second process on the same data directory destroys the first one's index | medium |
| 10 | Score details, and sometimes the ranking, change from one start to the next | low |
| 11 | One document with many fields stops search | high |
| 12 | A definition key that looks like Extended JSON stops every later start | high |
| 13 | Cursors of a cleanly ended stream stay in memory for up to 3 hours | low |
| 14 | Replication stops while the member it reads from is frozen | medium |
| 15 | Explain lists a highlight path that does not exist in the index | low |
| 16 | An initial sync of 100k vectors never completes in a 512 MB container | medium |
| 17 | Changing an index while its collection scan waits for mongod stops the process | medium |
| 18 | The `lowerBound` count and the order of ties change from one index build to the next | low |
| 19 | An auto-embedding index never builds when a source `_id` starts with `$$` | medium |
| 20 | A vector index drops updates to fields it only stores | medium |

## 1. One `createSearchIndexes` keeps the server down

- **Trigger:** `createSearchIndexes` with a vectorSearch index that has `indexNamespace`, or a
  vector field with `engine: custom`.
- **What happens:** the command answers `ok`. Shortly after, the process exits with code 1. The
  log has an ERROR line with "failed to update config", and its crashLog says "Custom vector
  engine indexes are not supported in the community build". The definition stays in
  `__mdb_internal_search.indexCatalog`, so the process exits again at every start.
- **Timing:** the process was gone when it was checked 25 seconds after the command; the exact time
  was not measured. The config monitor that builds new indexes runs every second
  (`config/provider/community/OnPremMongotBootstrapper.java:130`), so I expect the exit within a
  few seconds.
- **Where:** `index/lucene/LuceneIndexFactory.java`: `createCustomVectorEngineIndex` (line 625)
  throws `UnsupportedOperationException`; it is called at line 573. Nothing checks the edition
  when the definition is accepted.
- **Repair:** dropping the index needs a running mongot, so the row has to be deleted from
  `indexCatalog` by hand. This was not tried.
- **Not affected:** an index that mongot already serves does not crash it when its catalog row gains
  `indexNamespace` later without a new `definitionVersion`. mongot keeps serving the index it has and
  reports it READY, because `config/manager/ConfigManagerChangePlanner.java` (`modification`, lines
  299 to 328) compares the fields, `numPartitions`, the definition versions and the view, but not
  `indexNamespace`. This was seen on the official image: the row was changed while mongot was
  stopped, and after the start the index stayed READY and answered queries for 60 seconds.
- **How it was confirmed:** official image (digest above) with mongod 9.0.9, the index created with
  `createSearchIndexes` through `manageSearchIndex` on gRPC. The definition was
  `{fields: [{type: vector, path: v, numDimensions: 2, similarity: euclidean}], indexNamespace:
  {path: tenantID}}`. With `indexNamespace`: twice, each time exit code 1 within 60 seconds of the
  command, then exit code 1 at two more starts on the same catalog with the crashLog above. With
  `engine: custom`: one crash; repeated starts were not tried.
- **Suggested fix:** refuse such a definition at creation with the same message. A definition that
  is already stored should mark only its own index FAILED.

## 2. One `regex` search runs the server out of memory

- **Trigger:** `search` on a collection of 10 documents, index `default` with `title` mapped as
  `{type: string}` (analyzer lucene.standard) plus `multi` keyword and english subfields. Query:
  `{regex: {path: "title", query: <"a?" repeated 5,000 times>, allowAnalyzedField: true}}`.
- **What happens:** no reply comes. About 2 seconds after the request the process logs
  "Terminating due to java.lang.OutOfMemoryError: Java heap space" and exits with code 3.
- **Conditions:** a 4 GiB container, the image's own JVM settings: no `-Xmx`, so the heap is 1 GiB
  (25 % of the container), and `-XX:+ExitOnOutOfMemoryError`. The same pattern with 3,001 repeats
  is refused after 9 seconds with "Determinizing the automaton would require too much work", so a
  work limit exists but does not stop the larger pattern before the heap is full. On fresh
  processes, 3,500 to 4,750 repeats were refused the same way (4,750 repeats: "4751 states and
  11283625 transitions", 10.6 seconds); 5,000 repeats ended the process.
- **Where:** not traced to a line.
- **How it was confirmed:** official image, as the first search after a fresh start, in 2 of 2
  runs on new containers.
- **Suggested fix:** check the size of the automaton before determinizing it, and answer with the
  same "too much work" error.

## 3. An index update is lost when its view changes

- **Trigger:** a search index on a view. Change the view with `collMod`, then update the index with
  `updateSearchIndex` before mongot has applied the view change.
- **Race window:** the config monitor runs every second
  (`config/provider/community/OnPremMongotBootstrapper.java:130`). An update that reaches the
  catalog after the monitor has read it and before the monitor writes the new view back is lost.
- **What happens:** the command answers `ok`. The monitor then writes the definition it is serving,
  with the new view, over the catalog row, and the update is gone. `$listSearchIndexes` shows the
  index READY with the old definition version.
- **Where:** `config/provider/community/CommunityConfigUpdater.java`, `updateIndexesWithViews`,
  lines 337 to 342. It calls `withUpdatedViewDefinition` on the definition in memory and then
  `updateIndexDefinition`, without a condition on the version of the row it read.
- **Who is affected:** any deployment with indexes on views. In a deployment with several mongot
  processes on one catalog, a single affected process is enough to lose the update.
- **How it was confirmed:** official image, on a single-node replica set with mongod 9.0.9.
  - The test repeats one step: `collMod` sets view `v` to `$addFields: {tag: "all<n>"}`, then
    `updateSearchIndex` sends the vector index with that view and one more filter field,
    `e0` or `e1` in turn. Every document has `e0: "extra0"` and `e1: "extra1"`.
  - The check is an exact `$vectorSearch` with the filter `{tag: "all<n>", e<n%2>: "extra<n%2>"}`.
    With the accepted definition every live document matches, 152 at that moment.
  - With the update lost, the query either fails with "Path 'e1' needs to be indexed as filter",
    or returns 0 hits: the restored definition's materialized view still holds the previous tag,
    because a finished materialized view is not refreshed after a change to the source view alone.
  - Two mongot processes shared one catalog. With only a process that writes conditionally (the
    Rust replacement), 8 of 8 updates were kept. With one Java mongot added, 8 of 8 were lost.
    mongod's profiler showed 20 view writes by the Java process without a condition, 8 of which
    changed the row. Updates that did not coincide with a view change: 6 of 6 kept.

- **Suggested fix:** make the write conditional on the row that was read (key, index id and
  definition version), and read again when it does not match.
- **In the Rust mongot:** the same fault. It writes by `_id` alone as well, because the
  conformance scenarios record that exact filter. The measurement above was made with an earlier
  version that wrote conditionally.

## 4. An exact vector search inside `$search` ignores its boost

- **Trigger:** the `vectorSearch` operator inside `$search` with `exact: true` and
  `score: {boost: {value: <n>}}`.
- **What happens:** the scores are not multiplied by the boost. The same operator with
  `numCandidates` in place of `exact: true` multiplies them. A boost with `boost.path` is applied
  in both cases.
- **Example:** index `default` on `test.c` with `k: {type: vector, numDimensions: 4, similarity:
  cosine}`, documents with 4 random values in [-0.5, 0.5) in `k`. Each pipeline ends with
  `{$project: {_id: 1, score: {$meta: "searchScore"}}}`:

  | `vectorSearch` options (all with `path: "k"`, `queryVector: [0.1, -0.2, 0.3, 0.05]`, `limit: 5`) | doc 156 | doc 41 |
  |---|---|---|
  | `exact: true` | 0.978606104850769 | 0.9746583104133606 |
  | `exact: true, score: {boost: {value: 3}}` | 0.978606104850769 | 0.9746583104133606 |
  | `numCandidates: 50, score: {boost: {value: 3}}` | 2.9358181953430176 | 2.9239749908447266 |

- **Where:** not traced to a line.
- **How it was confirmed:** official image, through mongos on a sharded cluster with two shards.
  Boosts of 9, 2 and 0.5 gave the same result in earlier runs.

## 5. An internal error message reaches the client

- **Trigger:** `$searchMeta` (or `$search` with `$$SEARCH_META`) with a `facet` that has a `first`
  or `last` metric, `searchBefore` with a token from an earlier `$search`, and no `sort`.
  Example: `{$searchMeta: {facet: {facets: {t: {type: "string", path: "t", aggregations: {f:
  {type: "first", path: "n"}}}}}, searchBefore: <token>}}`.
- **What happens:** the client gets "Sort key component 0 is not a BsonValue: 0.0" (code 8), an
  internal message. Without a sort, `searchBefore` sorts by reversed score, so the sort key is a
  score, and the first/last metric code expects a document value. The error comes only when a
  first or last metric actually takes a document; with no buckets, or buckets without documents,
  the query returns rows. With an explicit score sort the
  client gets the validation error "'first' and 'last' aggregation metrics only support sorting by
  document fields; a $meta sort component is not supported", which I would expect here too.
- **Where:** `index/query/aggregation/FirstLastAggregationResultBase.java`, line 143.
- **How it was confirmed:** official image, through mongos on a sharded cluster with two shards;
  the error comes on the getMore of the meta cursor. Not tried on a replica set without mongos.

## 6. The exit code after SIGTERM varies

- **Trigger:** stop the process with SIGTERM.
- **What happens:** it exits with 143 or with 1. A process manager that treats 1 as a failure
  reports failures at random.
- **Where:** `config/provider/community/OnPremMongotBootstrapper.java`, lines 447 to 461. The
  shutdown hook does not stop the config monitor, which can fail while the process shuts down and
  then calls `util/Crash.java`. A log of one `docker stop` shows it: Crash "failed to update
  config" with `IllegalStateException: cannot call handleReplicationAndSyncSourceUpdate() when
  DefaultConfigManager is closed` (`DefaultConfigManager.ensureOpen`, line 617).
- **How it was confirmed:** official image, seen in repeated stops during the suite; how often each
  code occurs was not counted.

## 7. `ignoreAbove` is accepted and has no effect

- **Trigger:** a search index with a string field that sets `ignoreAbove`, for example
  `{type: "string", ignoreAbove: 3}`, on a document whose value is longer, such as `"elephant"`.
- **What happens:** the definition is accepted and stored, and `ignoreAbove: 0` is refused as
  "must be positive", but longer values are indexed anyway. A `text` search for `elephant` finds
  the document. The documented meaning of the option is to leave values above that length out of
  the index.
- **Where:** `index/definition/StringFieldDefinition.java` parses the option (line 44) and writes it
  back (line 157). Nothing else in `src/main/java` reads it; `addStringField` in
  `index/lucene/document/single/IndexableFieldFactory.java` (line 223) indexes every value.
- **How it was confirmed:** official image, through the suite scenario
  `analyzers.validation.index.string.ignoreabove-no-effect`, and a search of the source for every
  use of `ignoreAbove`.
- **Suggested fix:** skip string values longer than `ignoreAbove` when the document is indexed, or
  refuse the option until it is supported.

## 8. Sharded paging can repeat a document when sort values tie

- **Trigger:** a sharded collection, a `$search` with a sort where rows on different shards have
  equal sort values, then the next page with `searchAfter` and the last row's token.
- **What happens:** the next page can contain a document of the previous page. In one run,
  "page after" returned doc 204 again, which was on the first page.
- **Cause:** mongos sends the same token to every shard. To break the tie, each shard compares the
  token's Lucene document id, which was assigned by the index of the shard that made the token and
  means nothing in another shard's index.
- **Where:** the protocol of `searchSequenceToken`; not traced to a line.
- **How it was confirmed:** official image, through mongos on a sharded cluster with two shards.

## 9. A second process on the same data directory destroys the first one's index

- **Trigger:** start a second mongot with the same data directory while the first one runs, for
  example after a mistake in a deployment script or a container that was not stopped.
- **What happens:** the second process starts. Lucene refuses it the index with
  `LockObtainFailedException: Lock held by another program: /data/<id>_f6_u0_a0/write.lock`. The
  second process then logs "Attempt to recover unreadable index" and "Going to stage new attempt
  for recovering index", moves the first process's index directory to trash, and rebuilds the
  index as `<id>_f6_u0_a1`. The first process exits with code 1 on `NoSuchFileException` for that
  `write.lock`, 2 seconds later in one run and 60 seconds later in another.
- **Where:** `FileLockGuard` and the crash category `LOCK_CONTENTION` exist in the source, but
  nothing calls `withPersistent`, so the data directory is never locked.
- **How it was confirmed:** two runs, on `mongot-conformance/test-overrides:f3e432cbea95` (the
  official image with test-only changes to a few classes, version 1.80.0).
- **Suggested fix:** take the lock of `FileLockGuard` at start, so the second process exits with
  "Failed to acquire exclusive lock" before it touches any file.

## 10. Score details, and sometimes the ranking, change from one start to the next

- **Trigger:** a compound query whose rewrite merges duplicate clauses, for example two equal
  nested `compound` clauses, or a fuzzy term next to a plain term it expands to.
- **What happens:** the order of the merged clauses differs between process starts. `scoreDetails`
  then lists them in another order, and in a few cases the scores and the order of results change.
- **Cause:** Lucene 10.4's `BooleanClause` is a record of `(query, occur)`, so its `hashCode`
  includes `Occur.hashCode()`. `Occur` is an enum, whose hash code is the identity hash and
  differs in every JVM. The rewrite removes duplicates through hash sets, so their iteration order
  changes with every start. Read in the bytecode of lucene-core 10.4.0; the rewrite path was not
  traced line by line.
- **Second cause:** Lucene's `StringHelper.GOOD_FAST_HASH_SEED` is `(int) System.currentTimeMillis()`
  unless the system property `tests.seed` is set, and every `BytesRef` hash, so every `TermQuery`
  hash, depends on it. `BooleanQuery.rewrite` merges equal SHOULD clauses through a hash map and
  keeps the first key it meets. When a term is both a plain clause and a fuzzy expansion, the two
  `TermQuery` objects are equal but carry different document frequencies (the fuzzy one is
  blended), so which one survives, and with it the score, depends on when the process started.
  In three runs of the same 5,000 queries with different `tests.seed`, 240 rewrites and the top
  results of 3 queries differed. Example: `join(bool(term abc, fuzzy bad~2, term élan))` ranked
  doc 3 first (score 0.916809) in one run and doc 57 first (0.854139) in the other two.
- **How it was confirmed:**
  - Official image, 4 fresh containers, the same compound search with `scoreDetails` on the same
    data: the first clause of the details differed (2 starts against 2), and the 4 outputs had 3
    different checksums.
  - Java classes, the same 5,000 random queries in separate JVM processes: the rewritten query
    differed in 426 cases over three runs. Between two runs, 145 explanations and the top results
    of 3 queries differed.
  - Official image, a search with a fuzzy term next to a plain term in nested `compound` clauses
    on 67 documents, three fresh starts: the top score was 0.6975 on one start and 0.9573 on the
    other two, and the order of results differed. This cannot be attributed to this fault alone,
    because the initial sync also spreads the documents over segments differently on each start,
    and fuzzy expansion depends on the segments.
- **Suggested fix:** in Lucene, a stable hash for `Occur` (for example its ordinal) in
  `BooleanClause.hashCode`.

## 11. One document with many fields stops search

- **Trigger:** insert one document with 100,000 int fields (about 1.3 MB) into a collection with a
  search index of `{mappings: {dynamic: true}}`.
- **What happens:** the process logs "OutOfMemoryError: Java heap space" and exits with code 3
  (`-XX:+ExitOnOutOfMemoryError`). After a restart the sync starts again and dies again, so search
  stays down. Anyone who may insert a document can stop search.
- **Conditions:** official image with its default flags, a 4 GB container, so a 1 GB heap. A
  document with 50,000 fields is indexed (the container peaks at 1.09 GB). One with 200,000 fields
  dies even with `-Xmx9g` in a 10 GB container. The Rust mongot indexed the same test data, 22
  documents including this one, in 0.55 GB.
- **Where:** `index/lucene/document/single/IndexableFieldFactory.java`, `addNumericSingleField`,
  lines 792 and 793, adds a `NumericDocValuesField` and a `LongPoint` for every int path. Lucene
  10.4 gives every field its own writer with fixed buffers: `NumericDocValuesWriter` (line 43)
  starts a `PackedLongValues` builder with a 2 KB `long[256]` page, and `PointValuesWriter`
  (line 44) a `PagedBytes` with 4 KB pages. So every path costs a few KB of heap before the
  document is written, and the cost grows with the number of fields, not with the size of the
  document.
- **How it was confirmed:** official image, digest above. Class histograms
  (`jcmd GC.class_histogram`) taken while the 100,000-field document was indexed showed, in the
  last one before the error, 501,458 `long[]` (450 MB), 571,459 `byte[]` (296 MB), and 200,004
  each of `IndexingChain$PerField` and `FieldInfo`, so two Lucene fields per path. The process
  died about one second later. Not traced in a heap dump.
- **Suggested fix:** limit the number of fields that one document, or one index, may create, and
  refuse the document with an index error instead of indexing it.

## 12. A definition key that looks like Extended JSON stops every later start

- **Trigger:** create a search index whose definition has a key that starts with `$` and is an
  Extended JSON keyword, for example a mapping char filter
  `{"type": "mapping", "mappings": {"$date": "zz"}}`. The index is created, is READY and answers
  queries. Then restart mongot.
- **What happens:** the start fails with "failed to read config journal" (`BsonParseException`)
  and the process exits with code 1. It fails the same way at every later start, so search stays
  down until someone deletes `configJournal.json` from the data directory. Anyone who may create
  a search index can do this.
- **Where:** `config/backup/JournalWriter.java`, line 21, writes the journal with
  `JsonCodec.toJson`, which writes the `$date` key as it is. `ConfigJournalV1.fromFileIfExists`,
  line 197, reads it back with `JsonCodec.fromJson`, which is `BsonDocument.parse`
  (`util/bson/JsonCodec.java`, line 128). The parser reads `{"$date": "zz"}` as an Extended JSON
  date, and "zz" is not a date, so the whole journal fails. The journal is not a faithful copy of
  the definitions, so a key like `$numberLong` with a valid value would come back as a number
  instead of failing.
- **How it was confirmed:** official image, digest above. The index above was created on
  collection `fz.one` with the document `{_id: 1, t: "a$date b"}`, and the text query "azz" found
  it. After `docker restart` the log showed the crash, with the journal text containing
  `"mappings": {"$date": "zz"}`, and the container stayed exited after a second start. With
  `configJournal.json` removed, the next start succeeded.
- **Suggested fix:** write the journal in a form that keeps keys as they are, such as BSON, or
  quarantine an entry that does not parse instead of failing the start.

## 13. Cursors of a cleanly ended stream stay in memory for up to 3 hours

- **Trigger:** a gRPC client sends a search on a stream, reads the first batch and half-closes the
  stream without `killCursors`.
- **What happens:** the cursor can no longer be reached. A `getMore` on another stream gets
  "gRPC stream is broken", because each stream only accepts the cursors it created
  (`createdCursorIds`). Java still keeps the cursor until the idle cursor killer removes it:
  `cursorIdleTime` is 2 hours and the killer runs every hour, so a cursor can stay up to 3 hours.
  Under load the heap fills. With the default 4 GB heap, 1 million small documents and 100,000
  vectors, and one stream per search, the process ran out of memory and exited after about
  200,000 searches, in 2 of 2 runs. The same load with `killCursors` after the first batch kept
  the heap at 1.03 GB or less. mongod sends `killCursors` itself, so only a client that talks gRPC
  to mongot directly hits this.
- **Where:** `server/grpc/ServerCallHandler.java`, line 238: `onCompleted` only calls
  `CommandManager.onHalfClosedByClient`, which runs the stream's cleanup callback. That callback
  is set only in `onStreamCancellation` (`server/grpc/CommandManager.java`, lines 46 and 47), so
  after a clean half-close it does nothing. `onError` (line 225) sets it to kill the stream's
  cursors. The defaults are in `cursor/CursorConfig.java`, lines 15 and 16.
- **How it was confirmed:** official image. With `cursorIdleTimeMs` set to 20 seconds, a
  half-closed stream left `mongot_cursorManager_trackedCursors` at 1 after 1 and 9 seconds and at
  0 after 24 seconds, while a cancelled stream left 0 after 1 second. The out-of-memory runs used
  the default settings. The Rust mongot keeps such cursors the same way, so that it matches, but
  each one costs much less memory.
- **Suggested fix:** kill the stream's cursors in `onCompleted` as `onError` does, once the
  stream's commands are answered.

## 14. Replication stops while the member it reads from is frozen

- **Trigger:** the replica set member that a change stream reads from stops answering but keeps
  its connections open, for example a paused container, a VM that is suspended, or a network that
  drops packets without resetting the connection.
- **What happens:** no change reaches the indexes for as long as the member stays frozen, even
  though the other members are healthy and the read preference allows them. A write acknowledged
  with `w: majority` did not show in search within 120 seconds. Replication goes on only after the
  member answers again. When the frozen member is not the one being read, the same write shows
  within about 1 second.
- **Where:** `replication/mongodb/MongoDbReplicationManager.java`, `getSyncBatchMongoClient`
  (lines 791 to 800), builds the "steady state sync" client without `socketTimeoutMs`. Every
  other client built with `MongoClientBuilder`'s defaults gets 10 seconds
  (`util/mongodb/MongoClientBuilder.java`, lines 177, 198 and 456). Without a read timeout, a
  `getMore` waits on the frozen member's socket until that member answers.
- **How it was confirmed:** the reference image (`mongot-conformance/test-overrides`, built from the
  official image as described in `conformance/reference.yaml`) with mongod 9.0.9, a 3-member
  replica set, `replicationReader.readPreference: secondary` and one text index. Each secondary
  was paused with `docker pause` in turn for 120 seconds, a document was inserted with
  `w: majority`, and search was polled for it every 50 ms. `$currentOp` with `idleCursors` on each
  member, sampled every 0.5 seconds, showed which member held the steady-state cursors when the
  pause began. In 3 runs the frozen member was the one being read 3 times, and the write did not
  show within 120 seconds in any of them. The frozen member was not being read 3 times. Once the
  write showed after 1.0 seconds. Once it showed after 25.7 seconds, and once it did not show at
  all. Those 2 slow cases came 4 seconds after the end of a pause that had stopped the stream, which
  had not resumed yet. A fourth run without the `$currentOp` sampling gave 0.7 seconds for the first
  secondary and no result within 120 seconds for the second.
- **Suggested fix:** give the steady-state client a read timeout longer than the change stream's
  `maxAwaitTimeMS`, so a `getMore` on a frozen member fails and the stream resumes on another
  member.

## 15. Explain lists a highlight path that does not exist in the index

- **Trigger:** a `$search` with explain and a wildcard highlight path, on a dynamic index where a
  field that matches the wildcard is indexed with a type other than string.
- **What happens:** `explain.highlight.resolvedHighlightPaths` names a string field for that path,
  and `offsetSources` gives it `analysis` as its offset source, but the index has no such field.
  With `{_id: 1, s: "cat", b: true}` in an index with `{"mappings": {"dynamic": true}}` and
  `{text: {path: "s", query: "cat"}, highlight: {path: {wildcard: "*"}}}` at verbosity
  `queryPlanner`, Java returns
  `{"resolvedHighlightPaths": ["$type:string/s", "$type:string/b"], "offsetSources": {"$type:string/s": "postings", "$type:string/b": "analysis"}}`.
  The expected list is `["$type:string/s"]`. The index's Lucene fields are `$meta/_id`,
  `$type:boolean/b`, `$meta/fieldNames` and `$type:string/s`. The search results and the
  highlights are not affected. Only the explain output is wrong.
- **Where:** the wildcard expands over every indexed path (`LucenePath.resolveWildcardPaths`,
  lines 47 to 50), so `b` is included because it exists as a boolean.
  `HighlightResolver.validateWildcardPath` keeps the path when the mapping allows a string there
  (line 253) and returns `FieldName.getLuceneFieldNameForStringPath` (line 254) without checking
  that the field exists. The highlighter then reports an offset source for a field it never reads.
  The line numbers come from the class files' line tables.
- **How it was confirmed:** the Java classes from `mongot_community_deploy.jar` (mongot 1.80.0,
  from the jar manifest), called directly with the steps above. It was not run on a cluster. The Rust mongot gives the same output, so
  that it matches (test `features::highlight::tests::a_string_field_that_no_segment_has_is_analyzed`).
- **Suggested fix:** keep only resolved highlight paths whose string field exists in the index.

## 16. An initial sync of 100k vectors never completes in a 512 MB container

- **Trigger:** a vector index (`numDimensions` 768, cosine, a filter field) on a collection of
  100,000 documents, created on a mongot in a container with a 512 MB memory limit
  (`--memory 512m --memory-swap 512m`, restart policy `on-failure`).
- **What happens:** with the image's own JVM settings, the initial sync indexes up to about 42,000
  documents, then the process logs "Terminating due to java.lang.OutOfMemoryError: Java heap
  space" and exits. Docker starts it again and the initial sync starts again from the beginning.
  This repeated 6 times in 6.5 minutes and again after a manual restart, and the index
  never served a query. The container itself was never killed for memory (`memory.events`
  `oom_kill 0`). Setting the heap by hand does not help either:
  - `--jvm-flags -Xmx384m`: the kernel kills the container for memory instead (cgroup OOM kill),
    30 restarts in 6.5 minutes. The most indexed at once was 13,000 documents.
  - `--jvm-flags -Xmx256m`: no exit, but indexing stops at 74,385 documents and makes no progress
    for 7 minutes, also after a restart. Whether this is garbage collection without end was not
    checked.
  At 1 GB with the default settings the same index builds completely.
- **Where:** the launcher passes no `-Xmx` or `-XX:MaxRAMPercentage`
  (`deploy/community-resources/mongot`, lines 53 to 61), so the JVM takes its default heap of 25 %
  of the container (`jcmd 1 VM.flags`: `MaxHeapSize=134217728` at 512 MB, `268435456` at 1 GB),
  together with `-XX:+ExitOnOutOfMemoryError` (line 54) and `-XX:-UseGCOverheadLimit` (line 55).
  `globalMemoryBudgetHeapPercent` defaults to 100 % of that heap (log line at start). The
  initial sync of a vector index keeps no progress across a restart, so every exit starts it over.
- **How it was confirmed:** official image (mongot 1.80.0), 100,000 random 768-dimension vectors,
  memory limit and heap as above, docs indexed read from the metrics every 10 s. The Rust mongot
  indexes all 100,000 documents in the same 512 MB container and serves them, with 176 MB of
  anonymous memory after a restart.
- **Suggested fix:** size the heap from the container limit (for example
  `-XX:MaxRAMPercentage`) leaving room for off-heap memory, and pause indexing under memory
  pressure instead of exiting, or keep initial sync progress across a restart.

## 17. Changing an index while its collection scan waits for mongod stops the process

- **Trigger:** update or drop a search index while its initial sync waits for mongod to answer
  the command that opens the collection scan, and mongod takes more than a minute to answer.
  Examples are a busy or slow sync source, a collection scan that waits for a lock, or a network
  that holds the reply.
- **What happens:** mongot logs "Interrupted waiting for collection scan. Shutting down." and
  "Signalling BufferlessCollectionScanner shutdown.". One minute later it logs the crash "timed
  out waiting to shut down" (`TimeoutException`), and the whole process exits. Every index stops
  answering until mongot is started again. The change itself was accepted.
- **Where:** the index change drops the build (`config/manager/IndexActions`, then
  `ReplicationIndexManager` goes from `INITIAL_SYNC` to `SHUT_DOWN`), which interrupts the
  initial sync thread. `InitialSyncManager.getResultOrThrow` (`replication/mongodb/initialsync/
  InitialSyncManager.java`, lines 97 to 109) catches the interrupt and runs the shutdown of
  `BufferlessInitialSyncManager.scanCollection` (`BufferlessInitialSyncManager.java`, lines 501
  to 507). That sets a flag on the scanner and waits for the scan with `awaitShutdown`, which
  calls `Crash.because("timed out waiting to shut down")` after `SHUTDOWN_TIMEOUT`, one minute
  (`InitialSyncManager.java`, lines 29 and 79 to 89). The scanner reads the flag only between
  batches (`BufferlessCollectionScanner.java`, line 106). The command that opens the scan is sent
  before that loop (`getClient()`, line 100), on the "initial sync and session refresh" client,
  which has no `socketTimeoutMs` (`replication/mongodb/MongoDbReplicationManager.java`, lines 672
  to 681). So the scan thread waits for mongod's answer however long it takes, and the flag is
  read too late.
- **How it was confirmed:** the reference image (`mongot-conformance/test-overrides`) with mongod
  9.0.9 and a 3-member replica set, using the scenario `index-management.restart.updated-again` in
  `crates/mongot/tests/scenarios/generations.yaml` with its scan delay set to 120 seconds instead of
  45. The proxy in front of mongod holds every collection scan `aggregate` for 120 seconds. After a
  restart the scenario waits until the build of a staged definition has sent its scan again, then
  updates the index. Java crashed as described in 1 of 2 runs. In the other run the scenario's own
  next kill came before the minute was over. Before the wait step was added, the same scenario
  failed this way in 4 of 5 runs, whenever the update came while the scan was held. With the delay
  at 45 seconds the scan is answered within the minute, and Java passes the same scenario in 5 of 5
  runs. In 3 of them the run took about 70 seconds, because the stop waited for the held scan to be
  answered.
- **Suggested fix:** give the scan client a read timeout below the shutdown timeout, or close the
  scan cursor's connection when the scanner is told to stop, so a stop does not depend on mongod
  answering.

## 18. The `lowerBound` count and the order of ties change from one index build to the next

- **Trigger:** a sorted `$search` with more matches than `count.threshold` (default 1000) and the
  default count type `lowerBound`, on an index that was built again from the same documents, for
  example after a resync or on another node.
- **What happens:** `$$SEARCH_META.count.lowerBound` differs between builds, and so does the order
  of hits whose sort values tie. Within one build both are the same on every run. On 1M documents
  (`fz.text` of the speed comparison), three fresh builds gave for `{text: {query: "w0", path:
  "body"}, sort: {year: 1}}` the counts 20244, 48416 and 46233 of 364,985 matches, for the same
  query with `sort: {published: -1}` on `waed` 9363, 9373 and 30866, and 65 of 128 combinations of
  4 words, 8 sorts and 4 count settings changed. On 3000 documents a double sort gave 2437, 2056
  and 1820. The first hits of `sort: {year: -1}`, all with year 2024, also changed: 112 of the 128
  hit lists differed between builds. A user who pages or shows "more than N results" sees other
  numbers and another order after a rebuild.
- **Where:** `index/lucene/LuceneOperatorSearchManager.java` lines 36 to 43 pass the count threshold
  to `TopFieldCollectorManager` as its hits threshold (`index/lucene/AbstractLuceneSearchManager.java`
  lines 56 to 61), and `index/lucene/LuceneMetaResultsBuilder.java` line 83 reports `totalHits`.
  After the threshold Lucene's `TopFieldCollector` stops counting the documents that a comparator's
  competitive iterator skips (`index/lucene/query/sort/comparator/MongotNumericComparator.java`
  lines 101 to 175 for numbers and dates), and which documents those are depends on the segments.
  Ties are broken by Lucene document id, which follows the segments too. The initial sync indexes
  with several threads, so every build divides the documents over segments differently.
- **How it was confirmed:** official image, three fresh builds each of 1M and of 3000 documents,
  every query run three times per build. A sort led by the ascending score counted every match on
  every build. A sort led by the descending score counted every match on 3000 documents and
  between 188,096 and 191,422 of 364,985 on 1M.
- **Suggested fix:** none needed for correctness, since every number is a lower bound. A stable
  number would need a count that does not depend on the segments, for example
  min(total, threshold + 1).

## 19. An auto-embedding index never builds when a source `_id` starts with `$$`

- **Trigger:** an index with `autoEmbed` fields on a collection whose `_id` values include
  strings that start with `$$`, such as `"$$000100"`.
- **What happens:** the initial sync of the materialized view fails with "Command execution
  failed on MongoDB server with error 9 (FailedToParse): ''000100' starts with an invalid
  character for a user variable name'", logs "Error while trying to sync ... Retrying in 30
  seconds" and starts again from the beginning. Every attempt fails the same way, so the index
  never becomes queryable. A string `_id` that starts with a single `$` gives no error, but the
  window is read wrong: `"$000100"` is read as the field `000100`, which no view document has.
- **Where:** `replication/mongodb/initialsync/AutoEmbeddingSortedIdCollectionScanner.java` reads
  the view in pages bounded by the last source `_id` of a batch (lines 784, 786 and 795). The
  helper `typeUnbracketedRangeFilter` (lines 808 to 817) writes the bound into
  `{$expr: {<operator>: ["$_id", <bound>]}}` as it is. In an aggregation expression a string that
  starts with `$` is a field path and one that starts with `$$` is a variable, so the `_id` value
  is not compared as a value.
- **How it was confirmed:** the reference image (`mongot-conformance/test-overrides`) with mongod
  9.0.9 and a 3-member replica set: 2500 documents with `_id` `"$$000000"` to `"$$002499"` and an
  auto-embedding vector index on `plot`. The view never filled and the log shows the error above
  on all 10 attempts within 5 minutes. The profile of the same run with `"$000100"`-style ids
  shows the bare bound: `{$and: [{$expr: {$gte: ["$_id", "$000100"]}}, {$expr: {$lte: ["$_id",
  "$000100"]}}]}`.
- **Suggested fix:** write the bound as `{$literal: <bound>}`, as the Rust mongot does.

## 20. A vector index drops updates to fields it only stores

- **Trigger:** a `vectorSearch` index with `storedSource: {include: ["title"]}` whose `fields`
  do not contain `title`, on a collection (not a view). Then `updateOne` with
  `{$set: {title: "new"}}` and nothing else.
- **What happens:** the change event is judged not to touch the index and is skipped. A
  `$vectorSearch` with `returnStoredSource: true` keeps returning the old `title` until some
  later update touches a vector or filter field of the same document, or the index is rebuilt.
- **Where:** `replication/mongodb/common/ChangeStreams.java` keeps an update only when a path in
  its update description `isUsed` (lines 73 to 79). For search indexes,
  `index/definition/SearchFieldDefinitionResolver.java` counts stored paths as used
  (`getStoredSource().isPathToStored(path)`, line 78). For vector indexes,
  `index/definition/VectorFieldDefinitionResolver.java` checks only the `fields` paths and the
  `indexNamespace` path (lines 27 to 34), although `VectorIndexDefinition` has a `storedSource`
  (line 98).
- **How it was confirmed:** source only.
- **Suggested fix:** let `VectorFieldDefinitionResolver.isUsed` also return true for
  `storedSource` paths, as the search resolver does.

## Behaviour worth knowing

- **Disk thresholds:** initial syncs pause when the disk is 85 % full and resume only below 80 %
  (`config/provider/community/DiskMonitorConfig.java`, lines 27 and 28), so a short peak above
  85 % pauses every running sync until space is freed. The fraction is
  `(total - usable) / total` (`monitor/PeriodicDiskMonitor.java`, lines 143 to 146). Usable space
  excludes the blocks reserved for root, so mongot sees a higher fraction than `df`. On the ext4
  disk of these tests it was 84.17 % against 83.33 % in `df`; the gap depends on the reserved share.
- **Order of equal scores:** documents with equal scores are returned in the order of their Lucene
  document ids, and that order is not stable. Five documents with equal scores came back after the
  initial sync as 1 4 2 3 5, 1 3 5 2 4 and 1 3 5 2 4 on three fresh starts of the official image,
  and three documents inserted in one `insertMany` came back in three different orders.
- **Vector scores on arm64:** on CPUs without SVE the last bits of a score can change while the JIT
  compiles the kernel. Source only: read in the JDK 21 source, not run on hardware.
