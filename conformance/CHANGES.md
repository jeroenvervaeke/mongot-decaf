# Changes to the conformance suite

Every scenario that was changed, removed or quarantined while the suite was run against the
official Java image, with the reason in one line. The suite was copied from the mongot checkout at
commit `f3e432cb` (tag `v1.80.0`). Mechanical changes that touch many scenarios of one file are
listed once per file.

## Format and loader fixes

These changes make the scenarios parse as `scenario-format.md` defines them. They change no
expectation.

| Scenario or file | Change | Reason |
|---|---|---|
| `02-cursors.yaml` (11), `06a` (145), `06b` (106), `06c` (75), `06d` (73) | Bare `$$golden` and `$$absent` strings written as `{$$golden: true}` and `{$$absent: true}` | The format writes operators without an argument as a mapping; a bare string is a literal value |
| `cursors.explain.execution-stats-known-version` | Removed `$$rest: true` from the `last` document of `expectReceived` | `$$rest` is only valid inside an array; `last` is matched partially anyway |
| `04-initial-sync.yaml`, 3 scenarios with `generate.docSizeBytes` | Wrote the document size as a `$$fill` field in `doc` | `generate` takes `count` and `doc`; `docSizeBytes` and `payloadField` are not part of the format |
| `initial-sync.real.natural-resume-*` and one more in `04-initial-sync.yaml`, `vector.autoembed.mv.collection-created` | Moved `capture` from inside `expectReceived` to step level | The format puts `capture` at step level |
| `01-transport.yaml` (3), `06c`, `06d`, `07a` (2), `07b`, `09-vector-query.yaml` (2) | Error strings with embedded double quotes written as single-quoted or block YAML scalars | `runner inventory` matches error messages by their text; the values are unchanged |

## Scenarios fixed against the official image

The official image is the reference. Each row names the source line that explains its behaviour.

