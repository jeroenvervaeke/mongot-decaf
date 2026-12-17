# Coverage

`runner inventory --source <mongot checkout>` lists every error message, `Errors.java` code name
and parser field name of the Java mongot that no scenario, golden or fixture recipe uses (chapter
17, "Knowing the suite is complete"). This file lists those that cannot be reached from outside
mongot, with the reason and the source line. The inventory fails on any item that is in neither
place. Paths are under `src/main/java/com/xgen/mongot` at the pinned commit.

Branch coverage from `runner coverage report` is in the section of the same name at the end.

## Code that community cannot run

- Parallel natural-order initial sync: `InitialSyncPartitionPlanner`, `ParallelCollectionScanner`,
  `PartitionPlanningMongoClient`, `CollectionSamplingMongoClient` and the parallel resume branch of
  `BufferlessInitialSyncManager`. Community passes `Optional.empty()` for
  `enableParallelNaturalOrderScan` and `parallelPartitionCount`, so the setting is always false
  (`config/provider/community/InitialSyncConfigMapper.java:29-37`,
  `replication/mongodb/initialsync/config/InitialSyncConfig.java:196`).
  `initial-sync.parallel.community-scans-sequentially` pins the sequential scan instead.
- Scan windows shorter than 5 minutes: `collectionScanTime` is fixed by the same mapper.

## Configuration, protocol and error codes

### config/provider/community/OidcConfig.java

- `caFile must be set within the oidc config`: community never runs this check. The oidc field is declared ENTERPRISE (`MongoConnectionConfig.java:76-79`), so the main parse rejects any oidc block with "is not supported in the COMMUNITY edition" before parsing its value (`BsonDocumentParser.java:146-149`). The strict pre-parse does run `fromBson` under an ENTERPRISE context, but it swallows every parse error and logs it at DEBUG (`OidcConfig.java:319-324`).

### config/provider/community/parser/TokenEndpointField.java

- `is not a valid URI:`, `must be an absolute https URI with a host, without userinfo or a fragment`, `must specify a port between 1 and 65535`: tokenEndpoint is only parsed inside an oidc block. For the reason given under OidcConfig.java, community either rejects the block at the edition check or swallows the pre-parse error, so these messages are never output (`OidcConfig.java:319-324`, `BsonDocumentParser.java:146-149`).

### util/bson/parser/BsonDocumentParser.java

- `must declare an edition for on-prem configurations`, `must not specify an edition for Atlas configurations`: these are guards against programming errors. Every field the community config reads declares an edition, and the community bootstrapper always parses with the COMMUNITY environment (`MongotCommunity.java:87`), so neither branch is taken (`BsonDocumentParser.java:134-143`).

### util/bson/parser/UnparsedValueField.java

- `non-null`: it is passed as the expected type to `handleUnexpectedType` only when the value is BSON null, and `handleUnexpectedType` always reports a null value as "is required" instead of naming the expected type (`UnparsedValueField.java:15`, `BsonParseContext.java:67-68`).

### server/grpc/MessageMarshaller.java

- `cannot encode OP_MSG`: raised only when mongot's own reply message fails to serialize into a Netty buffer, which no client input can cause (`MessageMarshaller.java:35-44`).

### server/grpc/RawBsonMarshaller.java

- `cannot encode RawBsonDocument`: raised only when duplicating the byte buffer of mongot's own reply document fails, which no client input can cause (`RawBsonMarshaller.java:14-23`).

### embedding/providers/configs/VoyageApiSchema.java

- `Unsupported Voyage output_dtype for embedding decode:`: the decode dtype is set from `VoyageClient.getOutputDataType`, which only returns the names of VoyageEmbeddingDType values, so `fromName` never fails (`VoyageApiSchema.java:138`, `VoyageClient.java:939-948`).
- `service_tier`: sent only when the client uses the flex tier (`VoyageClient.java:203,210-211`). Community never enables it: the bundled model configs do not set useFlexTier and the materialized view mapper passes no flexTierWorkloads (`AutoEmbeddingMaterializedViewConfigMapper.java:41-70`).

### embedding/providers/configs/EmbeddingServiceConfig.java

- `invalid quantization value`, `apiToken`, `batchTokenLimit`, `changeStream`, `cloud`, `collectionScan`, `compatibleModels`, `credentials`, `embeddingProvider`, `errorHandlingConfig`, `expirationDate`, `geography`, `inferenceScope`, `initialRetryWaitMs`, `isDedicatedCluster`, `jitter`, `maxRetries`, `maxRetryWaitMs`, `modelConfig`, `modelName`, `outputDimensions`, `region`, `rpsPerProvider`, `supportedDimensions`, `tenantCredentials`, `useFlexTier`: in community these are parsed only from the resource `config/community/embedding-service-configs.yml` bundled in the jar, never from user input (`EmbeddingServiceManagerConfig.java:29,47-55`).

### embedding/providers/configs/EmbeddingConfigFactory.java

- `_provider`, `embeddingProvider`, `modelName`, `rpsPerProvider`: read only through EmbeddingServiceConfig, which community builds from the bundled resource (`EmbeddingServiceManagerConfig.java:29,47-55`).

### config/provider/community/embedding/EmbeddingServiceManagerConfig.java

- `configs`: the top-level key of the bundled resource `config/community/embedding-service-configs.yml`, not of the user config file (`EmbeddingServiceManagerConfig.java:29,38,54-55`).

### embedding/providers/congestion/AimdCongestionControl.java

- `idleTimeoutMillis`, `initialCwnd`, `linearIncrease`, `multiplicativeDecrease`, `slowStartThreshold`: these configure congestionControl, which the community mapper always passes as Optional.empty (`AutoEmbeddingMaterializedViewConfigMapper.java:41-70`).

### replication/mongodb/common/AutoEmbeddingMaterializedViewConfig.java

- `congestionControl`, `defaultMaterializedViewNameFormatVersion`, `flexTierWorkloads`, `leaseManagerHeartbeatIntervalMs`, `materializedViewOptimeUpdateIntervalMs`, `materializedViewSchemaVersion`, `materializedViewStatusRefreshIntervalMs`, `materializedViewWriterSocketTimeoutMs`, `resyncBackoffMs`, `staleLeaseDeleteGracePeriodMs`, `staleLeaseMarkGracePeriodMs`, `staleLeaseScanIntervalMs`, `transientBackoffMs`: the community mapper passes Optional.empty for each of these (`AutoEmbeddingMaterializedViewConfigMapper.java:41-70`).
- `enableSplitLargeChangeStreamEvents`: not a parameter of the create overload the community mapper calls, so it keeps its built-in value (`AutoEmbeddingMaterializedViewConfig.java:331-360`).
- `maxConcurrentEmbeddingInitialSyncs`: an internal name. The mapper derives it from the community keys `autoEmbedding.materializedView.numConcurrentInitialSyncs` or `replication.mongodb.numConcurrentInitialSyncs` (`AutoEmbeddingMaterializedViewConfigMapper.java:28-39`).

### replication/mongodb/common/MongoDbReplicationConfig.java

- `changeStreamInactivityThresholdSec`, `changeStreamKeepAliveIntervalSec`, `enableSteadyStateChangeStreamProjection`, `maxConcurrentEmbeddingInitialSyncs`, `numParallelChangeStreamReaders`, `steadyStatePriorityOptimeThresholdSeconds`, `steadyStatePriorityRatio`, `steadyStateSchedulingMethod`: the community mapper passes Optional.empty for each of these (`MongoDbReplicationConfigMapper.java:64-83`).
- `enableSplitLargeChangeStreamEvents`, `splitLargeChangeStreamEventsForInitialSync`: not parameters of the create overload the community mapper calls, so they keep their built-in values (`MongoDbReplicationConfig.java:228-248`).

### replication/mongodb/DurabilityConfig.java

- `commitInterval`, `numCommittingThreads`: internal names that are never parsed from the user config. The bootstrapper builds DurabilityConfig in code, with no committing thread count and the interval from `durability.commitIntervalMs` (`OnPremMongotBootstrapper.java:1246-1252`).

### replication/mongodb/initialsync/config/InitialSyncConfig.java

- `avoidNaturalOrderScanSyncSourceChangeResync`, `changeStreamCatchupTimeoutMs`, `changeStreamLagTimeMs`, `collectionScanTimeMs`, `parallelScanMaxConcurrentBatches`, `useAggregateCommand`: the community mapper passes Optional.empty for everything except enableNaturalOrderScan (`InitialSyncConfigMapper.java:28-37`).

### cursor/CursorConfig.java