| Scenario | Change | Reason |
|---|---|---|
| `transport.stream.second-search-replaces-owned-cursors`, `transport.stream.half-close-keeps-cursors`, `transport.envoy.shadow-kills-cursors`, `transport.stream.cancel-ops-msg-stream` | Metric regexes match `mongot_cursorManager_trackedCursors` and `mongot_loadShedding_skippedDueToCancelledStream_total` | Every Prometheus name gets the `mongot_` prefix (`PrometheusServer.java:310`) |
| `index-management.list.pending-without-stats` | The `count: {$$gte: 2}` check of failed indexStats writes is wrapped in `wait.until` (10 s) | The updater runs every 2 s with the testing flag (`OnPremMongotBootstrapper.java:944-945`); the list step can come before the second attempt |
| `index-management.update.staged-rebuild-keeps-serving` | The wait for BUILDING also waits for `statusDetail[0].stagedIndex` | The top-level status turns BUILDING when the main generation stops being the latest (`IndexEntryMapper.java:235-256`), before the next indexStats write adds the staged generation |
| `index-management.metadata.startup-and-heartbeat` | Probes `/ready` before expecting the `ready: true` update | Only the `/ready` handler runs the readiness check that writes the flag (`ReadinessCheckRequestHandler.java:46`, `CommunityReadinessChecker.java:150-167`) |
| `index-management.topology.mismatch-then-recovery` | `count: 0` on catalog inserts counts from a mark set after setup | `setup.indexes` inserts the catalog entry of `default` through the same proxy |
| 9 `wait.until` conditions in `02-cursors.yaml` (view, getmore snapshot, replication, index-drop scenarios) | The condition is wrapped in `$$partial` | A strict reply match fails on `ok` and `vars`, so the wait could never hold; the step after each wait still asserts the full reply |
| `cursors.explain.execution-stats-8-1`, `-before-8-1`, `-unknown-version` | `explain: {$$golden: true}` replaced by the fixed plan root, section names and index name, with type checks for the stats; `golden` tag dropped | Record mode reported the golden nondeterministic: timings, per-segment `createScorer` counts, page faults and CPU time differ between runs (same approach as `query.explain.execution-stats-8-1` in 07c) |
| `transport.envoy.index-unavailable-retry-flag-off` | The wait for BUILDING has a 60 s timeout instead of 30 s | Without the testing flag the status refreshes every 30 s (`OnPremMongotBootstrapper.java:944-945`); passes took 33 s and one run on 8.0.40 timed out |
| `transport.envoy.quarantined-index-retry` | `<dataPath>` is `<dataDir>` in the patchJson path and its comment | `<dataPath>` is no placeholder of the format; the data directory is `<dataDir>` |
| `process.metrics.after-replication` | The step before the metrics check updates a document instead of inserting one | Only UPDATE events count as witnessed updates (`ChangeStreamDocumentUtils.java:540-558`), so an insert leaves the counter at 0 |
| `process.auth.x509-unknown-subject` | The log line contains `UserNotFound`, not `AuthenticationFailed` | mongod 9.0.9 and 8.0.40 both answer x509 auth for a subject with no `$external` user with error 11 `UserNotFound`; only SCRAM masks it as `AuthenticationFailed` |
| `process.crash.quarantined-journal-entry` | `/ready?allowQuarantinedIndexes=true` is polled until 200 instead of asked once | Past the quarantine check, readiness waits for the metadata updater's first refresh of this server's `serverState` entry (`CommunityReadinessChecker.java:85-95`) |
| `process.datadir.unsupported-format-version-rebuilds`, now `process.datadir.unsupported-format-version-crashes` | Expects startup to crash with "Index format version is not supported" instead of a rebuild | The journal is loaded before `IndexFormatVersionUpgrader` runs, and `IndexDirectoryHelper.getIndexDirectoryPath` throws for Lucene format versions up to 4 (`IndexDirectoryHelper.java:220-223`, called from `ConfigInitializer.java:266`). See the disagreement below |
| `initial-sync.parallel.planning-and-partitions`, `small-collection-sequential`, `sample-failure-falls-back`, `resume-requires-parallel`, `kill-and-resume`, `initial-sync.window.scan-window-ends-and-resumes` | Replaced by `initial-sync.parallel.community-scans-sequentially`, which asserts that a 40 000 document collection gets no collStats, no `$sample` and one natural-order scan | They set `internalOverrides.initialSync`, which is neither a config key nor a test override. Community passes `Optional.empty()` for every parallel-scan and scan-window setting (`InitialSyncConfigMapper.java:29-37`), so the parallel planner and scanner cannot run; the real 5 minute window stays covered by `scan-window-real-five-minutes` |
| `08e-analyzers-validation.yaml` (131) | The empty `$listSearchIndexes` reply expects `cursor.id: 0` as int32 instead of `{$numberLong: "0"}` | The cursor id is an `Integer` field (`ListSearchIndexesResponseDefinition.java:48-55`) |
| `vector.stored-source.returned` | Requires mongod 8.2 | `returnStoredSource` on a vector index needs 8.2 or later and fails otherwise (`VectorSearchCommand.java:190-225`) |
| `process.startup.metrics-before-health` | Starts mongot with `noWait` | A plain start returns once the gRPC port answers, and gRPC opens 30 ms before the health server (`OnPremMongotBootstrapper.java:465-478`), so the window this scenario checks was over before the next step |
| `steady-state.aggregate.*` and `steady-state.batch.view-*` (13) | None; the runner now expands `{{name}}` in expectation keys and string values (documented in `scenario-format.md`), and sends `view: {name, effectivePipeline}` for a setup index on a view | The scenarios already used `{{indexId}}` keys, which the matcher compared literally. A setup index on a view went to mongot without the view, so mongot built a plain collection index (`ViewPipeline.java:111-153` only runs for a view definition); mongod sends the view at the top level of `manageSearchIndex`, and `userCommand` rejects a `view` field |
| `steady-state.large.bson-too-large-rebuilds-while-queryable`, `steady-state.errors.non-invalidating-codes` | Hold the rebuild's `$natural` scan for 10 s after each injected error | A one-document rebuild finishes in about a second (`ReplicationIndexManager.java:1229` stages it at once), before `$listSearchIndexes` can show STALE or BUILDING |
| `steady-state.errors.transient-getmore-resumes-same-token` | The check for the resumed `$changeStream` waits up to 45 s | The resume comes after `DEFAULT_TRANSIENT_BACKOFF` of 30 s (`ReplicationIndexManager.java:81`); the query already passes on the first stream |
| `steady-state.errors.match-uuid-unsupported-fallback` | Wait raised from 60 s to 90 s | CursorNotFound and the rejected aggregate each cost a 30 s transient backoff, and `removeMatchCollectionUuid` (`ReplicationIndexManager.java:1136-1139`) is only used by the second resume, about 60 s after the mark |
| `steady-state.resume.graceful-restart-no-rescan`, `idle-token-advances`, `token-before-rename-kept`, `steady-state.lifecycle.rename-then-restart` | The recording mark moved before `mongot: restart` or `kill`, renamed `beforeRestart` / `beforeKill` | mongot resumes the change stream while it starts (`ReplicationIndexManager.java:503`), before the restart step returns, so a mark after it missed the aggregate |
| `operators.range.string-not-token`, `query.mapping.dynamic-strings-are-not-tokens`, `analyzers.normalizer.equals-needs-token` | The bound or value is two words (`"gamma delta"`, `"red fruit"`, `"x y"`, `"a b"`) | Without a token mapping the token normalizer splits the value; one word gives one token and an empty result, two give the error (`AnalyzedText.java:77-80`, `StringRangeQueryFactory.java:76`, `EqualsQueryFactory.java:122`) |
| `query.typeset.error.undefined-reference` | The create succeeds; the scenario waits for status FAILED with "Invalid definition: Invalid typeSets defined in index definition: [nope]" in `statusDetail` | The create command does not parse the full definition; the config manager does (`SearchIndexDefinition.java:339`, `:896-899`) and marks the index FAILED |
| `analyzers.validation.index.synonyms.duplicate` | The create succeeds; the scenario waits for status FAILED with "Invalid definition: \"synonyms\" cannot contain elements with the same name" | The create parser has no uniqueness rule for synonyms (`UserSearchIndexDefinition.java:67-72`); the full definition has one (`SearchIndexDefinition.java:89-95`) |
| `analyzers.synonyms.equivalent` | The synonym change stream's `cursor.batchSize` is expected as `1.0` | mongot calls `batchSize(1)` (`SynonymSyncMongoClient.java:62`) and the Java driver sends it as a double; the format compares numbers of the same type only |
| `vector.autoembed.config.only-query-key`, `key-file-not-owner-only`, `key-file-missing` | Expect "CanonicalModel: voyage-4 not registered yet, supported models are: []" without a code, as `vector.autoembed.config.disabled-without-keys` does | The definition omits `quantization`, so the parse looks the model up in the empty catalog (`VectorAutoEmbedFieldSpecification.java:277-290`) before `AutoEmbeddingIndexValidator` runs |
| `vector.autoembed.provider.indexing-headers`, `vector.autoembed.query.headers` | `lastHeaders` names written in lowercase; `scenario-format.md` says so | The fake provider stores the names as hyper gives them, in lowercase |
| `vector.autoembed.query.filter-on-auto-embed-field` | The index uses a `text` vector field (with a 1024-dimension query vector), not `autoEmbed` | The index over the materialized view replaces `autoEmbed` fields with vector fields on remapped paths and keeps `text` fields (`AutoEmbeddingIndexDefinitionUtils.java`, `getDerivedVectorIndexFields`), so the check at `VectorSearchFilterQueryFactory.java:187` only matches a `text` field |
| `vector.autoembed.query.filter-on-auto-embed-field-materialized` (new) | A filter on the `autoEmbed` source path is rejected with "Path 'description' needs to be indexed as filter" | What the official image does for the `autoEmbed` case (`MappingCompatibilityValidator.java:27`) |
| `vector.autoembed.replication.filter-only-update` | The `update` match names the view collection (`__mdb_internal_search.<indexId>-<hash>-1-0`) and expects `$set` of both filter fields | Lease and status writes are also `update` commands and were often the last one; the view write sets every filter field of the document |
| `vector.autoembed.indexing.batch-too-large` | The fault body is a document | The format takes the body as a document; the JSON string was refused before the run |
| `vector.autoembed.indexing.provider-429-retried`, `-5xx-retried` | READY wait raised from 60 s to 180 s | After the retried calls the view is STEADY within seconds, but the composite status reports its INITIAL_SYNC until later refresh cycles; READY came 90 s after the create in every run |
| All `setup.indexes` (runner) | The shortcut waits up to 120 s for READY, not 60 s | An auto-embedding index can lose its own lease version race (`StaticLeaderLeaseManager.java`, "Fenced by a newer leader; resyncing in place") and reach READY only after more 30 s refreshes; the wait ends at READY |
| `query.score.error.span-non-boost` | `score` moved from `span` into `span.term` | `span` has no `score` field and the parser rejected it first; a span term takes the score of its term (`SpanTermOperator.java:15-18`), which `LuceneQueryScorer.java:73-88` then refuses |
| `query.embedded.error.all-documents-not-allowed` | Expects "Operator: moreLikeThis not allowed in embeddedDocs" exactly, in place of a regex for two other messages | The path collection of `embeddedDocument` throws first (`Operators.java:161-165`); `06d` covers both this message and the validator's |
| `query.sort.error.meta-with-embedded-document`, `query.sort.error.scope-not-a-parent`, `query.embedded.scoped-sort`, `query.embedded.error.scoped-sort-with-return-scope`, `-scope-not-embedded`, `-field-not-sortable` | The sort's `embeddedDocument` gets an `operator` (`exists` on a child path, or the query's own `range` in `scoped-sort`) | `embeddedDocument` is parsed before the checks these scenarios name (`SortOptions.java:92-97`, `MongotSortField.java:24`), and without `operator` the parse fails first with "sort.embeddedDocument.operator" is required |
| `query.facet.error.vectorsearch-operator` | Checks the whole error message instead of its tail | The message starts with the parse context of the facet collector's operator field (`Operator.java:218`), which is fixed |
| `transport.opmsg.reply-frame` | `messageLength` 34 instead of 36 | 16-byte header, 4 flag bytes, 1 kind byte and the 13-byte `{ok: 1}` with an int32 (`MessageMessage.java:44-51`) |
| `transport.loadshed.*` (6) | The autoEmbed index has `modality`, `numDimensions`, `similarity` and the provider key files; the queued queries use `async: true`, and the scenario waits for the worker thread and the queue slot to be taken before the next query | An autoEmbed field without them is rejected at create; a note did not keep the runner from waiting for the reply; the async streams can reach mongot in any order, and pool and queue are both 1 (`BulkheadCommandExecutor.java:108-124`) |
| `transport.loadshed.cancelled-stream-skipped` | Expects two embedding calls, the last a query | One call embeds the indexed document; the skipped query never embeds |
| `transport.health.unhealthy-refusal` | Restarts mongot with an index while every member is down, and checks gRPC health first | Health stays down while a live index is UNKNOWN (`DefaultConfigManager.java:601-613`), which lasts until topology discovery gives up after 10 s (`InitialSyncHostProvider.java:306-319`) |
| `transport.envoy.quarantined-index-retry` | Breaks `indexes.0.index.mappings` in the journal and the same definition in mongod's index catalog | The journal has no `liveIndexes`; an unknown analyzer still parses; with a readable catalog definition the config updater drops the quarantined index and builds it again |
| `initial-sync.fault.change-stream-retryable-resumes` | The ShutdownInProgress fault is on the initial-sync change stream `aggregate`, not on a `getMore` | A 3 document scan ends in its first batch and the initial-sync change stream reaches the high-water mark in its aggregate reply, so the first `getMore` was the steady-state stream's; a retryable error is resumable (`InitialSyncException.java:189-194`) |
| `initial-sync.fault.bson-too-large-real-event` | The 5 s delay is on the scan aggregate instead of the change stream aggregate | The initial-sync change stream applies events only up to the scan's position (`BufferlessChangeStreamApplier.java:221-222`); an update after the scan went to steady state, which splits large events |
| `initial-sync.real.oplog-rollover-during-scan` | The scan `getMore` is held until a `clearFaults` after `truncateOplogBefore` | Rolling the 990 MB minimum oplog on three members takes longer than the fixed 15 s delay, so the change stream opened while T0 was still in the oplog |
| `initial-sync.fault.notablescan-real` | Asserts that the sync completes and `$listSearchIndexes` answers CommandFailed with the 291 metadata error, instead of a FAILED index | mongod 9.0.9 and 8.0.40 both run a `{$natural: 1}` hinted scan under notablescan; mongot's filtered `indexCatalog` read is what fails, and `AicListSearchIndexesCommand.java:121-122` returns it as 125. `initial-sync.fault.notablescan` keeps the FAILED path with an injected 291 |
| `initial-sync.shape.change-stream-starts-after-scan-snapshot` | Asserts `startAtOperationTime` on the `first` change stream instead of the `last` | After READY mongot opens its steady-state stream with `startAfter`, so the last stream can be that one; only the sync's stream starts at the scan time (`BufferlessChangeStreamApplier.java:302`) |
| `initial-sync.fault.query-rejected-by-settings-real` | The reject filter uses the shape of the scan mongot sent, set after the first build, and a stop, an oplog rollover and a start force the resync; the message is asserted on the staged index | The scan's `$addFields` key holds the index id (`MetadataNamespace.java:16-18`), so no hand-written shape matches it; the resync builds a staged generation while the main one stays STALE |
| `process.metrics.startup-families` | The `mongot_mongodb_version` tag is matched as `MongoDbVersion[major=.., minor=.., patch=..]` | The tag is the record's default `toString` (`MongoDbMetadataClient.java:168`, `MongoDbVersion.java:11`) |
| `vector.autoembed.config.disabled-without-keys` | Expects the parse error `CanonicalModel: voyage-4 not registered yet, supported models are: []` with no code, instead of the validator's BadValue | The definition omits quantization, so parsing looks the model up in the empty catalog before validation (`VectorAutoEmbedFieldSpecification.java:277-290`); the parse error has no code (`AbstractManageSearchIndexCommandFactory.java:34-35`). The validator message stays covered by the fast-path scenario at line 343 |
| `initial-sync.gapfree.view-membership-changes` | The first update has `multi: true` | It moves `_id` 1 and 2 into the view, but `update` changes one document unless `multi: true` (`scenario-format.md:507`), so `_id` 2 never entered it |
| `initial-sync.fault.change-stream-getmore-codes-requiring-resync-{286,280,136,175,43,26}` | 300 documents, the scan's getMore held while all are updated, then the fault on the next getMore; checks `*count-300` | With 3 documents and no writes the initial-sync change stream issues no getMore (`BufferlessChangeStreamApplier.java:331-337`, `BufferlessInitialSyncManager.java:661`), so the fault hit steady state: 43, 175 and 26 then resume after 30 s without a rescan, and 286, 280 and 136 resynced at once and passed by accident |
| `initial-sync.resume.kill-during-change-stream-phase` | Same 300-document setup; the 8 s hold and the kill target the initial-sync change stream's getMore | Same cause: the held getMore was steady state's, so the restart resumed steady state |
| `initial-sync.config.field-limit-exceeded-by-write-during-sync` | Empty collection; the change stream's aggregate is held while the wide document is inserted | `{_id: 1}` alone counts as 4 fields, over the minimum limit of 3, so the scan failed first; and the held getMore was steady state's |
| `initial-sync.real.rename-during-change-stream`, `initial-sync.real.drop-collection-during-change-stream` | The scan's aggregate is held while the collection is renamed or dropped | The held getMore was steady state's; the event has to fall before the opTime the change stream phase reads up to (`BufferlessInitialSyncManager.java:661`). The drop scenario passed by accident in steady state |