- `bsonSizeHardLimitBytes`, `bsonSizeSoftLimitBytes`, `idRange`, `messageSizeLimitBytes`: the community mapper sets only the two idle cursor keys and passes Optional.empty for these (`CursorConfigMapper.java:14-21`).

### config/util/HysteresisConfig.java

- `closeThreshold`, `openThreshold`: never parsed. The bootstrapper builds every HysteresisConfig in code from the diskMonitor thresholds (`OnPremMongotBootstrapper.java:314-322,1228-1230`).

### lifecycle/LifecycleConfig.java

- `initializationThreads`, `useLifecycleManager`: the community bootstrapper always uses `LifecycleConfig.getDefault()` (`OnPremMongotBootstrapper.java:1265`).

### metrics/cache/ScrapeCacheConfig.java

- `backgroundRefreshIntervalSec`, `scrapeTimeoutSec`, `slowModeStickyDurationSec`, `throttleIntervalSec`: the community bootstrapper always uses `ScrapeCacheConfig.getDefault()` (`OnPremMongotBootstrapper.java:560`).

### metrics/micrometer/Percentiles.java

- `50th`, `75th`, `90th`, `99th`: telemetry. They are written only into FTDC and index metrics documents. Community exposes metrics through Prometheus, which reads the Micrometer meters directly (`FtdcScheduledReporter.java:357`, `IndexMetrics.java:148`).

### metrics/micrometer/SerializableDistributionSummary.java

- `mean`, `percentiles`: telemetry, for the same reason as Percentiles.java (`FtdcScheduledReporter.java:357`, `IndexMetrics.java:148`).

### metrics/micrometer/SerializableTimer.java

- `maxTimeSeconds`, `meanTimeSeconds`, `percentiles`, `timeUnit`, `totalTimeSeconds`: telemetry, for the same reason as Percentiles.java (`FtdcScheduledReporter.java:357`, `IndexMetrics.java:148`).

### config/manager/metrics/GroupedIndexGenerationMetrics.java

- `generations`: internal. The only reader is `CachedIndexInfoProvider.getGroupedIndexGenerationMetrics`, which no community code path serializes to a client, the catalog or the Prometheus endpoint (`CachedIndexInfoProvider.java:27`, `DefaultConfigManager.java:560`).

### config/manager/metrics/IndexGenerationStateMetrics.java

- `generationState`: internal, carried only inside GroupedIndexGenerationMetrics (`AllPresentIndexes.java:110-114`, `DefaultConfigManager.java:560`).

### config/provider/mongod/MongodConnectionString.java

- `mongodConnectionString`: no class outside its own package uses MongodConnectionString, so the community build never parses it (`MongodConnectionString.java:12-30`).

### util/mongodb/ReplicaSetSignature.java

- `createDate`: no class in src/main uses ReplicaSetSignature (`ReplicaSetSignature.java:23-31`).

### util/mongodb/serialization/MongoDbCollectionInfo.java

- `options`, `clusteredIndex`: parsed from every listCollections reply, but the only reader is the clustered check of the parallel scan planner (`InitialSyncPartitionPlanner.java:291`). That planner runs only when enableParallelNaturalOrderScan is true (`BufferlessInitialSyncManager.java:259`), which defaults to false and which the community mapper never sets (`InitialSyncConfig.java:76-80`, `InitialSyncConfigMapper.java:28-37`). The options have no observable effect in community.

### util/mongodb/Errors.java

- `CollectionUUIDMismatch`, `KeyNotFound`, `SearchIndexManagementHostUnreachable`: declared but never referenced anywhere else in src/main, so the codes have no effect (`Errors.java:48,69,72`).

### index/lucene/config/LuceneConfig.java

- `cancelAllMergesPerThreadTimeoutMs`, `cancelMergePerThreadTimeoutMs`, `concurrentSearchExecutorQueueSize`, `concurrentSearchExecutorThreads`, `concurrentVectorRescoringExecutorQueueSize`, `concurrentVectorRescoringExecutorThreads`, `deletesPctAllowed`, `disableMaxClauseLimit`, `enableTextOperatorNewSynonymsSyntax`, `forceMergeDeletesPctAllowed`, `maxMergedSegmentSize`, `numMaxMerges`, `refreshExecutorThreads`: the community mapper passes Optional.empty for each of these (`LuceneConfigMapper.java:82-113`).
- `docsLimit`, `enableConcurrentSearch`: hard-coded by the community mapper to `LuceneConfig.MAX_DOCS_LIMIT` and `true` (`LuceneConfigMapper.java:15,20,94,99`).
- `refreshInterval`, `numMaxMergeThreads`, `floorSegmentMB`: internal names that are never parsed from the user config. The mapper fills them from the community keys `indexing.lucene.refresh.intervalMs`, `indexing.lucene.mergeScheduler.concurrent.maxThreadCount` and `querying.lucene.vectorFloorSegmentMB` (`LuceneConfigMapper.java:43-58,77-80`).
- `vectorMergePolicyConfig`, `maxVectorInputMb`, `maxCompoundDataMb`, `segmentHeapBudgetMb`, `globalHeapBudgetMb`: computed by the mapper from `mergeBudgetMb` and the JVM heap size, never parsed (`LuceneConfigMapper.java:123-144`).
- `mergePolicyDiskUtilizationConfig`: built by the bootstrapper from the diskMonitor replication thresholds (`OnPremMongotBootstrapper.java:1224-1230`).

### index/lucene/directory/EnvironmentVariantPerfConfig.java

- `enableByteReadInstrumentation`: the community bootstrapper always uses `EnvironmentVariantPerfConfig.getDefault()` (`OnPremMongotBootstrapper.java:1266`).

## Index definitions, persistence and metrics

### index/analyzer/definition/OverriddenBaseAnalyzerDefinition.java

- `must have stopwords in order to support stem exclusion set`, `baseAnalyzer`, `stopwords`, `stemExclusionSet`: overridden base analyzers come only from the Atlas conf call. Community passes an empty analyzer list to the config manager (config/provider/community/CommunityConfigUpdater.java:244-250, the `List.of()` at line 247), and the `analyzers` array of a user definition is parsed as `CustomAnalyzerDefinition`, which has none of these fields (server/command/management/definition/common/UserSearchIndexDefinition.java:46-52). The only other parse is the analyzer list stored next to each index in the config journal (index/definition/AnalyzerBoundSearchIndexDefinition.java:34-36, read by config/backup/ConfigJournalV1.java:231), an internal file that mongot writes from that empty list.

### index/definition/VectorIndexDefinition.java

- `Expected index of type vectorSearch`: a defensive check. `IndexDefinition.fromBson` reads `type` first and only calls `VectorIndexDefinition.fromBson` for `vectorSearch` (index/definition/IndexDefinition.java:222-226). The other caller parses the config journal (index/definition/VectorIndexDefinitionGeneration.java:26, from config/backup/ConfigJournalV1.java:243), which mongot writes itself. A catalog entry with another type goes to `SearchIndexDefinition.fromBson` instead (index/definition/VectorIndexDefinition.java:393-397).

### index/definition/VectorAutoEmbedFieldSpecification.java

- `numDimensions cannot be resolved from model config`, `quantization cannot be resolved from model config`: raised only when the registered model config lacks `outputDimensions` or `quantization` (index/definition/VectorAutoEmbedFieldSpecification.java:296-306). Community registers models only from the bundled resource (config/provider/community/OnPremMongotBootstrapper.java:852, config/provider/community/embedding/EmbeddingServiceManagerConfig.java:29,54-73), and every model there sets both (src/main/resources/config/community/embedding-service-configs.yml:15,17,33,35,51,53,67,69). An unregistered model fails earlier with a different error (index/definition/VectorAutoEmbedFieldSpecification.java:287-292). Model configs without these values only arrive through the Atlas conf call.

### index/definition/IndexDefinitionGeneration.java

- `generation`: a field of the config journal entry for each index generation (index/definition/IndexDefinitionGeneration.java:21-22), read only from the journal file (config/backup/ConfigJournalV1.java:231,243, config/backup/JournalEntryIdentity.java:60,71). No command reply, catalog document or query result carries it.

### index/version/Generation.java

- `attemptNumber`, `formatVersion`, `userVersion`: the generation document nested under `generation` in the config journal (index/version/Generation.java:16-21,58), an internal persistence format. Not part of any reply or catalog document.

### index/IndexGenerationMetrics.java