## Scenarios removed

| Scenario | Reason |
|---|---|
| `steady-state.synonyms.max-documents-limit` | Community sets no per-collection synonym document limit: `LuceneConfigMapper` passes `Optional.empty()` for `maxDocumentsPerSynonymCollection`, so `SynonymDocumentIndexer` never builds `Limits` (`SynonymDocumentIndexer.java:106`) and the FAILED status cannot occur. The `synonymDocLimit` setup field went with it |

## Shared files

| File | Change | Reason |
|---|---|---|
| `base-config.yaml` | gRPC, metrics and health servers bind `0.0.0.0` instead of `127.0.0.1` | mongot runs in a container and the runner reaches it through published ports, which cannot reach the container's loopback |
| `scenario-format.md`, driver envelope | Envelope fields named at the top level of `first` or `last` are kept | `initial-sync.shape.scan-and-change-stream-use-sessions` checks the explicit `lsid` that `DefaultInitialSyncMongoClient.java:252` adds; without this the format strips it and the true assertion could never pass |

## Format extensions

Scenarios used these without the format defining them. They are now part of `scenario-format.md`.

| Extension | Used by |
|---|---|
| Several comparison operators in one mapping (`{$$gte: a, $$lte: b}`), which must all hold | `query.count.lower-bound-above-threshold` |
| `note` on a scenario | 8 scenarios in `09-vector*.yaml` |
| `multi: true` on an `update` step | `initial-sync.real.large-transaction-during-scan` |
| `unset: [paths]` in `fault.transformReply` | `04-initial-sync.yaml` |
| `$$regex` uses look-around (Java regex syntax) | `04-initial-sync.yaml` |
| `find: {db, collection}` with a `$$ref` as collection | `09-vector-autoembed.yaml` |
| Generated documents get an int32 `_id` from 1 to `count` | `generate` and `insertGenerated` in `04` and `05` |
| `clearFaults` also ends the delay of requests a fault still holds | `initial-sync.real.oplog-rollover-during-scan` |

## Disagreements between the image and the source

| Where | Source intent | Image behaviour |
|---|---|---|
| Index format version 4 in the journal | `IndexFormatVersionUpgrader.java:35` says it drops indexes whose format version is unsupported | Startup crashes with "Index format version is not supported" before the upgrader runs, because loading the journal asks for the index directory first (`ConfigInitializer.java:266`, `IndexDirectoryHelper.java:220-223`). `process.datadir.unsupported-format-version-crashes` follows the image |