- `attemptNumber`, `formatVersion`, `generationId`, `userVersion`: BSON codec of an in-memory metrics record (index/IndexGenerationMetrics.java:18-19,30-44,52-62). Its only serialization path is `IndexGenerationStateMetrics` and `GroupedIndexGenerationMetrics` (config/manager/metrics/IndexGenerationStateMetrics.java:51, config/manager/metrics/GroupedIndexGenerationMetrics.java:32), returned by `DefaultConfigManager.getGroupedIndexGenerationMetrics` (config/manager/DefaultConfigManager.java:560), which no production code calls. Nothing in community writes it to a reply, file or collection.

### index/IndexMetrics.java

- `appliedDocumentEventTypeCount`, `batchIndexingTimer`, `collectorTypeCount`, `concurrentCount`, `dbName`, `embeddedScopedFacetCount`, `embeddedScopedSortCount`, `explainCount`, `facetDrillSidewaysGenericCount`, `facetDrillSidewaysOptimizableCount`, `failedQueriesCount`, `fuzzyCount`, `highlightingCount`, `indexSizeBytes`, `indexStatus`, `initialSyncExceptionCount`, `knnBetaFilterOperatorTypeCount`, `lenientFailureCount`, `maxLuceneMaxDocs`, `noDataSortPositionCount`, `numFields`, `numFieldsPerDatatype`, `numHighCardinalityAggQueries`, `numLuceneMaxDocs`, `numMongoDbDocs`, `numNestedVectorFields`, `operatorTypeCount`, `phraseSynonymCount`, `replicationLagMs`, `replicationOpTime`, `requireSequenceTokensCount`, `requiredMemoryBytes`, `returnScopeCount`, `returnStoredSourceCount`, `scoreTypeCount`, `searchGetMoreCommandCount`, `searchResultBatchLatency`, `searchVectorSearchFilterOperatorTypeCount`, `sequenceTokenCount`, `sortCount`, `steadyStateExceptionCount`, `stringFacetsStateRefreshLatency`, `synonymCount`, `textMatchCriteriaCount`, `textSynonymCount`, `textSynonymsWithoutMatchCriteriaCount`, `tokenFacetsStateRefreshLatency`, `totalBytesProcessed`, `totalQueriesCount`, `trackingCount`, `vectorFieldSizeBytes`, `vectorQueryTypeCount`, `vectorSearchFilterCount`, `vectorSearchFilterOperatorCategoryCount`, `vectorSearchQueryVectorEncodingCount`, `wildcardPathCount`: field names of the BSON form of the per-index metrics record (index/IndexMetrics.java:65-74), which is only embedded in `IndexGenerationMetrics` (index/IndexGenerationMetrics.java:36,44) and so has the same dead-end serialization path as that file (config/manager/DefaultConfigManager.java:560). The Prometheus endpoint exports Micrometer meters, not this document. Telemetry, not exposed in community.

### index/blobstore/IndexSnapshotStatus.java

- `lastUploadedTime`, `optime`: status of index snapshot uploads to a blobstore (index/blobstore/IndexSnapshotStatus.java:28-31, index/blobstore/IndexBlobstoreSnapshotter.java:31). Community builds the index factory with no snapshotter manager (config/provider/community/OnPremMongotBootstrapper.java:988-997, the `Optional.empty()` at line 994 is the `snapshotterManager` parameter of index/lucene/LuceneIndexFactory.java:410-418). Atlas only. (`optime` is also declared in catalogservice/schema/IndexStatusP.java, which is outside this list.)

### index/lucene/commit/LuceneCommitData.java

- `isCleared`: the `indexWriterData` entry of Lucene commit user data (index/lucene/commit/LuceneCommitData.java:35-42), written with `setLiveCommitData` (index/lucene/writer/SingleLuceneIndexWriter.java:360,394). Internal persistence inside the Lucene index files.

### replication/mongodb/common/IndexCommitUserData.java

- `autoEmbeddingMetadata`, `backendIndexVersion`, `changeStreamResumeInfo`, `customVectorEngineLsn`, `exceededLimitsReason`, `indexStateInfo`, `initialSyncResumeInfo`, `staleStateInfo`: fields of the replication state mongot stores in Lucene commit user data (replication/mongodb/common/IndexCommitUserData.java:47-106,221), written at commit (replication/mongodb/SessionFencedDocumentIndexer.java:151,159,176) and read back on startup (replication/mongodb/RecyclableReplicationIndexManager.java:1075,1259). Internal persistence; the effects (resume after restart, staleness) are covered by behaviour scenarios, not by these names.

### replication/mongodb/common/InitialSyncResumeInfo.java

- `bufferlessInitialSync`, `bufferlessNaturalOrderInitialSync`, `bufferlessParallelNaturalOrderInitialSync`, `changeStreamApplication`, `collectionScan`: variants of the initial sync resume state nested under `initialSyncResumeInfo` in commit user data (replication/mongodb/common/InitialSyncResumeInfo.java:35-73, replication/mongodb/common/IndexCommitUserData.java:59). Internal persistence. (`collectionScan` is also declared in embedding/providers/configs/EmbeddingServiceConfig.java, which is outside this list.)

### replication/mongodb/common/BufferlessIdOrderInitialSyncResumeInfo.java

- `highWaterMark`, `lastScannedId`: resume state nested in commit user data (replication/mongodb/common/BufferlessIdOrderInitialSyncResumeInfo.java:18-22, under replication/mongodb/common/InitialSyncResumeInfo.java:47). Internal persistence.

### replication/mongodb/common/BufferlessNaturalOrderInitialSyncResumeInfo.java

- `highWaterMark`, `postBatchResumeToken`, `syncSourceHost`: resume state nested in commit user data (replication/mongodb/common/BufferlessNaturalOrderInitialSyncResumeInfo.java:18-25, under replication/mongodb/common/InitialSyncResumeInfo.java:58). Internal persistence.

### replication/mongodb/common/BufferlessParallelNaturalOrderInitialSyncResumeInfo.java

- `highWaterMark`, `initialSyncId`, `syncSourceHost`: resume state nested in commit user data (replication/mongodb/common/BufferlessParallelNaturalOrderInitialSyncResumeInfo.java:40-59, under replication/mongodb/common/InitialSyncResumeInfo.java:72). Internal persistence.

### replication/mongodb/common/PartitionResumeInfo.java

- `isDone`, `lowerRecordId`, `partitionId`, `resumeRecordId`, `upperRecordId`: per-partition entries of the parallel natural-order resume state (replication/mongodb/common/PartitionResumeInfo.java:33-46, under `partitions` at replication/mongodb/common/BufferlessParallelNaturalOrderInitialSyncResumeInfo.java:48). Internal persistence in commit user data.

### replication/mongodb/common/ChangeStreamResumeInfo.java

- `namespace`: part of the change stream resume point stored in commit user data (replication/mongodb/common/ChangeStreamResumeInfo.java:16-17, under replication/mongodb/common/IndexCommitUserData.java:47 and replication/mongodb/common/StaleStateInfo.java:32). Internal persistence.

### replication/mongodb/common/StaleStateInfo.java

- `backendIndexVersion`, `changeStreamResumeInfo`, `lastOptime`: the stale-index record nested under `staleStateInfo` in commit user data (replication/mongodb/common/StaleStateInfo.java:23-40, replication/mongodb/common/IndexCommitUserData.java:82). Internal persistence; the STALE status it leads to is visible, these names are not.

### replication/mongodb/common/AutoEmbeddingCommitMetadata.java

- `materializedViewDatabaseName`, `wasMatViewReady`: auto-embedding state nested under `autoEmbeddingMetadata` in commit user data (replication/mongodb/common/AutoEmbeddingCommitMetadata.java:57-62, replication/mongodb/common/IndexCommitUserData.java:105). Internal persistence.

### replication/mongodb/initialsync/InitialSyncMetricsMetadata.java

- `startTime`: the initial sync start time that mongot persists to a file in the data directory so the initial sync duration metric survives a restart (replication/mongodb/initialsync/InitialSyncMetricsMetadata.java:21-43, replication/mongodb/initialsync/InitialSyncQueue.java:945-946,970). Internal metrics bookkeeping; never in a reply.

## Queries, explain and vector search

### cursor/CursorFactory.java

- `Cannot execute $vectorSearch over search index '` (also server/command/search/VectorSearchCommand.java:597): unreachable without a race. A $vectorSearch against a search index is routed to DeprecatedVectorSearchCommand, which only hands the command to VectorSearchCommand when the initialized index is a vector index (server/command/search/DeprecatedVectorSearchCommand.java:153-158). The guards at cursor/CursorFactory.java:98 and VectorSearchCommand.java:597 fire only if the index is replaced by a search index between those two lookups.

### index/lucene/LuceneAggregationContextFieldResolver.java

- `" because it was not indexed.`: defensive. resolveField at index/lucene/LuceneAggregationContextFieldResolver.java:57 is only called for facet grouping fields through FacetContextBoundaryResolver.java:22, and LuceneFacetContext.validateQuery has already rejected a grouping field that is not indexed with the "not indexed as" message.
- `Token aggregation over embedded documents is not supported.`, `Numeric aggregation over embedded documents is not supported.`: defensive. Both checks (index/lucene/LuceneAggregationContextFieldResolver.java:130 and :232) fire only for a present returnScope, but withResolvedFields always passes Optional.empty() (:88, :95).

### index/lucene/LuceneFacetContext.java

- `This index does not support faceting over dates in embeddedDocuments. Upgrade your index in Atlas or perform a no-op index definition update to use this feature.` (index/lucene/LuceneFacetContext.java:425), `This index does not support faceting over numbers and dates in embeddedDocuments. Upgrade or recreate your index to use this feature.` (:447): unreachable in community. Both fire only when supportsEmbeddedNumericAndDateV2() is false, which needs an index feature version below 4 (index/definition/SearchIndexCapabilities.java:76-77). Community enables Feature.INDEX_FEATURE_VERSION_FOUR by default (featureflag/FeatureFlags.java:293), so every index it creates is version 4. Older index versions come only from Atlas.

### index/lucene/LuceneMetaResultsBuilder.java

- `Found multiple facets with same name :`: defensive. index/lucene/LuceneMetaResultsBuilder.java:251 merges facet results keyed by facet name, and facet names come from the keys of the facets document, which the BSON parser already keeps unique.

### index/lucene/LuceneUnifiedHighlighter.java

- `highlight: query value must be utf-8:`: defensive. index/lucene/LuceneUnifiedHighlighter.java:116 decodes query terms produced by analyzing Java strings, which are always valid UTF-8.

### index/lucene/explain/information/LongDistanceFeatureQuerySpec.java

- `pivotDistance`: never emitted. LuceneQuerySpecificationCreator always builds the spec with the no-argument constructor (index/lucene/explain/information/creator/LuceneQuerySpecificationCreator.java:101), so the field stays empty and is omitted.

### index/lucene/explain/information/SearchExplainInformation.java

- `vectorliteStats`, `vectorliteTrace`: never emitted in community. The only writers are the SearchExplainInformationBuilder setters (index/lucene/explain/information/SearchExplainInformationBuilder.java:109-115), which nothing in the source calls. The fields belong to the custom vector engine, which community cannot create (index/lucene/LuceneIndexFactory.java:629).

### index/lucene/explain/information/VectorSearchTracingSpec.java

- `unreachable`: not reachable from a scenario. A traced document is marked unreachable only when the HNSW graph of its segment has no path from the entry point to it (index/lucene/explain/knn/ReachabilityChecker.java:74). Segments below Lucene's tiny-segment threshold have no graph levels and are treated as fully reachable (ReachabilityChecker.java:61-67), and the larger graphs Lucene builds keep every node connected, so no document set a scenario can index produces a disconnected node.

### index/lucene/explain/information/VectorSearchSegmentStatsSpec.java

- `approximateStage`, `exactStage`, `visitedDocCount`: present per segment depending on how the initial sync split the documents into Lucene segments. Lucene picks approximate or exact search per segment from its size, and the entry then carries one of the two stages (index/lucene/explain/information/VectorSearchSegmentStatsSpec.java:20-21); `visitedDocCount` is written only when it is not 0 (:46). The flush timing of the initial sync decides the layout, so `vector.explain.tracing` and `vector.explain.tracing-filtered` check `id`, `executionType`, `docCount` and `filterMatchedDocsCount` of the first segment only.

### index/lucene/query/AutocompleteQueryFactory.java

- `error expanding query to order-agnostic form`: defensive. index/lucene/query/AutocompleteQueryFactory.java:165 wraps an IOException from analyzing an in-memory string, which the analyzers used here do not throw.

### index/lucene/query/LuceneQueryScorer.java

- `'dismax' score is not allowed for this query type`, `'embedded' score is not allowed for this query type`: defensive. Only compound accepts a dismax score (Score.fromBsonAllowDismax, index/query/scores/Score.java:78) and only embeddedDocument accepts an embedded score (Score.fromBsonAllowEmbedded, Score.java:87). LuceneQueryScorer handles both before scoreQuery (index/lucene/query/LuceneQueryScorer.java:46 and :56-58), and an embedded outerScore is parsed without them, so the branches at :104 and :106 are never taken.

### index/lucene/query/LuceneSearchQueryFactoryDistributor.java

- `embeddedDocument-scoped sort is not currently supported on this cluster`: shadowed. The same flag is checked first while parsing the query (index/query/SearchQuery.java:127, covered by query.embedded.error.scoped-sort-disabled), so index/lucene/query/LuceneSearchQueryFactoryDistributor.java:529 never runs with the flag off.

### index/lucene/query/TermLevelQueryFactory.java

- `Inappropriate use of backslashes is not allowed. Starting from Lucene 9,an expression like '\p' is not interpreted as the letter 'p' anymore.See LUCENE-9370 for details.` (also index/lucene/query/TermQueryFactory.java:52): never returned. The exception is raised with Type.LENIENT (index/lucene/query/TermLevelQueryFactory.java:51), and LuceneSearchQueryFactoryDistributor.java:755-760 replaces lenient errors with a MatchNoDocsQuery, so the query returns no results instead (covered by operators.regex.backslash-lenient).

### index/lucene/query/TextQueryFactory.java

- `unknown error while processing synonyms:` (index/lucene/query/TextQueryFactory.java:320), `unknown error processing synonyms:` (:330): defensive. They wrap exceptions from Lucene's synonym graph other than "fst must be non-null" and the "Index -1 out" IndexOutOfBoundsException, and no input reaches them.
- `Index -1 out` (index/lucene/query/TextQueryFactory.java:325): not a user-visible message. It is the prefix of Lucene's IndexOutOfBoundsException that the code matches before it returns "query analyzed to zero tokens; query must contain non stop words" (covered by operators.text.synonyms-stop-words-only).

### index/lucene/query/context/VectorQueryFactoryContext.java

- `is not indexed as a vector field` (also index/lucene/query/context/SearchQueryFactoryContext.java:202): shadowed. index/lucene/query/context/VectorQueryFactoryContext.java:129 and SearchQueryFactoryContext.java:202 run after the query-time mapping checks, which already reject a path that is not indexed as a vector (index/query/VectorQueryTimeMappingChecks.java:30 and SearchQueryTimeMappingChecks).

### index/query/operators/ApproximateVectorSearchCriteria.java

- `exact must be false or omitted for ApproximateVectorSearchCriteria` (index/query/operators/ApproximateVectorSearchCriteria.java:116), `exact must be true for ExactVectorSearchQuery` (index/query/operators/ExactVectorSearchCriteria.java:27): defensive. VectorSearchCriteria.java:127 picks the criteria class from the exact field, so each class only ever parses a matching value.

### index/query/points/GeoPoint.java

- `geoPoint`: dead code. GeoPoint.fromBson (index/query/points/GeoPoint.java:22) has no callers; geo operators parse points through Point.java.

### server/command/search/SearchAutoEmbeddingHelper.java

- `Embedding service not initialized for search auto-embedding`: defensive. The supplier checked at server/command/search/SearchAutoEmbeddingHelper.java:169 is memoized and never returns null once auto-embedding is configured (OnPremMongotBootstrapper initializeEmbeddingService), and without auto-embedding no autoEmbed index can exist.
- `Expected exactly one embedding result, got`: defensive. The provider client returns one result per input text (embedding/providers/clients/VoyageClient.java), so the check at server/command/search/SearchAutoEmbeddingHelper.java:188 always passes.

### server/command/search/VectorQueryEmbedder.java

- `Automated Embedding index query is invalid due to missing model`: shadowed. A text query reaches server/command/search/VectorQueryEmbedder.java:318 only with an embed request that carries a model: findEmbedRequestInfo resolves the model for auto-embedded paths (:136-145) and throws earlier for other paths (:132-135) and plain vector indexes (:303).
- `Error when preparing embedding request context: path '` (server/command/search/VectorQueryEmbedder.java:392, :430): shadowed. The path was already checked against the auto-embed fields at :132 and :197 before the request context is built.

### server/command/search/VectorSearchCommand.java

- `' does not match the index definition's indexNamespace path '`: unreachable in community. indexNamespace exists only on custom vector engine indexes (server/command/search/VectorSearchCommand.java:906), which community cannot create (index/lucene/LuceneIndexFactory.java:629).
