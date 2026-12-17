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

## Branch coverage

The report below comes from one run of every scenario file against mongod 9.0.9 on the coverage
image `mongot-conformance/coverage:f3e432cbea95`, the patched image with the JaCoCo 0.8.16 agent
(`runner coverage build`). Each file ran as `runner check --file <file> --image <coverage image>
--overrides-image <coverage image> --coverage cfcv-jacoco` into one volume made by `runner coverage
volume cfcv-jacoco`, and `runner coverage report --volume cfcv-jacoco --source <mongot checkout>`
wrote the report. It covers the six packages chapter 17 measures.

| Package | Branches covered | Branches missed | Lines covered | Lines missed |
| --- | --- | --- | --- | --- |
| `com.xgen.mongot.config` | 747 | 551 | 5674 | 1454 |
| `com.xgen.mongot.cursor` | 87 | 31 | 617 | 112 |
| `com.xgen.mongot.index.lucene.query` | 1255 | 829 | 4341 | 1329 |
| `com.xgen.mongot.index.query` | 1592 | 698 | 6119 | 1595 |
| `com.xgen.mongot.replication` | 1497 | 1885 | 8623 | 4908 |
| `com.xgen.mongot.server` | 820 | 353 | 4205 | 816 |

Every missed branch is listed below under its source file, with one of five reasons: unreachable
in community, defensive or shadowed, not reproducible from outside (races, Lucene segment layout,
timing), a measurement limit, or reachable with no scenario, with the reason there is none. Code
behind a feature flag counts as unreachable in community when the branch needs a value other
than the community default, even where a scenario sets the flag through the test override; code
with no caller in src/main counts as defensive. Files
are ordered by missed branches within each package; inner classes are counted with their file.
Line numbers are those of the report. The report was built from the patched source of the coverage
image, which only changes `server/grpc/HealthManager.java` and `server/http/HealthCheckServer.java`
and adds `server/http/TestHealthRequestHandler.java` and `server/http/TestOverrides.java`; line
numbers in those files follow the patched copy.

### Measurement limits

- Crash: `Crash` ends the JVM with `Runtime.halt`, which skips shutdown hooks
  (`util/Crash.java:343-345`), and the JaCoCo agent writes its data from a shutdown hook. A run that
  ends in a crash records nothing, so branches that only `startExpectFailure` scenarios (and the
  `process.crash.*` scenarios) take always read as missed.
- Shutdown: mongot shuts down in its own JVM shutdown hook (`util/Shutdown.java:20-30`), which runs
  at the same time as the JaCoCo hook. Close and shutdown paths are recorded only when mongot's hook
  gets there before JaCoCo writes its data.
- Throwing calls: JaCoCo marks a branch as covered only when it reaches a probe after it. A branch
  that leads straight into a call that always throws, such as `context.handleSemanticError` or
  `Check.checkArg`, has its probe after that call, so it reads as missed even when a scenario takes
  it. For example, `index-management.create.unknown-analyzer-reference` takes the
  non-empty side of `config/util/Invariants.java:278`, which leads into
  `throwIfUnresolvedAnalyzerIsUndefined` (`:283,292-293`).

Entries hit by one of these limits name the limit and the scenario that reaches the branch.

### com.xgen.mongot.config

#### config/manager/IndexInitialSyncRecovery.java

36 of 36 branches missed (lines 37-193). Unreachable in community: the class runs only when the `retainFailedInitialSyncDataOnDisk` feature flag is on (`config/manager/DefaultConfigManager.java:461-465`), which is off by default (`featureflag/Feature.java:48`) and not enabled by the community defaults (`featureflag/FeatureFlags.java:288-308`). With the flag on, a REQUIRES_RESYNC fault on the initial sync scan would mark the index FAILED with INITIAL_SYNC_REPLICATION_FAILED_RETRY (`replication/mongodb/ReplicationIndexManager.java:1596-1606`) and this class would retry it.

#### config/provider/community/CommunityReadinessChecker.java

34 of 70 branches missed (lines 88-93, 124, 208-298).

- Defensive or shadowed (2, line 88): the gRPC servers are started at `config/provider/community/OnPremMongotBootstrapper.java:467`, before the health server at `:478`, so /ready never sees NOT_STARTED.
- Defensive or shadowed (1, line 231): quarantined entries have no index in the config manager (`config/manager/ConfigInitializer.java:85-89`), and a quarantined live entry with a parseable staged successor is promoted at boot (`config/manager/ConfigInitializer.java:113-140`), so no IndexInformation carries a quarantined live id.
- Defensive or shadowed (15, lines 263, 266, 285, 287, 296-298): the invalid-definition bypass. The "Invalid definition: " prefix is only written into persisted indexStats rows (`config/provider/community/CommunityMetadataUpdater.java:575`), never into an in-memory IndexStatus, so the true side of 263, all of 266, the true side of 287 and all of 296-298 never run; the FAILED-false side of 285 is shadowed because 285 is only reached after 253 saw FAILED.
- Reachable, no scenario (8, lines 253, 255, 263, 285, 286, 287): /ready with a FAILED index, with and without `allowFailedIndexes`. Readiness memoizes true, so the index must be FAILED before the first readiness check, which needs a noStart setup whose fault does not also break the config updater's catalog reads; skipped for that reason.
- Reachable, no scenario (2, lines 208, 222): failing catalog or indexStats reads. Skipped for the same readiness memoization reason.
- Reachable, no scenario (3, line 277): /ready with a RECOVERING_TRANSIENT, RECOVERING_NON_TRANSIENT or STALE index. The DOES_NOT_EXIST side is covered by `process.readiness.missing-collection`; the other states need an index pushed into them (oplog fall-off, resync) before the first check, a large setup.
- Reachable, no scenario (3, lines 93, 124, 248): /ready before replication is initialized (93), with an expired heartbeat (124) and with a phasing-out index (248). Large setups (delayed restart, faulted heartbeat with a rewritten serverState row, open cursor across a drop), not written.

#### config/util/Invariants.java

31 of 76 branches missed (lines 211-345, 383-441, 526, 618-623, 654-698).

- Defensive or shadowed (20, lines 257, 322, 329, 330, 345, 383, 408, 423, 441): dead code. `throwIfCustomAndOverriddenAnalyzersShareNames` and `validateSynonymAndAutocompleteAnalyzerReferences` have no caller in src/main (`config/util/Invariants.java:250,310`).
- Defensive or shadowed (2, lines 211, 233): duplicate custom analyzer names are rejected while parsing (`server/command/management/definition/common/UserSearchIndexDefinition.java:52`, `index/definition/SearchIndexDefinition.java:72`), and community has no overridden analyzers (`config/provider/community/CommunityConfigUpdater.java:244-250`).
- Defensive or shadowed (1, line 292): the no-throw side. Both callers pass `Set.of()` as the invalid overridden names (`server/command/management/aic/AicCreateSearchIndexesCommand.java:207`, `server/command/management/aic/AicUpdateSearchIndexCommand.java:223`), so a non-empty unresolved set always throws.
- Measurement limit (1, line 278): the non-empty side leads straight into `throwIfUnresolvedAnalyzerIsUndefined`, which throws (`config/util/Invariants.java:283,292-293`). `index-management.create.unknown-analyzer-reference` reaches it.
- Reachable, no scenario (5, lines 618, 623, 654, 662, 671): a catalog entry that keeps its index id but changes its type, collection UUID, name or view, which DesiredConfigStateUpdater rejects (`config/manager/DesiredConfigStateUpdater.java:88-96`). `process.config.catalog-database-change-invariant` covers only the database branch (line 646); the other mutations need the same direct catalog write with another field and were not written.
- Reachable, no scenario (2, lines 526, 698): a hand-written config journal with duplicate generation ids or a staged entry without a live one crashes startup (`config/manager/ConfigInitializer.java:164-170`). Skipped as crash-only: the crash halts the JVM (`util/Crash.java:337-345`), so a scenario would still not count it.

#### config/provider/community/CommunityMetadataUpdater.java

30 of 82 branches missed (lines 128, 144, 451-485, 522, 535-560, 616).

- Defensive or shadowed (1, line 128): close() shuts the executor down before it sets closed (`config/provider/community/CommunityMetadataUpdater.java:121-122`), so run() never sees closed.
- Defensive or shadowed (1, line 616): the cache is loaded from the values of a map keyed by IndexStatsKey (`:390`) or from indexStats rows whose key is the unique `_id` (`:220-223`), so a duplicate key cannot occur.
- Reachable, no scenario (2, line 144): startup init failures after createIndexes succeeded. A `times: 1` fault on the serverState find before start can be consumed by another component, so the scenario was skipped.
- Reachable, no scenario (23, lines 451-485): the quarantine merge combinations (no stored indexStats row, a quarantined staged entry, a live generation in the staged slot; `:440-487`). Large setup (patched journals across restarts), not written.
- Reachable, no scenario (3, lines 522, 535, 560): an incompatible latest definition on a server whose main index is DOES_NOT_EXIST (`:522-538`). Large setup, not written.

#### config/provider/community/OtlpLogAppender.java

28 of 28 branches missed (lines 80-136). Reachable, no scenario: the appender is attached only when `logging.otlp` is configured (`config/provider/community/OnPremMongotBootstrapper.java:228-236`), and no scenario starts mongot with a valid `logging.otlp` block (`process.config.unknown-key-in-logging-otlp-is-fatal` crashes in the strict pre-parse). Not written because asserting the exported records needs an OTLP gRPC collector actor the runner does not have. The DEBUG and TRACE cases of the level switch (117) also need `logging.verbosity: DEBUG` or `TRACE`.

#### config/provider/community/MongoConnectionConfig.java

27 of 34 branches missed (lines 129-174).

- Unreachable in community (5, lines 129, 131, 145, 147): the oidc paths. The oidc field is ENTERPRISE (`config/provider/community/MongoConnectionConfig.java:74-80`) and the main parse rejects it (`util/bson/parser/BsonDocumentParser.java:146-149`), so the false side of 129, both sides of 131 and the ENTERPRISE sides of 145 and 147 never run.
- Defensive or shadowed (14, lines 166-174): `equals` has no caller; no code in src/main compares a MongoConnectionConfig, ReplicaSetConfig, RouterConfig or a record holding one.
- Measurement limit (6, lines 141, 145, 147, 157, 159): Crash halt. The exactly-one-mechanism error (141 and the community sides of 145, 147) is taken by `process.config.no-auth` and `process.config.both-auth`; the host checks by `process.config.host-or-srv-required` (two sides of 157) and `process.config.host-and-srv-exclusive` (159).
- Reachable, no scenario (2, lines 157, 159): an empty hostAndPort list together with srvHost. hostAndPort is required, so this needs `hostAndPort: []` plus an srvHost and a DNS actor for a real SRV record; large setup, not written.

#### config/manager/IndexActions.java

25 of 58 branches missed (lines 115, 153-203, 244, 275-282, 330-339, 383-407, 454).

- Reachable, no scenario (7, lines 115, 157, 163, 200, 203, 454): unresolved auto-embedding generations, which need an autoEmbed index whose materialized view cannot be resolved or one served STALE from its last commit (`index/autoembedding/AutoEmbeddingIndexGenerationFactory.java:100-145,296-333`). No scenario: the setup (faulted materialized view resolution, restarts, sync source change) is large and was left out of the config coverage scenarios.
- Defensive or shadowed (1, line 153): the not-instance side. `isAutoEmbeddingResolutionFailed` is true only for an UnresolvedAutoEmbeddingIndexGeneration or index (`index/autoembedding/AutoEmbeddingIndexGenerationFactory.java:195-197`), and each such generation wraps an UnresolvedAutoEmbeddingIndex (`index/autoembedding/UnresolvedAutoEmbeddingIndexGeneration.java:64,113,166`).
- Defensive or shadowed (1, line 163): the already-registered side; the reconstructed generation is registered once, right after it is created.
- Reachable, no scenario (1, line 177): the loop runs only when the journal holds staged indexes at startup (`config/manager/ConfigInitializer.java:84`), which needs a restart while a staged build is held. Large setup, not written.
- Reachable, no scenario (5, lines 244, 403, 407): success sides of `dropFromStaged`, reached by dropping or redefining an index while a staged generation exists (`config/manager/DesiredConfigStateUpdater.java:319-334`). Needs the staged scan held across several updates; large setup, not written.
- Reachable, no scenario (4, lines 275, 282): `dropQuarantined` runs when a quarantined index is no longer desired (`config/manager/IndexActions.java:283-286`). Needs the quarantined data-dir fixture plus deleting its catalog row; not written.
- Reachable, no scenario (1, line 330): a drop through the without-replication actions, done only by IndexFormatVersionUpgrader (`config/manager/IndexFormatVersionUpgrader.java:30,211,265`). Needs hand-made journals with old format versions; large setup, not written.
- Not reproducible from outside (1, line 339): the replication drop future fails only on an internal error in the lifecycle manager.
- Defensive or shadowed (4, lines 383, 407): failure sides of the lookups. Callers pass generations taken from the same catalog or staged set (`config/manager/DesiredConfigStateUpdater.java:271-273`, `config/manager/IndexFormatVersionUpgrader.java:211,265`).

#### config/manager/DefaultConfigManager.java

22 of 50 branches missed (lines 142-313, 415, 461-549, 617-687, 694-714).

- Unreachable in community (4, lines 142, 709, 714): the auto-embedding replication gate is always an open ToggleGate. Community builds the monitor with the three-argument `diskBased` (`config/provider/community/OnPremMongotBootstrapper.java:323-324`), whose builder defaults that gate to open (`monitor/ReplicationStateMonitor.java:46-55,102`), so `shouldAutoEmbeddingReplicationBePaused` (`config/manager/DefaultConfigManager.java:744`) is always false. Line 709 counts its mismatch side here.
- Reachable, no scenario (1, line 709): `hasAutoEmbeddingReplication` true with matching gates. It has no observable effect, so no scenario targets it.
- Unreachable in community (1, line 294): `communityDefault()` passes a flag list, so `isInitializedByInitialConfCall` is always true (`featureflag/dynamic/DynamicFeatureFlagRegistry.java:118,156-166`).
- Unreachable in community (2, lines 415, 687): the empty sync source sides. The lifecycle manager always gets `Optional.of(syncSourceConfig)` (`config/provider/community/OnPremMongotBootstrapper.java:1064-1067`).
- Defensive or shadowed (2, line 549): nothing in src/main calls `getReplicationStatus()`.
- Unreachable in community (1, line 313): the FAIL_FAST side needs the `quarantineUnparseableIndex` flag off; it is on in the community defaults (`featureflag/FeatureFlags.java:306`).
- Unreachable in community (1, line 461): needs `retainFailedInitialSyncDataOnDisk`, off by default (`featureflag/Feature.java:48`).
- Defensive or shadowed (1, line 262): phasingOut is created empty (`config/manager/DefaultConfigManager.java:200`) and IndexFormatVersionUpgrader drops it before startLifecycle (`config/manager/IndexFormatVersionUpgrader.java:125`); no cursors exist yet.
- Reachable, no scenario (2, lines 266, 270): an unresolved auto-embedding generation at startup (`index/autoembedding/AutoEmbeddingIndexGenerationFactory.java:100-145`). Large setup (faulted materialized view resolution across a restart), not written.
- Not reproducible from outside (1, line 153): the gauge reads 0 only if /metrics is scraped before the first `isReplicationInitialized` call that finds no UNKNOWN live index (`config/manager/DefaultConfigManager.java:601-612`); startup timing.
- Measurement limit (4, lines 500, 502): the index close lambda runs in `close()` at shutdown, in mongot's shutdown hook (`util/Shutdown.java:20-30`), which races the JaCoCo agent's hook. Every graceful stop reaches it, for example `index-management.metadata.shutdown-flag`.
- Not reproducible from outside (1, line 617): only a call that races with `close()`.
- Not reproducible from outside (1, line 694): disk utilization must cross a threshold while mongot runs; the data directory shares the host filesystem, so this depends on host disk usage. The at-startup pause is covered by `process.disk.pause-replication`.

#### config/provider/community/parser/TokenEndpointField.java

20 of 20 branches missed (lines 13-31).

- Measurement limit (8, lines 13, 23, 24, 31): the valid-URI path runs in the strict oidc pre-parse of `process.config.oidc-not-supported-in-community` and `process.config.oidc-unknown-key-is-fatal`, which both end in Crash halt.
- Unreachable in community (12, lines 13, 23, 24, 31): the error sides. tokenEndpoint is only parsed inside an oidc block; community runs that parse only in the strict pre-parse, which swallows parse errors (`config/provider/community/OidcConfig.java:319-324`), and then rejects the block at the edition check (`util/bson/parser/BsonDocumentParser.java:146-149`), so these errors are never output.

#### config/backup/ConfigJournalV1.java

19 of 30 branches missed (lines 68, 261-408).

- Defensive or shadowed (16, lines 399-408): nothing in src/main calls `ConfigJournalV1.equals`.
- Unreachable in community (1, line 282): FAIL_FAST requires the `quarantineUnparseableIndex` flag off (`config/manager/DefaultConfigManager.java:312-316`); it is on in the community defaults (`featureflag/FeatureFlags.java:306`).
- Reachable, no scenario (1, line 261): a journal entry that is not a document fails the read and crashes startup. No scenario, because it is crash-only; a scenario would still not count it (Crash halt, `util/Crash.java:337-345`).
- Measurement limit (1, line 68): the wrong-version side is taken by `process.crash.journal-wrong-version`, which ends in Crash halt.

#### config/manager/ConfigManagerChangePlanner.java

15 of 50 branches missed (lines 245-253, 308, 317-347, 355-367, 376, 392).

- Unreachable in community (1, line 392): modified analyzers are overridden analyzers, which only the Atlas conf call supplies; community passes an empty list (`config/provider/community/CommunityConfigUpdater.java:247`).
- Reachable, no scenario (3, lines 245, 253): a second definition change while a staged generation is still building, to a third definition and back to the live one. Needs the staged scan held across updates; large setup, not written.
- Reachable, no scenario (11, lines 308, 317, 323, 339, 343, 347, 355, 359, 363, 367, 376): the "differs" sides of each change reason: updateSearchIndex changing numPartitions, storedSource, analyzer, searchAnalyzer, analyzers or synonyms, or a catalog entry changing indexFeatureVersion, autoEmbeddingDefinitionVersion or view (`config/provider/community/CommunityConfigUpdater.java:181-183`). One update per property; no scenario was written for it (effort small).

#### config/provider/community/OtlpExporterFactory.java

15 of 28 branches missed (lines 76-136).

- Defensive or shadowed (1, line 76): the null side; the endpoint is a required string field, so the validator never gets null (`config/provider/community/OtlpTracingConfig.java:26-31`).
- Reachable, no scenario (12, lines 76, 85, 88, 91, 94, 97, 102, 106, 109): the error branches of validateEndpoint (empty, missing or non-https scheme, userinfo, path, query, fragment, no host, no port, port out of range), reached with a bad `tracing.otlp.endpoint` or `logging.otlp.endpoint`. Crash-only, so not written; a scenario would still not count them (Crash halt, `util/Crash.java:337-345`).
- Reachable, no scenario (2, line 136): canonicalEndpoint runs only when an exporter is built, which needs tracing enabled with otlp or a valid `logging.otlp`. `process.tracing.enabled` has no otlp block and `process.config.tracing-otlp-ca-certificate` keeps tracing disabled; a collector actor to assert exports does not exist, so not written.

#### config/provider/community/CommunityConfigUpdater.java

14 of 42 branches missed (lines 125, 236, 273-301, 337).

- Defensive or shadowed (1, line 125): PeriodicConfigMonitor.stop shuts its executor down before it calls close (`config/provider/monitor/PeriodicConfigMonitor.java:103-108`).
- Unreachable in community (1, line 236): the off side of `SHUT_DOWN_REPLICATION_WHEN_COLLECTION_NOT_FOUND`, on in the community defaults (`featureflag/FeatureFlags.java:298`).
- Reachable, no scenario (10, lines 273-286): the sharded branches need `syncSource.router`, reachable only by simulating a sharded cluster (a router pointing at the proxy plus a `getCmdLineOpts` fault replying `clusterRole: shardsvr`, `catalogservice/MongodTopologyMonitor.java:200-203`). Large setup, not written.
- Reachable, no scenario (2, lines 301, 337): a view index whose catalog definition is unreadable while the view pipeline changes (301, `:298-302`), and a vectorSearch index on a view whose pipeline is changed with `collMod` (337, `:335-341`). Not written (effort small to medium).

#### config/manager/DesiredConfigStateUpdater.java

13 of 34 branches missed (lines 134-172, 298-340).

- Reachable, no scenario (5, lines 134, 163, 172): a quarantined index that is dropped, live or staged. Needs the quarantined data-dir fixture plus deleting its catalog row; not written.
- Reachable, no scenario (3, lines 298, 340): SAME_AS_LIVE_DIFFERENT_FROM_STAGED and DIFFERENT_FROM_BOTH while the live index still has an outdated format version (`config/manager/DesiredConfigStateUpdater.java:353-370`). Needs the format-v5 fixture plus updates during the staged upgrade; large setup, not written.
- Reachable, no scenario (2, line 309): the same two cases during an ordinary staged build. Needs the staged scan held across updates; large setup, not written.
- Defensive or shadowed (2, lines 309, 340): compiler-generated default arms of the switches; every ModifiedIndexInformation type has an arm.
- Defensive or shadowed (1, line 340): DIFFERENT_FROM_LIVE_NO_STAGED with an outdated live format. IndexFormatVersionUpgrader stages a current copy of every supported non-current live index at startup (`config/manager/IndexFormatVersionUpgrader.java:146-178`), and unsupported ones are replaced (`:258-270`).

#### config/manager/IndexRecoveryStager.java

13 of 44 branches missed (lines 58-61, 141, 152, 199-207).

- Reachable, no scenario (7, lines 58, 60, 61, 205, 207): unresolved auto-embedding generations offered to recovery, gated by `isMongodReachableFromCachedTopology` (`config/manager/IndexRecoveryStager.java:58-70,203-207`). Large setup, not written.
- Reachable, no scenario (4, lines 199, 201): a staged index FAILED with INITIALIZATION_FAILED or AUTO_EMBEDDING_RESOLUTION_RETRY (`config/manager/IndexRecoveryStager.java:158-170`). Needs a corrupted staged Lucene directory or faulted materialized view resolution; large setup, not written.
- Unreachable in community (1, line 141): the off side of `shutDownReplicationWhenCollectionNotFound`, which is on in the community defaults (`featureflag/FeatureFlags.java:298`).
- Defensive or shadowed (1, line 152): the duplicate side. The recovering list holds RECOVERING_NON_TRANSIENT, recoverable FAILED or STALE indexes (`:54-60`) and the collection-not-found list holds DOES_NOT_EXIST indexes (`:116`), so no index id is in both.

#### config/manager/ConfigInitializer.java

12 of 22 branches missed (lines 70, 104-247).

- Unreachable in community (7, lines 70, 176, 198, 209): desiredIndexIds comes from the initial conf call; community passes `Optional.empty()` (`config/provider/community/OnPremMongotBootstrapper.java:1078-1080`).
- Reachable, no scenario (1, line 104): a quarantined staged journal entry (`config/manager/ConfigInitializer.java:300-310`). Needs a journal with a staged entry, which in turn needs a restart while a staged build is held; large setup, not written.
- Reachable, no scenario (1, line 136): an unparseable live entry with a parseable staged entry for the same index id (`config/manager/ConfigInitializer.java:148-161`). Large setup (hand-made journal), not written.
- Reachable, no scenario (3, lines 239, 247): parseable and unparseable entries in `deletedIndexes` at startup (`config/manager/ConfigInitializer.java:240-259`). Needs a patched journal and an existing generation directory; no scenario was written for it (effort small).

#### config/manager/IndexFormatVersionUpgrader.java

12 of 20 branches missed (lines 114-233).

- Reachable, no scenario (10, lines 114, 131, 154, 158, 225, 233): journals with an unsupported live format version (formatVersion 7 parses, `index/version/IndexFormatVersion.java:104-125,181-183`), a non-current staged entry, or a non-current live entry with a current staged entry (`config/manager/IndexFormatVersionUpgrader.java:135-143,158-167,233-255`). Versions 1-4 crash earlier (`process.datadir.unsupported-format-version-crashes`). Needs hand-made journals and data directories per variant; large setup, not written.
- Defensive or shadowed (2, lines 154, 225): the non-current staged sides; non-current staged indexes are dropped first (`config/manager/IndexFormatVersionUpgrader.java:77-81`).

#### config/provider/community/OidcConfig.java

12 of 20 branches missed (lines 46-298, 303-328).

- Unreachable in community (2, line 46): `validate` is never run, because the main parse rejects the ENTERPRISE oidc field (`config/provider/community/MongoConnectionConfig.java:76-79`, `util/bson/parser/BsonDocumentParser.java:146-149`).
- Measurement limit (6, lines 307, 325, 328): the strict pre-parse of an oidc document (the document sides of 307, both sides of 325 and 328) is taken by `process.config.oidc-is-enterprise-only`, `process.config.oidc-not-supported-in-community` and `process.config.oidc-unknown-key-is-fatal`, which all end in Crash halt.
- Reachable, no scenario (4, lines 298, 303, 307): the shape checks for a missing or non-document `syncSource`, a non-document `replicaSet` or `router`, and a non-document `oidc`. The main parse then rejects each config, so they are crash-only and were skipped; a scenario would still not count them (Crash halt).

#### config/manager/StagedIndexesSwapper.java

11 of 26 branches missed (lines 42-80, 100-102).

- Defensive or shadowed (1, line 42): every staged index has a live one, checked by `validateStagedIndexesSubsetOfLive` (`config/util/Invariants.java:465,688-702`).
- Reachable, no scenario (3, lines 60, 61): a staged collection-not-found generation replacing an unresolved auto-embedding one. Large setup, not written.
- Unreachable in community (2, lines 78, 102): the off side of `SHUT_DOWN_REPLICATION_WHEN_COLLECTION_NOT_FOUND` (line 78), on in the community defaults (`featureflag/FeatureFlags.java:298`), and the collection-not-found side of line 102, which with the flag on returns at lines 80-82 first.
- Reachable, no scenario (4, lines 80, 100, 101, 102): premature swaps: a staged generation while the live index is DOES_NOT_EXIST for a missing collection (80), and a live index FAILED without a recoverable reason while a staged generation builds (100-102). Needs the staged scan held during an update; large setup, not written.
- Not reproducible from outside (1, line 101): the live index is UNKNOWN only between startup and its first status.

#### config/provider/community/ConnectionInfoFactory.java

11 of 22 branches missed (lines 81-93, 132-135, 226-294).

- Unreachable in community (8, lines 132, 135, 226, 229, 294): the oidc branches, for the reason given under MongoConnectionConfig.java (`util/bson/parser/BsonDocumentParser.java:146-149`).
- Reachable, no scenario (2, lines 81, 93): the single-host URI with a read preference is only built for the mongos client (81, `config/provider/community/InitialSyncHostProvider.java:242-248`), and the srvHost URI (93) needs an srvHost source. Both need a simulated sharded cluster or a DNS actor; large setups, not written.
- Reachable, no scenario (1, line 270): a SCRAM client certificate (`scramAuth.tls.tlsCertificateKeyFile`) against the TLS replica set. Not written (effort small).

#### config/provider/community/embedding/EmbeddingServiceManagerConfig.java

11 of 22 branches missed (lines 58-74, 135-175).

- Unreachable in community (7, lines 58, 135, 141, 143, 149, 156, 167): the resource is bundled in the jar (58), and its shape is fixed: every entry has `config.modelConfig` and none sets `_provider`, `credentials`, `query` or `isDedicatedCluster` (`src/main/resources/config/community/embedding-service-configs.yml:11-12,29,47,63`).
- Defensive or shadowed (2, line 175): `toBson` has no caller; the only caller uses `configs()` (`config/provider/community/OnPremMongotBootstrapper.java:847-848`).
- Defensive or shadowed (2, line 74): compiler-generated try-with-resources branches for a null resource and a failing close; the classpath resource is always present and closing it does not fail.

#### config/manager/IncompatibleIndexes.java

10 of 18 branches missed (lines 80-101, 157, 174-185).

- Defensive or shadowed (1, line 101): the null side. `removeLiveIndex` is called only from `removeAllExcept` with ids read from `getLiveIndexes()` (`config/manager/IncompatibleIndexes.java:183-186`).
- Reachable, no scenario (5, lines 101, 174, 185): a quarantined index dropped (`config/manager/IndexActions.java:283-286`). Needs the quarantined fixture plus deleting its catalog row; not written.
- Reachable, no scenario (4, lines 80, 157): a quarantined staged entry (157) and two unparseable live journal entries with the same index id (80, `config/manager/ConfigInitializer.java:285-297`). Hand-made journals with a staged entry; large setup, not written.

#### config/provider/mongod/MongodConnectionString.java

10 of 10 branches missed (lines 46-54). Defensive or shadowed: `equals` of a class that no code outside its own package uses (`config/provider/mongod/MongodConnectionString.java:12-30`).

#### config/provider/CommonUtils.java

9 of 28 branches missed (lines 76-77, 89, 111-288, 315).

- Unreachable in community (8, lines 76, 77, 89, 111, 113, 288): the community bootstrapper passes ReplicationMode.DISK_UTILIZATION_BASED to the Lucene factory and ENABLE to the auto-embedding factory (`config/provider/community/OnPremMongotBootstrapper.java:1041,1055`), so the other mode branches never run, and the sync source is always present (`:1067`, `config/provider/community/CommunityConfigUpdater.java:131`), so the empty branches of 89 and 111 never run.
- Reachable, no scenario (1, line 315): the auto-embedding gate closed at startup, reached by the pause-at-initialization setup (`process.disk.pause-replication`) with embedding configured and an autoEmbed index. Large setup, not written.

#### config/provider/community/CommunityServerInfo.java

8 of 10 branches missed (lines 59-63). Defensive or shadowed: `equals` and `hashCode` have no caller; no code in src/main compares a CommunityServerInfo or uses it as a set or map key.

#### config/provider/community/MongoReadPreferenceName.java

7 of 14 branches missed (lines 16-30). Reachable, no scenario: the scenarios use only primary, secondary and secondaryPreferred, and none starts with tagSets on a non-primary preference. Configs with `nearest`, `primaryPreferred` and tagged members would reach the other arms; not written (effort small, medium for tags).

#### config/manager/AllPresentIndexes.java

6 of 29 branches missed (lines 101, 179-180, 253).

- Reachable, no scenario (2, line 101): a group with only phasing-out generations, which appears when an index is dropped while a cursor keeps its generation open (`config/manager/PhasingOutIndexesDropper.java:43`). No scenario holds a cursor open across a drop and then reads the group; not written (effort small).
- Defensive or shadowed (1, line 101): the all-absent side of the checkState; ids are looked up from the same config state.
- Reachable, no scenario (2, lines 179, 253): an unresolved search-type auto-embedding index. Large setup, not written.
- Defensive or shadowed (1, line 180): the derived index of a search-type auto-embedding definition is always a SearchIndex (`index/autoembedding/AutoEmbeddingIndexGenerationFactory.java:147-149`).

#### config/manager/ConfigState.java

6 of 16 branches missed (lines 288, 442, 484-489).

- Unreachable in community (1, line 288): the off side of `indexFeatureVersionFour`, on in the community defaults (`featureflag/FeatureFlags.java:293`).
- Unreachable in community (1, line 442): the non-Lucene engine side. VECTORLITE generations belong to the custom vector engine, which community cannot create (`index/lucene/LuceneIndexFactory.java:629`).
- Reachable, no scenario (4, lines 484, 489): `resetUnresolvedAutoEmbeddingIndexes` on a sync source change (`config/manager/ConfigState.java:208-211,478-495`) with an unresolved auto-embedding generation at that moment. Large setup (faulted resolution plus a replica set member restart), not written.

#### config/manager/IndexDropWatchdog.java

6 of 10 branches missed (lines 35-73).

- Defensive or shadowed (2, line 35): the only production threshold is the constant 5 minutes (`config/manager/IndexActions.java:46,57`).
- Not reproducible from outside (4, lines 46, 60, 73): a drop must take longer than 5 minutes (`config/manager/IndexActions.java:46`); line 60 also needs a race between `reportOverdue` and `close`.

#### config/provider/community/ServerConfig.java

6 of 20 branches missed (lines 85-201). Measurement limit: server name and gRPC TLS validation errors, taken by `process.config.server-name-blank` (85), `process.config.server-name-too-long` (89), `process.config.server-name-invalid-chars` (93), `process.config.grpc-tls-without-cert` (193), `process.config.grpc-mtls-without-ca` (198) and `process.grpc-tls.password-without-cert` (201), all ending in Crash halt.

#### config/provider/community/embedding/AutoEmbeddingIndexValidator.java

6 of 64 branches missed (lines 67, 155, 259, 301-305, 333).

- Defensive or shadowed (2, lines 67, 333): both callers check isAutoEmbeddingIndex first (`server/command/management/aic/AicCreateSearchIndexesCommand.java:141`, `server/command/management/aic/AicUpdateSearchIndexCommand.java:243,248`), so neither the non-auto-embedding throw nor the "regular vector field without autoEmbed field" case occurs.
- Defensive or shadowed (1, line 259): the conflict throw is shadowed by the same check during definition parsing (`index/definition/SearchIndexDefinition.java:342,849-858`).
- Unreachable in community (1, line 155): the missing-supportedDimensions side; every bundled model sets supportedDimensions (`src/main/resources/config/community/embedding-service-configs.yml:16,34,52,68`).
- Reachable, no scenario (2, lines 301, 305): dynamic mappings nested inside a `document` (301) or `embeddedDocuments` (305) field of an auto-embedding search index. `process.autoembed-validation.shapes` sends only top-level `dynamic: true`.

#### config/provider/mongod/ConfigUpdaterUtils.java

6 of 8 branches missed (lines 68-73).

- Unreachable in community (5, lines 68, 72, 73): community calls resolveNonexistentUuidsOnDirectMongod with `Optional.empty()` for the metrics factory (`config/provider/community/CommunityConfigUpdater.java:237-241`).
- Reachable, no scenario (1, line 68): a failed listCollections. Skipped because the call uses the direct mongod connection and it is not confirmed that this connection goes through the fault proxy.

#### config/provider/community/FtdcCommunityConfig.java

5 of 10 branches missed (lines 75-116).

- Defensive or shadowed (1, line 75): `--noFtdc` is a boolean option with arity 0 (`config/provider/community/FtdcCommunityConfig.java:55-56`), so picocli only ever sets it to true and the lambda never sees false.
- Measurement limit (4, lines 102, 108, 112, 116): validation errors taken by `process.config.ftdc-directory-too-small`, `process.config.ftdc-file-too-small`, `process.config.ftdc-limits` and `process.config.ftdc-period-too-short`, which end in Crash halt.

#### config/provider/community/InitialSyncHostProvider.java

5 of 22 branches missed (lines 242-275, 308-340, 345).

- Defensive or shadowed (1, line 345): the CONNECTING check; the driver reports a server it is still connecting to with type UNKNOWN, which the first operand already catches.
- Reachable, no scenario (3, lines 242, 308, 340): the mongos branches need a simulated sharded cluster, and an empty server list needs an srvHost that has not resolved. Large setups, not written.
- Reachable, no scenario (1, line 275): nearest selection, with `replicationReader.readPreference: nearest`. Not written (effort small).

#### config/provider/community/TlsConfig.java

5 of 12 branches missed (lines 35-44).

- Measurement limit (4, lines 35, 39, 43, 44): validation errors taken by `process.config.scram-tls-cert-without-tls`, `process.config.scram-tls-ca-without-tls` and `process.config.scram-tls-password-without-cert`, which end in Crash halt.
- Reachable, no scenario (1, line 44): a sync source tls block with both `tlsCertificateKeyFilePasswordFile` and `tlsCertificateKeyFile` that starts; no scenario connects to mongod with an encrypted client key.

#### config/util/AuthMode.java

4 of 4 branches missed (lines 15-16). Defensive or shadowed: dead code, nothing in src/main calls `AuthMode.fromString` (`config/util/AuthMode.java:15-16`).

#### config/util/IndexDefinitions.java

4 of 4 branches missed (lines 64-74). Defensive or shadowed: dead code, `searchIndexDefinitions` and `vectorIndexDefinitions` have no caller in src/main (`config/util/IndexDefinitions.java:64,74`).

#### config/util/TlsMode.java

4 of 4 branches missed (lines 16-17). Defensive or shadowed: dead code, nothing in src/main calls `TlsMode.fromString` (`config/util/TlsMode.java:16-17`).

#### config/provider/community/DiskMonitorConfig.java

3 of 6 branches missed (lines 48-64). Measurement limit: threshold-order errors taken by `process.config.disk-pause-below-resume` (48), `process.config.disk-initial-sync-pause-below-resume` (56) and `process.config.disk-initial-sync-resume-order` (64), which end in Crash halt.

#### config/provider/community/DroppedCollectionIndexCleaner.java

3 of 26 branches missed (lines 151, 153, 182).

- Reachable, no scenario (2, lines 151, 153): a fake active peer serverState row with no indexStats row for the index, or whose stagedIndex is not DOES_NOT_EXIST; the catalog entry is then kept (`:147-155`). `process.metadata.dropped-collection-cleanup-no-active-servers` covers only the empty peer list; these variants were not written.
- Not reproducible from outside (1, line 182): the cleaner must run between a collection being created under the index's UUID and the next status refresh.

#### config/provider/community/ReadPreferenceConfig.java

3 of 6 branches missed (lines 85-86).

- Measurement limit (2, lines 85, 86): the PRIMARY-with-tagSets error is taken by `process.config.tag-sets-with-primary`, which ends in Crash halt.
- Reachable, no scenario (1, line 86): `tagSets: []` with primary. Not written (effort small).

#### config/provider/community/CommunityAutoEmbeddingConfig.java

2 of 4 branches missed (lines 187-200). Reachable, no scenario: the "> 100" validators of `globalMemoryBudgetHeapPercent` and `perBatchMemoryBudgetHeapPercent` (`config/provider/community/CommunityAutoEmbeddingConfig.java:182-206`). Crash-only, so not written; a scenario would still not count them (Crash halt, `util/Crash.java:337-345`).

#### config/provider/community/ConfigSpliceUtil.java

2 of 12 branches missed (lines 64-77). Measurement limit: CLI and config clash errors, taken by `process.cli.flag-into-scalar-section` and `process.cli.flag-conflicts-with-file`, which end in Crash halt.

#### config/provider/community/MetricsConfig.java

2 of 4 branches missed (lines 133-136). Measurement limit: blank path errors taken by `process.config.metrics-tls-blank-cert` and `process.config.metrics-tls-blank-ca`, which end in Crash halt.

#### config/provider/community/OnPremMongotBootstrapper.java

2 of 32 branches missed (lines 620, 760).

- Reachable, no scenario (1, line 620): tracing enabled with an otlp block. `process.tracing.enabled` covers tracing without otlp; asserting the exported spans needs an OTLP collector actor, so it was not written.
- Measurement limit (1, line 760): the unresolvable-address throw is taken by `process.bootstrap.unresolvable-address`, which ends in Crash halt.

#### config/provider/community/OtlpTracingConfig.java

2 of 8 branches missed (lines 64-68). Reachable, no scenario: the "not a document" branches of validateStrict (`tracing: "x"`, `logging: {otlp: "x"}`). The main parse then rejects the type, so they are crash-only and were not written; a scenario would still not count them (Crash halt, `util/Crash.java:337-345`).

#### config/provider/community/X509Config.java

2 of 4 branches missed (lines 87-92). Measurement limit: x509 errors taken by `process.config.x509-without-ca` and `process.config.x509-without-cert`, which end in Crash halt.

#### config/provider/monitor/PeriodicConfigMonitor.java

2 of 4 branches missed (lines 87-131).

- Unreachable in community (1, line 87): the period is fixed at 1 s (`config/provider/community/OnPremMongotBootstrapper.java:130,1183`), so 30 periods are always below the 5 minute threshold.
- Defensive or shadowed (1, line 131): dead code. RetriableConfigUpdateException is never constructed in src/main (`config/updater/RetriableConfigUpdateException.java:11` is its only constructor), so consecutiveFailures stays 0.

#### config/backup/JournalEditor.java

1 of 2 branches missed (lines 72). Defensive or shadowed: callers pass generation ids taken from the config state, and `currentJournal()` is built from that same state (`config/manager/ConfigState.java:416`).

#### config/manager/PhasingOutIndexes.java

1 of 2 branches missed (lines 28). Defensive or shadowed: a generation id is added to phasingOut once, when it leaves the catalog or staged set.

#### config/manager/PhasingOutIndexesDropper.java

1 of 4 branches missed (lines 43). Reachable, no scenario: a phasing-out generation with an open cursor (`config/manager/PhasingOutIndexesDropper.java:42-44`), reached by dropping or swapping an index while a getMore cursor stays open. Not written (effort small).

#### config/manager/QuarantinedIndexInfos.java

1 of 4 branches missed (lines 26). Reachable, no scenario: only staged entries quarantined, read by `config/provider/community/CommunityMetadataUpdater.java:340`. Needs a hand-made journal with a quarantined staged entry; large setup, not written.

#### config/manager/StagedIndexes.java

1 of 2 branches missed (lines 22). Defensive or shadowed: callers stage only when no staged index exists for the id or after dropping it (`config/manager/IndexRecoveryStager.java:102-111,166`, `config/manager/DesiredConfigStateUpdater.java:309-335`).

#### config/provider/cli/CliOptionRegistry.java

1 of 8 branches missed (lines 129). Defensive or shadowed: picocli never produces an empty list; a list option that is given has at least one element, and the field stays null when it is absent (`config/provider/community/ReplicaSetConfig.java:28`, the same in RouterConfig).

#### config/provider/community/ScramConfig.java

1 of 4 branches missed (lines 118). Measurement limit: the default TLS for an srvHost source with no `tls` block is taken by `process.config.host-and-srv-exclusive`, which then fails validation and ends in Crash halt.

#### config/provider/community/SyncSourceConfig.java

1 of 2 branches missed (lines 82). Measurement limit: router validation, taken by `process.bootstrap.router-on-replica-set` and `index-management.topology.router-configured-on-replica-set`, which crash at the bootstrap topology check (`config/provider/community/OnPremMongotBootstrapper.java:784-792`).

#### config/provider/community/parser/PathField.java

1 of 2 branches missed (lines 13). Reachable, no scenario: a non-string path value (for example `storage.dataPath: 5`). Crash-only, so not written; a scenario would still not count it (Crash halt, `util/Crash.java:337-345`).

#### config/util/ViewValidator.java

1 of 47 branches missed (lines 54). Defensive or shadowed: the compiler-generated default arm of the switch; every SupportedStage value has an arm (`index/definition/ViewDefinition.java:44-47`).

### com.xgen.mongot.cursor

#### cursor/MongotCursorManagerImpl.java

7 of 22 branches missed (lines 317, 344-401).

- Unreachable in community (1, line 386): envoy metadata is always present. The interceptor substitutes the default instance when the header is absent (`server/grpc/SearchEnvoyMetadataInterceptor.java:38`, `server/grpc/ServerCallHandler.java:205`), and community runs only the gRPC server (`config/provider/community/OnPremMongotBootstrapper.java:1129`).
- Defensive or shadowed (1, line 344): compiler-generated resource handling at the end of the try-with-resources in killIndexCursors for a body that throws; killAll does not throw.
- Not reproducible from outside (1, line 366): a call after close, which needs a race with shutdown.
- Not reproducible from outside (1, line 401): an index in the catalog but not in the initialized catalog. SearchCommand and DeprecatedVectorSearchCommand reject that case first (`server/command/search/SearchCommand.java:668-676`, `server/command/search/DeprecatedVectorSearchCommand.java:147-150`), so it needs the index to change between the two lookups.
- Measurement limit (2, line 354): close() runs in mongot's shutdown hook (`util/Shutdown.java:20-30`), which races JaCoCo's hook. `cursors.getmore.restart-forgets-cursors` restarts mongot with an open cursor.
- Reachable, no scenario (1, line 317): the loop body of the long-lived cursor report, which runs every 300 s (`cursor/MongotCursorManagerImpl.java:69,122-126`). Needs mongot to stay up for more than 5 minutes after a query; not written because of the wait.

#### cursor/IndexCursorManagerImpl.java

5 of 18 branches missed (lines 194-201, 310-313).

- Not reproducible from outside (3, lines 194, 201): killCursor for an id this manager no longer holds while the global map still points to it, and the compiler-generated close of the lock guard on that early return. killCursor removes both entries (`cursor/MongotCursorManagerImpl.java:286-293`), so only two concurrent kills of one cursor get there.
- Not reproducible from outside (1, line 310): hasOpenCursors while a query holds the shared lock.
- Reachable, no scenario (1, line 313): a phasing-out generation that still has an open cursor, after a definition update swaps in the staged index (`config/manager/PhasingOutIndexesDropper.java:43`). Not written: it needs a staged swap while a cursor stays open, one of the large setups left out.

#### cursor/CursorFactory.java

4 of 20 branches missed (lines 94, 122).

- Not reproducible from outside (2, line 94): a vector query on an index that is not a vector index. DeprecatedVectorSearchCommand only hands VECTOR indexes to VectorSearchCommand (`server/command/search/DeprecatedVectorSearchCommand.java:154`), so this needs the index to change between that check and the cursor lookup.
- Defensive or shadowed (2, lines 94, 122): the InitializedMaterializedViewIndex side. The initialized index catalog is filled from the Lucene index factory (`lifecycle/IndexLifecycleManager.java:263-266,299`), while materialized view indexes live in MaterializedViewIndexGeneration for the writer (`index/autoembedding/MaterializedViewIndexGeneration.java:16-33`).

#### cursor/MongotCursor.java

4 of 12 branches missed (lines 74, 110-137, 158).

- Not reproducible from outside (3, lines 74, 137, 158): a cursor closed by another thread between lookup and use, or closed twice. Killed cursors are removed from the maps first (`cursor/MongotCursorManagerImpl.java:286-293`).
- Reachable, no scenario (1, line 110): explain output larger than 16 MiB (`cursor/CursorConfig.java:22`). Needs a very large explain, and the scenario format has no way to generate one.

#### cursor/batch/BatchCursorOptions.java

4 of 14 branches missed (lines 31-65). Defensive or shadowed: line 31 needs both docsRequested and batchSize, which CursorOptionsDefinition and the BatchOptionsDefinition parser group reject first (`server/command/search/definition/request/CursorOptionsDefinition.java:31-35`, `server/command/search/definition/request/BatchOptionsDefinition.java:38`). equals is only called through QueryCursorOptions.equals, which has already handled identity, with `QueryCursorOptions.empty()` as argument (`cursor/batch/QueryCursorOptions.java:32-34`, `server/command/search/VectorSearchCommand.java:359`), so the identity (62) and null or other class (65) sides never run.

#### cursor/batch/QueryCursorOptions.java

3 of 10 branches missed (lines 37-41). Defensive or shadowed: equals is only called from VectorSearchCommand with `QueryCursorOptions.empty()` (`server/command/search/VectorSearchCommand.java:359`), so the null or other class sides of line 37 never run, and a differing requireSequenceTokens at line 41 cannot occur because VectorSearchCommand rejects requireSequenceTokens before the comparison (`server/command/search/VectorSearchCommand.java:352-356`).

#### cursor/serialization/MongotIntermediateCursorBatch.java

3 of 6 branches missed (lines 126-131).

- Defensive or shadowed (2, lines 130, 131): mongot always tags the two cursors META and RESULTS (`server/command/search/SearchCommand.java:611-613,628-630`).
- Reachable, no scenario (1, line 126): a batch with no cursor, from an intermediate query with explain verbosity queryPlanner (`server/command/search/SearchCommand.java:608-633,707-719`). Small, not written.

#### cursor/CursorIdSupplier.java

1 of 2 branches missed (lines 46). Not reproducible from outside: wrap-around at the top of the id range. The range is 1 to Long.MAX_VALUE in community (`cursor/CursorConfig.java:29`, `config/provider/community/CursorConfigMapper.java:14-21`) and the start is random (`cursor/CursorIdSupplier.java:31-33`), so it needs about 2^63 cursors or a start a few ids below the top.

### com.xgen.mongot.index.lucene.query

#### index/lucene/query/sort/comparator/MongotNumericComparator.java

94 of 162 branches missed (lines 117, 218-234, 260, 274-362, 388, 416-435, 459-473, 495-541).

- Defensive or shadowed (17, lines 117, 532, 535, 539, 541): dead code. Lucene returns a DocValuesSkipper only for fields indexed with a doc-values skip index, and nothing in mongot sets one (no DocValuesSkipIndexType use in src/main/java), so `DVSkipperCompetitiveDISIBuilder` (:117 true, :511-552) is never built.
- Defensive or shadowed (4, lines 337, 342, 345): FieldInfo guards. The comparator is built only on V2 long fields with Long.BYTES (`index/lucene/query/sort/comparator/MqlLongComparator.java:48`), and Lucene returns non-null PointValues only for fields with one point dimension.
- Defensive or shadowed (1, line 218): queueFull false while no top value is set. Without paging Lucene reports the hit threshold only after the queue is full (`TopFieldCollector.java:79-84` in lucene-core 10.4).
- Not reproducible from outside (6, lines 274, 282): the queueFull and final sentinel conditions of encodeTop. encodeTop runs when a leaf comparator is created (:205-207), so queueFull is true there only when an earlier segment already filled the queue; that depends on segment layout.
- Not reproducible from outside (1, line 362): a second setScorer call on the same leaf, which Lucene's collectors do not make for these scorers.
- Reachable, no scenario (8, lines 274, 282): the singleSort and pruning-mode conditions of encodeTop (:274-275, :282-283), reached by a paged single-key int64 or date sort with pruning on. The query.sort-prune.* getMore steps reach only one combination.
- Reachable, no scenario (2, lines 218, 234): a top value set while the threshold is reached and the queue is not yet full, which happens on a searchAfter or getMore page whose earlier hits count toward the threshold. No paging scenario combines a sort with a count threshold.
- Reachable, no scenario (1, line 260): a descending sort whose bottom equals Long.MAX_VALUE with GREATER_THAN_OR_EQUAL_TO pruning. `query.sort-prune.int64-desc` holds one Long.MAX_VALUE document, which is the top, not the bottom.
- Reachable, no scenario (32, lines 223, 294-315, 388): isMissingValueCompetitive (:291-320) and its two callers. It runs only for a segment that holds documents without the sort field while pruning is active. The query.sort-prune.* fixtures contain one document without `l` and `d`, but in the measured run :223 and :388 only took the side where every document of the segment had a point, so the fixture does not produce that segment state.
- Reachable, no scenario (14, lines 416, 424, 428, 435, 459, 468, 473): the BKD visitor callbacks and cell relations (:415-463) and the selective branch of doCompetitiveIterator (:468-484). They run only when the competitive range cuts the estimated point count below one eighth of the scorer cost (:466-469). The prune fixtures hold 10 documents, which is too few; a fixture with dozens of documents of distinct values is needed.
- Reachable, no scenario (8, lines 229, 495, 496, 500): sampling after more than 256 competitive updates in one segment (:229-232, :494-508). That needs hundreds of documents with distinct values in reverse sort order, and the runner's document generator cannot produce distinct values.

#### index/lucene/query/custom/FullScanVectorSearchQuery.java

74 of 74 branches missed (lines 74-324). Unreachable in community: the query is built only when EXACT_VECTOR_SEARCH_BULK_SCORING is on (`index/lucene/query/VectorSearchQueryFactory.java:281-288`); its fallback is false and communityDefault does not seed it (`featureflag/dynamic/DynamicFeatureFlags.java:231`, `featureflag/dynamic/DynamicFeatureFlagRegistry.java:156-166`). The test-override image could enable it; no scenario does.

#### index/lucene/query/pushdown/MqlComparator.java

52 of 65 branches missed (lines 36-184).

- Defensive or shadowed (4, lines 146): compare(BsonNumber, BsonNumber) at :145-153 has no caller in the source.
- Reachable, no scenario (48, lines 36, 57, 83-138, 163-184): the comparator breaks equal vector scores by _id when MultiLuceneVectorIndexReader merges the partitions of a vector index (`index/lucene/MultiLuceneVectorIndexReader.java:184-187`, `index/VectorSearchResult.java:27-32`). `vector.partition.merge-mixed-id-types` reaches part of it, but the merge only compares the heads of the two partition lists, so a pair of types is compared only when they land in different partitions at the same position. The remaining arms (same-bracket numbers of different types, symbol, nested arrays, regex, DBPointer, code with scope, and document entries that differ by name or value) need _id sets chosen per partition, and regex, array and undefined values only occur nested in a document _id. Not written.

#### index/lucene/query/pushdown/MqlNumberUtils.java

33 of 35 branches missed (lines 10-53).

- Defensive or shadowed (3, lines 10, 44, 53): the `default -> throw new AssertionError()` arms (:16, :48, :60). MqlComparator only passes two numbers of the same bracket (`index/lucene/query/pushdown/MqlComparator.java:169-174`).
- Reachable, no scenario (30, lines 10, 21-31, 44, 53): comparisons of int, long, double and Decimal128 `_id` values, including NaN and -0, in the `_id` tie-break of a partitioned vector index merge (`index/lucene/MultiLuceneVectorIndexReader.java:184-187`, `index/VectorSearchResult.java:27-32`). `vector.partition.merge-mixed-id-types` holds `_id`s of all four number types, but the merge only compares the heads of the two partition lists, so which pairs meet depends on how the `_id`s hash to partitions; the measured run reached one arm at :10. Decimal128 -0 was left out because mongod treats it as a duplicate of the int 0 `_id`.

#### index/lucene/query/custom/DocAndScoreQuery.java

30 of 30 branches missed (lines 86-257). Unreachable in community: its only constructor call is in FullScanVectorSearchQuery.rewrite (`index/lucene/query/custom/FullScanVectorSearchQuery.java:130`), which exists only with EXACT_VECTOR_SEARCH_BULK_SCORING, off by default (`featureflag/dynamic/DynamicFeatureFlags.java:231`, `featureflag/dynamic/DynamicFeatureFlagRegistry.java:156-166`).

#### index/lucene/query/sort/mixed/MqlMixedIndexSorter.java

26 of 34 branches missed (lines 72-110, 153-191).

- Not reproducible from outside (2, line 72): the DocComparator returned by getDocComparator. `query.sort-index.multi-type-asc` and multi-type-desc build it (:63-65 are covered), but Lucene compares two documents with it only when a flushed segment holds at least two documents, and in the measured run no flush did; this depends on how mongot's commits split the documents into segments.
- Not reproducible from outside (24, lines 101-110, 153-191): SegmentCursor and getComparableProviders (:81-116, :149-196) run only when Lucene merges segments of the sorted index, which depends on the merge policy and flush timing.

#### index/lucene/query/pushdown/project/InclusiveBlobProject.java

24 of 24 branches missed (lines 44-146). Defensive or shadowed: dead code. Nothing constructs the class; `ProjectFactory.build` only creates StoredSourceStrategy or IdLookupFactory (`index/lucene/query/pushdown/project/ProjectFactory.java:26-33`).

#### index/lucene/query/pushdown/project/ExclusiveBlobProjection.java

22 of 22 branches missed (lines 29-141). Defensive or shadowed: dead code, for the same reason as InclusiveBlobProject (`index/lucene/query/pushdown/project/ProjectFactory.java:26-33`).

#### index/lucene/query/range/RangeQueryUtils.java

21 of 34 branches missed (lines 72-130, 155-164).

- Unreachable in community (12, lines 72, 77, 92, 96, 112, 128, 155): these run only for a fused closed range from the query optimizer (`index/lucene/query/RangeQueryFactory.java:70-90`). QUERY_OPTIMIZER and RANGE_BOUNDS_MERGE_OPTIMIZATION are off by default (`featureflag/dynamic/DynamicFeatureFlags.java:197-198`) and communityDefault does not enable them (`featureflag/dynamic/DynamicFeatureFlagRegistry.java:156-166`). The needs-hook scenarios `query.optimizer.search-range-merge` and search-range-merge-embedded reach the method with that override, but not with array data (:72, :155) or int and double points in one segment (:77, :92-128).
- Defensive or shadowed (2, line 87): getCoreCacheHelper returning null. The searcher's leaf readers are plain segment readers; the only mongot reader wrapper lives inside one query (`index/lucene/query/custom/NullnessAwareIndexSortRangeQuery.java:207`).
- Defensive or shadowed (2, line 130): the null check on PointValues. hasNoOverlappingDocIds only runs when both point fields are present in the segment (:77).
- Defensive or shadowed (4, line 164): the four throwing switch arms (:171-174). The optimizer only fuses numeric and date bounds (`index/query/optimizer/rules/RangeBoundsMergeOperatorRule.java:168-186`, `RangeBoundsMergeMqlSimpleClauseRule.java:86-87`).
- Not reproducible from outside (1, line 96): a lost putIfAbsent race, which needs two queries computing the same new segment at once.

#### index/lucene/query/BooleanRangeQueryFactory.java

20 of 26 branches missed (lines 32-111).

- Defensive or shadowed (2, lines 36, 40): boolean bounds are always one-sided, because the optimizer only fuses numbers and dates (`index/query/optimizer/rules/RangeBoundsMergeMqlSimpleClauseRule.java:86-87`). One side of every `and` call is therefore EITHER, so `other == this` at :36 is never true and `this == EITHER` at :40 is never false (`index/lucene/query/BooleanRangeQueryFactory.java:30-45,52-64`).
- Reachable, no scenario (18, lines 32, 36, 40, 82-86, 101-105, 111): a $vectorSearch filter with $gte, $lt or $lte on a boolean, or $gt: true (`index/query/operators/mql/OpenRangeBoundComparisonOperator.java:100-106`, `index/lucene/query/BooleanRangeQueryFactory.java:80-124`). `query.mql.boolean-and-uuid-open-ranges` sends only `$gt: false`; the other seven bound shapes were not added (small effort).

#### index/lucene/query/NestedAvgVectorRescorer.java

20 of 44 branches missed (lines 56-66, 86-121, 127-135, 146-169).

- Defensive or shadowed (6, lines 115, 121, 127, 130, 135, 156): every rescored document is a block-join parent with at least one matching child vector in the same segment, so these empty and missing cases do not occur (`index/lucene/query/NestedAvgVectorRescorer.java:110-160`).
- Defensive or shadowed (2, lines 168, 169): the loop exit at :168 and the false side of :169; the block join is always the first clause (`index/lucene/query/VectorSearchQueryFactory.java:332-334`).
- Not reproducible from outside (1, lines 86): hits in more than one segment, which depends on flush timing.
- Reachable, no scenario (11, lines 56, 61, 66, 97, 146, 164, 167, 168, 169): with nestedOptions scoreMode avg, a filter matching nothing (56), explain (61, 164, 167, since explain wraps the query in WrappedKnnQuery, `index/lucene/LuceneVectorIndexReader.java:169-178`), an int8 nested field (66), more parents than limit (97), a parent with an element lacking a vector (146), and parentFilter (167-169, `index/lucene/query/VectorSearchQueryFactory.java:332-335`). Not written: nested vector setups were outside the scope of the scoring scenarios (medium effort).

#### index/lucene/query/pushdown/MqlDouble.java

18 of 20 branches missed (lines 19-64). Reachable, no scenario: the long-against-double and NaN comparisons in the same partition _id tie-break as MqlComparator (`index/lucene/query/pushdown/MqlDouble.java:16-67`). `vector.partition.merge-mixed-id-types` holds a long above 2^53, NaN, -Infinity and 1e19, but only list heads are compared, so these pairs never meet; a data set arranged per partition was not written.

#### index/lucene/query/sort/mixed/CompositeLeafComparator.java

18 of 64 branches missed (lines 64, 140-192, 241).

- Defensive or shadowed (16, lines 64, 140, 141, 161, 162, 188, 189, 192): the same-bracket paths, which need two children with the same bracket priority. Of the eight comparators (`index/lucene/query/sort/mixed/MqlMixedSort.java:101-112`) only DOUBLE and INT64 share a bracket (`index/lucene/query/sort/mixed/SortUtil.java:67`), and a field may hold only one number definition (`index/definition/FieldDefinition.java:275-290`), so it has one V2 number column (`index/lucene/document/single/IndexableFieldFactory.java:845-851`).
- Defensive or shadowed (1, line 241): neither top nor bottom set while the threshold is reached. Without searchAfter the queue is full by then (`TopFieldCollector.java:79-84`, :335 in lucene-core 10.4), so setBottom has run.
- Reachable, no scenario (1, line 241): a top value set while the threshold is reached, that is a getMore or searchAfter page of a mixed sort with a count threshold. query.sort-mixed.getmore-* page without a threshold and `query.sort-mixed.threshold-and-missing` has a threshold without paging.

#### index/lucene/query/custom/ExactVectorSearchQuery.java

17 of 36 branches missed (lines 99-243).

- Defensive or shadowed (1, lines 99): a non-null ScorerSupplier never returns a null scorer, and the null supplier is handled at :90.
- Defensive or shadowed (3, lines 120, 125, 128): the no-match sides of explain; LuceneScoreDetailsManager explains only hit documents (`index/lucene/LuceneScoreDetailsManager.java:44-52`). The match sides are taken by `query.score-details.exact-vector-search`.
- Defensive or shadowed (4, lines 150, 153, 157): the only mongot caller of equals is the rewrite comparison in `index/lucene/query/custom/WrappedKnnQuery.java:33`, and rewrite returns either this or a new query with the same vector (:70-75).
- Defensive or shadowed (4, lines 202, 210, 227, 243): the float16 case is rejected at `index/lucene/query/VectorSearchQueryFactory.java:189-192`; the filter always includes a FieldExistsQuery on the vector field, so every scored document has a vector (`VectorSearchQueryFactory.java:290-301`).
- Not reproducible from outside (5, lines 158-160): the filter comparison in equals needs a filter rewrite that returns an equal but new query, and Lucene rewrites return this when nothing changes; otherwise only Lucene's query cache (segments of 10000+ documents) or a BooleanQuery hash collision calls equals.

#### index/lucene/query/highlights/HighlightResolver.java

17 of 28 branches missed (lines 146-253, 287, 314). Reachable, no scenario: highlight scenarios use only text and equals queries. Autocomplete, compound, phrase, regex, search, span, term and wildcard queries (:146), the same path in two compound clauses (:223-225), a wildcard highlight over fields the query does not search (:239, :253), an autocomplete-only highlight (:287), and a multi highlight whose base field is not stored (:314) are not sent (`index/lucene/query/highlights/HighlightResolver.java:146-317`). Not written (medium effort).

#### index/lucene/query/sort/LuceneSortFactory.java

17 of 120 branches missed (lines 82, 94-96, 130, 276, 394, 415, 440-460).

- Unreachable in community (1, line 82): supportsEmbeddedNumericAndDateV2 false needs an index feature version below 4, which community never creates (`index/definition/SearchIndexCapabilities.java:76-77`, `featureflag/FeatureFlags.java:293`).
- Defensive or shadowed (3, lines 94, 452, 459): supportsObjectIdAndBooleanDocValues always returns true (`index/definition/SearchIndexCapabilities.java:61-62`).
- Defensive or shadowed (2, lines 95, 96): an objectId or boolean field definition is a field definition, so indexesNulls at :90 already returned true for it (`index/query/SearchQueryTimeMappingChecks.java:222-223`) and the true sides at :95-96 never run.
- Defensive or shadowed (1, line 130): the empty indexSort side. needsNullnessField is only called after :265 checked that an index sort is present.
- Defensive or shadowed (1, line 394): the arm for the non-sortable types (:502-522), which FieldToSortableTypesMapping filters out (`index/lucene/searcher/FieldToSortableTypesMapping.java:21-33`).
- Reachable, no scenario (1, line 130): a `$meta` sort that aligns with the index sort, for example `sort: {d: {$meta: "searchScore"}}` alone on an index sorted by `d`. `query.sort-index.date-index-sort` sends the score sort with a second key, so the alignment check at :104 of IndexSortUtils rejects it first.
- Reachable, no scenario (1, line 276): a scoped sort key in a sort that aligns with the index sort. It needs an index sort on the scoped field's path; whether a definition can declare that path both as a document field and below embeddedDocuments was not checked.
- Reachable, no scenario (1, line 415): searchAfter on a double sort with a token of another type. query.sort-page.* cover token, date and int64 sorts only.
- Reachable, no scenario (1, line 440): searchAfter on a uuid sort with a token that is not binary. The step in `query.sort-types.uuid-search-after` that sends a number token was dropped: Java returned only `_id` 3 and 1 instead of 2, 3 and 1, and the cause is not explained.
- Reachable, no scenario (1, line 442): a binary token with a subtype other than 4. mongot never issues such a token for a uuid sort, and the runner cannot encode a ProtoSequenceToken by hand.
- Reachable, no scenario (4, lines 453, 460): searchAfter on objectId and boolean sorts. `query.sort-types.objectid-desc` and boolean-values send no searchAfter.

#### index/lucene/query/RangeQueryFactory.java

14 of 26 branches missed (lines 76-143).

- Defensive or shadowed (8, lines 105, 120): the Boolean, ObjectId, String and Uuid arms of lowerHalf and upperHalf; fusion only produces numeric and date bounds (`index/lucene/query/RangeQueryFactory.java:107-115,122-130`, `index/query/optimizer/rules/RangeBoundsMergeOperatorRule.java:168-186`, `RangeBoundsMergeMqlSimpleClauseRule.java:86-87`).
- Defensive or shadowed (1, lines 143): the checkState is shadowed by the parse checks that require a bound (`index/query/operators/RangeOperator.java:138`, `index/query/operators/mql/OpenRangeBoundComparisonOperator.java:89-90`).
- Unreachable in community (5, lines 76, 105, 120): the fallback from a fused closed range to two half-open ranges (:76 false and the numeric and date arms of both halves). Fused ranges exist only with QUERY_OPTIMIZER and RANGE_BOUNDS_MERGE_OPTIMIZATION, both off by default (`featureflag/dynamic/DynamicFeatureFlags.java:197-198`, `featureflag/dynamic/DynamicFeatureFlagRegistry.java:156-166`). The needs-hook `query.optimizer.search-range-merge` takes the fused path, but no scenario indexes array data, which the fallback needs (`index/lucene/query/range/RangeQueryUtils.java:72`).

#### index/lucene/query/custom/MongotKnnFloatQuery.java

14 of 18 branches missed (lines 80-139).

- Unreachable in community (1, lines 126): the KNN_FULL_SCAN_HEURISTIC side; the feature is DISABLED and not in FeatureFlags.communityDefaults (`featureflag/Feature.java:79`, `featureflag/FeatureFlags.java:288-308`).
- Not reproducible from outside (1, lines 80): `vectors.size() == 0` true needs a segment whose field exists but holds no live vectors, which depends on deletes and merge timing.
- Reachable, no scenario (12, lines 80, 88, 95, 123, 126, 139): acceptDocs is a BitSet only on the filtered path when the filter matches more than numCandidates documents (Lucene `AbstractKnnVectorQuery.java:215-219`), so shouldUseFullScan (:78-95), :123 and the flag-off side of :126 need a filtered approximate query over a large collection; :139 false needs a filter selective enough to hit visitedLimit. Not written: needs a generated collection of about 1000 documents, and the branch outcome is not visible in the reply (medium effort).

#### index/lucene/query/values/GaussianDecayValuesSource.java

14 of 14 branches missed (lines 103-110).

- Defensive or shadowed (1, line 103): `this == o`. HashMap checks identity before it calls equals, and every query builds its own values sources.
- Reachable, no scenario (7, lines 103, 107, 110): the all-equal path, reached when BooleanQuery puts two identical function-score clauses into its clause multiset (`compound: {must: [X, X]}`). No scenario sends duplicate clauses; small effort.
- Not reproducible from outside (6, lines 107, 110): the instanceof-false outcome and each field mismatch need two different queries with the same hash code.

#### index/lucene/query/VectorSearchQueryFactory.java

13 of 78 branches missed (lines 100, 134, 231-284, 342, 558-636).

- Unreachable in community (1, lines 284): EXACT_VECTOR_SEARCH_BULK_SCORING falls back to false and communityDefault does not seed it (`featureflag/dynamic/DynamicFeatureFlags.java:231`, `featureflag/dynamic/DynamicFeatureFlagRegistry.java:156-166`).
- Defensive or shadowed (3, lines 134, 231, 636): auto-embed fields are replaced by plain vector fields in the derived definition the Lucene index is built from, so :134 never sees a VectorAutoEmbedFieldSpecification (`embedding/utils/AutoEmbeddingIndexDefinitionUtils.java:153-160`, `index/autoembedding/AutoEmbeddingIndexGenerationFactory.java:434-442`); the float16 case at :231 is rejected at :189-192; vectorSearch cannot be nested and every caller passes a root context, so :636 is never true (`index/query/operators/VectorSearchOperator.java:36-38`, `index/lucene/query/LuceneSearchQueryFactoryDistributor.java:370,451`).
- Reachable, no scenario (9, lines 100, 281-283, 342, 558, 579): a text `query` in a $search vectorSearch operator on a non-auto-embed field (:100-105), exact search with nestedRoot (:281), with parentFilter (:282), or under a non-boost score (:283), parentFilter on a non-nested index (:342), and explain of approximate int8 or bit query vectors (:558-563, :579-584). Not written: nested, filter and quantization cases were outside the scope of the scoring scenarios, and the int8 and bit cases need BinData vector fixtures (medium effort).

#### index/lucene/query/sort/mixed/SortUtil.java

12 of 41 branches missed (lines 62-97, 146-161).

- Reachable, no scenario (8, lines 62, 91): the bracket arms for UNDEFINED, DOCUMENT, ARRAY, TIMESTAMP, REGULAR_EXPRESSION, JAVASCRIPT and DB_POINTER (:65, :69-70, :75-76, :78-81), and the throwing arm of compareWithinBracketUnsafe (:114-125). Doc values only produce the eight comparator types (`index/lucene/query/sort/mixed/MqlMixedSort.java:101-112`); these types arrive only in a searchAfter token decoded with the full ProtoConverter (`index/query/sort/SequenceToken.java:153-160`). mongot never issues such a token, and the runner cannot encode a ProtoSequenceToken by hand.
- Reachable, no scenario (1, line 97): the other outcome of the int64 type check of the right-hand value; `query.sort-mixed.int64-and-nan` reached one.
- Reachable, no scenario (1, line 146): two binary values of the same length and different subtypes. `vector.partition.merge-binary-ids` holds such `_id`s, but only the heads of the two partition lists are compared (`index/lucene/MultiLuceneVectorIndexReader.java:186`), and that pair did not meet in the measured run.
- Reachable, no scenario (2, lines 157, 161): the NaN combinations that `query.sort-mixed.int64-and-nan` did not produce (both values NaN, or NaN on the left).

#### index/lucene/query/LuceneSearchQueryFactoryDistributor.java

11 of 122 branches missed (lines 323, 408, 527, 607-608, 704-705, 772, 789).

- Defensive or shadowed (4, lines 323, 408): the three-argument overloads at :319-326 and :403-411 are @VisibleForTesting and have no production caller; LuceneSearchIndexReader calls the four-argument overloads (`index/lucene/LuceneSearchIndexReader.java:366-375,496-505`).
- Defensive or shadowed (1, lines 527): the flag-off side of the scoped sort check is shadowed by the parse-time check of the same flag (`index/query/SearchQuery.java:127`).
- Defensive or shadowed (2, lines 607-608): a child field with a sortable type other than its declared type or NULL. A field gets Lucene fields only for the types its definition declares, plus NULL (`index/lucene/document/single/LuceneSearchIndexFieldValueHandler.java:60,80,133-136,346-355`), so the validation never fails.
- Defensive or shadowed (1, lines 772): Lucene always gives TooComplexToDeterminizeException a message.
- Reachable, no scenario (2, lines 704-705): an `in` with one uuid value or one objectId value on one path, which is delegated to the equals factory (:701-709). Not written (small effort).
- Reachable, no scenario (1, lines 789): returnScope on an embeddedDocuments field with storedSource false, which fails the isAllExcluded check (:786-791, `index/definition/StoredSourceDefinition.java:110-112`). Not written (small effort).

#### index/lucene/query/util/SafeTermAutomatonQueryWrapper.java

11 of 13 branches missed (lines 46-90).

- Reachable, no scenario (4, lines 46, 73): the wrapper survives rewrite (:46 true) and maps the score mode (:73-77) when a multi-word synonym with alternatives of different lengths keeps the TermAutomatonQuery (Lucene sandbox `TermAutomatonQuery.java:494-571`). This is the deprecated synonyms path without matchCriteria (`index/lucene/query/TextQueryFactory.java:95-97`, :199-200), which no scenario uses; small effort.
- Defensive or shadowed (1, line 50): that rewrite returns this, MatchNoDocsQuery, TermQuery, PhraseQuery or MultiPhraseQuery, never a new TermAutomatonQuery.
- Defensive or shadowed (2, lines 87, 90): `this == o` and `o == null` in equals. Hash collections check identity first and never pass null.
- Reachable, no scenario (3, lines 87, 90): the equal outcomes of equals, reached with two identical surviving wrappers as FILTER or MUST_NOT clauses of one compound, which Lucene keeps in hash sets (Lucene `BooleanQuery.java:138-139`, :724-730). Depends on the scenario above.
- Not reproducible from outside (1, line 90): getClass mismatch, which needs a hash collision with another query type.

#### index/lucene/query/pushdown/project/PathTrie.java

10 of 10 branches missed (lines 32-101). Defensive or shadowed: dead code. Only the two unconstructed blob projections use it (`index/lucene/query/pushdown/project/InclusiveBlobProject.java:45`, `ExclusiveBlobProjection.java:28`).

#### index/lucene/query/values/LogValuesSource.java

10 of 12 branches missed (lines 60-77).

- Reachable, no scenario (2, line 60): toString for log and log1p, shown in the explain scoreFunction (`index/lucene/explain/information/creator/FunctionScoreQuerySpecCreator.java:13`). Only multiply is explained (07c-query-features.yaml); small effort.
- Defensive or shadowed (1, line 70): `this == o`, as in GaussianDecayValuesSource.
- Reachable, no scenario (3, lines 70, 73, 77): the all-equal path of equals with duplicate function-score clauses, as in GaussianDecayValuesSource.
- Not reproducible from outside (4, lines 73, 77): the mismatch outcomes need a hash collision.

#### index/lucene/query/values/PathValuesSource.java

10 of 10 branches missed (lines 64-72).

- Defensive or shadowed (2, lines 64, 67): `this == o`, and `o == null`, which hash collections never pass.
- Reachable, no scenario (5, lines 64, 67, 71, 72): the all-equal path with duplicate function-score clauses, as in GaussianDecayValuesSource.
- Not reproducible from outside (3, lines 67, 71, 72): the class and field mismatches need a hash collision.

#### index/lucene/query/sort/comparator/BlockJoinReducedSortedDocValues.java

9 of 28 branches missed (lines 49-66, 96).

- Defensive or shadowed (3, lines 54, 96): null child doc values or a null parent bitset. The child values come from `DocValues.getSortedSet`, which never returns null (`index/lucene/query/sort/MqlSortedSetSortField.java:149-151`), or from a null-checked reader (`index/lucene/query/sort/mixed/MixedFieldComparator.java:203-208`), and a segment always holds the root document of each block it holds.
- Reachable, no scenario (6, lines 49, 50, 58, 59, 66): a repeated read of the same parent once the queue is full (:49-50), a root without children that is the first document of a segment or follows another root (:58-59), and a root whose children all lie past the last matching child (:66). `query.sort-scoped.token` uses a small queue that never fills and roots that all have children.

#### index/lucene/query/InQueryFactory.java

8 of 22 branches missed (lines 85-274).

- Unreachable in community (3, lines 127, 134): useV2 needs NUMERIC_V2_SEMANTICS, which falls back to false and is not registered for community (`featureflag/dynamic/DynamicFeatureFlags.java:71`, `featureflag/dynamic/DynamicFeatureFlagRegistry.java:156-166`); the false side of supportsEmbeddedNumericAndDateV2 needs a feature version below 4 (`server/command/management/util/IndexMapper.java:64`, `index/definition/SearchIndexCapabilities.java:30,76-77`).
- Unreachable in community (2, lines 175, 189): Feature.INDEX_OR_DOC_VALUES_QUERY_FOR_IN_OPERATOR defaults to DISABLED and FeatureFlags.communityDefaults() does not enable it (`featureflag/Feature.java:53-54`, `featureflag/FeatureFlags.java:288-307`).
- Reachable, no scenario (3, lines 85, 249, 274): `in` with the value true (:85-86), and `in` on string or uuid fields with more than one path (:249-252, :274-280). Not written (small effort each).

#### index/lucene/query/TextQueryFactory.java

8 of 28 branches missed (lines 95, 162, 217-233, 263-325).

- Unreachable in community (1, lines 95): enableTextOperatorNewSynonymsSyntax is always false; the community mapper passes Optional.empty and the field defaults to false (`config/provider/community/LuceneConfigMapper.java:82-113`, `index/lucene/config/LuceneConfig.java:397-398`).
- Defensive or shadowed (2, lines 315): SynonymAnalyzer skips the synonym filter when the fst is null, so "fst must be non-null" is never thrown (`index/lucene/synonym/SynonymAnalyzer.java:46-48`).
- Defensive or shadowed (1, lines 325): the "unknown error processing synonyms" wrap, which no input reaches (see the COVERAGE.md entry for TextQueryFactory.java).
- Reachable, no scenario (4, lines 162, 217, 233, 263): fuzzy text that analyzes to no tokens (:162), synonyms with matchCriteria that analyze to no tokens (:217), and a multi-word synonym, which produces phrase and nested boolean clauses (:233-242, :263-279). Not written (small effort).

#### index/lucene/query/range/InclusiveRangeFactory.java

8 of 20 branches missed (lines 89-113). Reachable, no scenario: bounds outside the long range, for example `lte: -1e300`, `lt: NumberLong("-9223372036854775808")` (:89, :97) and the remaining combination of `gte`/`gt` above Long.MAX_VALUE (:105, :113). Only the NaN bound of `query.numeric.nan-range-bound-accepted` reaches the upper-limit checks; small effort.

#### index/lucene/query/weights/WrappedExplainWeight.java

8 of 30 branches missed (lines 78-103, 130-140).

- Defensive or shadowed (6, lines 78, 85, 103): the null-explanation path. Its comment names TermAutomatonWeight, which no longer returns null in Lucene 10.4 (sandbox `TermAutomatonQuery.java:446-455`), and mongot's EmptyWeight returns an explanation too (`index/lucene/query/weights/EmptyWeight.java:25`).
- Defensive or shadowed (1, line 130): a scorer score that differs from the explanation value. None of the weights of the queries mongot builds is known to produce such a difference.
- Defensive or shadowed (1, line 140): a non-match explanation in changeExplanationDescription. No subclass overrides noMatchRewrite (:150-152), so the method only receives match explanations.

#### index/lucene/query/MoreLikeThisQueryFactory.java

7 of 26 branches missed (lines 136, 163, 172-175). Reachable, no scenario: a `like` document with strings inside arrays, a subdocument, or a repeated path (`index/lucene/query/MoreLikeThisQueryFactory.java:136,161-177`). Not written (small effort).

#### index/lucene/query/custom/WrappedKnnQuery.java

7 of 14 branches missed (lines 41, 67-70).

- Reachable, no scenario (1, lines 41): the KnnByteVectorQuery check, taken by an approximate explain on an int8 or bit query vector. Not written: needs BinData vector fixtures (medium effort).
- Not reproducible from outside (6, lines 67, 70): equals. WrappedKnnQuery is the outermost explain query, so only Lucene's query cache or a BooleanQuery hash collision could compare it with another instance.

#### index/lucene/query/sort/IndexSortUtils.java

7 of 38 branches missed (lines 69, 75-101, 116, 150, 170).

- Defensive or shadowed (1, line 69): the type check never differs for one field name, because every MqlSortedNumericSortField subclass passes Type.LONG (`MqlLongSort.java:43`, `MqlDateSort.java:43`, `MqlDoubleSort.java:51`, `MqlNullnessSortField.java:53`).
- Defensive or shadowed (1, line 75): the comparator source is null for both SortedNumericSortField and SortedSetSortField.
- Defensive or shadowed (1, line 101): a null sort field name needs a `$meta` index sort, which IndexSortValidator rejects (`index/definition/IndexSortValidator.java:180`).
- Defensive or shadowed (1, line 150): LongField.newRangeQuery always returns an IndexSortSortedNumericDocValuesRangeQuery.
- Defensive or shadowed (1, line 170): an index sort with no fields is rejected (`index/query/sort/SortSpec.java:43-44`).
- Unreachable in community (1, line 170): a V2 range inside embeddedDocument on an index with an index sort. Both callers require NUMERIC_V2_SEMANTICS (`index/lucene/query/DateRangeQueryFactory.java:63-67`, `NumericRangeQueryFactory.java:129-134`), which is off by default (`featureflag/dynamic/DynamicFeatureFlags.java:71`) and not enabled by communityDefault (`featureflag/dynamic/DynamicFeatureFlagRegistry.java:156-166`). The needs-hook query.range-v2.* scenarios do not include an embedded range.
- Reachable, no scenario (1, line 116): the plain-path comparison of a multi-type (MqlMixedSort) index sort field against a query sort on another field. query.sort-index.multi-type-* only send the matching sort.

#### index/lucene/query/sort/comparator/MongotUpdateableDocIdSetIterator.java

7 of 8 branches missed (lines 53-80). Not reproducible from outside: intoBitSet, docIDRunEnd and the already-ahead case of advance (:53, :64-84) are called only by Lucene's bulk scorers on the competitive iterator, depending on the scorer Lucene picks per segment and on when the iterator is swapped.

#### index/lucene/query/sort/comparator/MqlLongComparator.java

7 of 46 branches missed (lines 145, 191-209). Reachable, no scenario: the bottom of a full queue being the document without the field (:145 true, :202 and :209 with `bottom == null`), and the comparing path with a bottom equal to the missing sentinel for each order and noData combination (:191-197). query.sort-prune.* use batchSize 2, so the bottom is never the missing document, and the comparing path ran only from postInitializeCompetitiveIterator (`index/lucene/query/sort/comparator/MongotNumericComparator.java:391`).

#### index/lucene/query/custom/NullnessAwareIndexSortRangeQuery.java

6 of 18 branches missed (lines 116, 124-159). Not reproducible from outside: :116 needs a segment where the delegate has no scorer and :124 needs Lucene's optimized cost to differ from the fallback estimate (the class documents these false negatives at `index/lucene/query/custom/NullnessAwareIndexSortRangeQuery.java:62-68`), both segment layout; :158-159 are equals, which only Lucene's query cache (segments of 10000+ documents) or a BooleanQuery hash collision calls with another instance.

#### index/lucene/query/pushdown/ArrayComparator.java

6 of 6 branches missed (lines 54-56). Defensive or shadowed: only LEXICOGRAPHIC has branches. It is used by MatchStage, whose build method has no caller outside its package (`index/lucene/query/pushdown/match/MatchStage.java:49`), and by MinMaxSelection, whose values are never arrays because MinMaxAccumulator.extremumOf returns one value per document (`index/query/aggregation/MinMaxSelection.java:35`, `index/query/aggregation/MinMaxAccumulator.java:121-137`).

#### index/lucene/query/util/MappingCompatibilityValidator.java

6 of 21 branches missed (lines 29-35, 47-80). Reachable, no scenario: the search-index side of each `hasFilter ? "filter" : ...` ternary (`index/query/SearchQueryTimeMappingChecks.java:227-229`), which is evaluated even when the check passes. It is reached by a `$search` vectorSearch operator whose MQL filter uses a date, number, boolean, objectId or uuid value, or `$exists`, on a search index (`index/lucene/query/LuceneSearchQueryFactoryDistributor.java:725`). No scenario sends one; small effort.

#### index/lucene/query/values/AddValuesSource.java

6 of 12 branches missed (lines 47-86).

- Defensive or shadowed (2, line 47): `arg.advanceExact` never returns false. Every argument is a constant, the score, a nested expression, or a PathValuesSource built with DoubleValues.withDefault (`index/lucene/query/values/PathValuesSource.java:37`), so allTrue also stays true.
- Defensive or shadowed (1, line 83): `this == o`, as in GaussianDecayValuesSource.
- Reachable, no scenario (2, lines 83, 86): the all-equal path with duplicate function-score clauses, as in GaussianDecayValuesSource.
- Not reproducible from outside (1, line 86): the instanceof-false outcome needs a hash collision.

#### index/lucene/query/values/MultiplyValuesSource.java

6 of 12 branches missed (lines 47-87).

- Defensive or shadowed (2, line 47): `arg.advanceExact` never returns false, as in AddValuesSource.
- Defensive or shadowed (1, line 84): `this == o`, as in GaussianDecayValuesSource.
- Reachable, no scenario (2, lines 84, 87): the all-equal path with duplicate function-score clauses, as in GaussianDecayValuesSource.
- Not reproducible from outside (1, line 87): the instanceof-false outcome needs a hash collision.

#### index/lucene/query/LuceneQueryScorer.java

5 of 29 branches missed (lines 75, 93). Defensive or shadowed: the DismaxScore and EmbeddedScore arms of both switches and the compiler-generated default of the sealed switch at :75. Only compound parses a dismax score and only embeddedDocument an embedded score (`index/query/scores/Score.java:78,87`), and neither is scored through these switches.

#### index/lucene/query/ScoreDetailsWrappedQuery.java

5 of 14 branches missed (lines 38, 91-94).

- Reachable, no scenario (1, lines 38): the WrappedToChildBlockJoinQuery arm, reached with scoreDetails on a hasRoot operator inside embeddedDocument with returnScope. It was left out because the query syntax that reaches it was not confirmed from the source.
- Not reproducible from outside (4, lines 91, 94): equals. mongot calls it only through Objects.equals in rewrite, which checks identity first (`index/lucene/query/ScoreDetailsWrappedQuery.java:83`). Lucene calls it from LRUQueryCache, which caches only on segments of at least 10000 documents after repeated use, and from BooleanQuery clause sets, where unequal outcomes need a hash collision (Lucene `LRUQueryCache.java:176`, `BooleanQuery.java:138-139`).

#### index/lucene/query/context/SearchQueryFactoryContext.java

5 of 14 branches missed (lines 200-227). Defensive or shadowed: :200 runs after the query-time mapping checks that already reject a path not indexed as a vector (see the COVERAGE.md entry for VectorQueryFactoryContext.java); :213 and :226 are shadowed by validateVectorField, which runs first (`index/lucene/query/VectorSearchQueryFactory.java:127-129`); :227 true is shadowed because search-index auto-embed fields become vector fields in the derived definition (`embedding/utils/AutoEmbeddingIndexDefinitionUtils.java:225-239`).

#### index/lucene/query/sort/MqlSortedNumericSortField.java

5 of 14 branches missed (lines 59-65, 75-78).

- Defensive or shadowed (1, line 59): indexSorted false. Query sort fields get `indexSorted = indexSort.isPresent()` (`index/lucene/query/sort/LuceneSortFactory.java:196`, :213), index sort and nullness fields are built with true (`index/lucene/sort/LuceneIndexSortFactory.java:61-68`, `MqlNullnessSortField.java:56`), and equals is only called when an index sort exists (`index/lucene/query/sort/LuceneSortFactory.java:224-228`, `index/lucene/LuceneSearchIndexReader.java:1679-1681`).
- Defensive or shadowed (1, line 62): `this == obj`. Query and index sort fields are separate objects (`index/lucene/query/sort/LuceneSortFactory.java:198-220`).
- Defensive or shadowed (2, lines 75, 78): the selector is derived from the order (`index/query/sort/SortOptions.java:106`) and reverse is compared first (`IndexSortUtils.java:72`), and the numeric type is always Type.LONG.
- Reachable, no scenario (1, line 65): a numeric or date query sort compared with a token index sort field, for example `sort: {d: 1}` on an index sorted by a token. `query.sort-index.token-index-sort` sends only the matching and reversed token sorts.

#### index/lucene/query/sort/common/ExplainSortField.java

5 of 8 branches missed (lines 82-98). Defensive or shadowed: ExplainSortField is only compared with index sort fields (`IndexSortUtils.java:54` and Lucene's early-termination prefix check), which `index/lucene/sort/LuceneIndexSortFactory.java:40-44` builds without the explain wrapper, added only at `index/lucene/query/sort/LuceneSortFactory.java:216-219`. So the argument is never the same object (:82), always a SortField (:92) and never another ExplainSortField (:86, :98).

#### index/lucene/query/sort/comparator/BlockJoinReducedNumericDocValues.java

5 of 24 branches missed (lines 69-82).

- Defensive or shadowed (2, line 69): null child doc values or a null parent bitset. The child values come from `DocValues.getNumeric` (`index/lucene/query/sort/comparator/MongotNumericComparator.java:139`) or a null-checked reader (`index/lucene/query/sort/mixed/MixedFieldComparator.java:203-208`), and every segment holds the root document of each block in it.
- Reachable, no scenario (3, lines 74, 75, 82): a root without children that is document 0 or follows another root (:74-75), and the loop ending at NO_MORE_DOCS (:82). The query.sort-scoped.* fixtures give every root at least one child.

#### index/lucene/query/sort/mixed/MqlMixedSort.java

5 of 8 branches missed (lines 68-92).

- Defensive or shadowed (1, line 68): getIndexSorter on a scoped sort. An index sort cannot carry an embeddedDocument scope (`index/definition/IndexSortValidator.java:49`, :181).
- Defensive or shadowed (3, line 92): the instanceof-true outcomes of ScopedComparatorSource.equals. Lucene calls it from SortField.equals only once field, type and reverse match (`SortField.java:489-492`), in IndexSortUtils.usesIndexSort, where the other side is always an index sort field and never scoped.
- Reachable, no scenario (1, line 92): the instanceof-false outcome, which needs an index sort on the same path as a scoped sort. Whether a definition can declare one path both as a document field and as embeddedDocuments was not checked.

#### index/lucene/query/CompoundQueryFactory.java

4 of 46 branches missed (lines 80, 92, 129, 172).

- Unreachable in community (1, lines 80): DISABLE_BULK_SCORER_QUERY_FOR_COMPOUND_REQ_EXCL falls back to true and community does not register it, so the early return never runs (`featureflag/dynamic/DynamicFeatureFlags.java:97-98`, `featureflag/dynamic/DynamicFeatureFlagRegistry.java:156-166`).
- Defensive or shadowed (1, lines 92): the compiler-generated default of the switch over BooleanClause.Occur; all four values have a case.
- Reachable, no scenario (2, lines 129, 172): a compound with only mustNot on an index with embeddedDocuments (:129-138), and dismax with a single should clause (:172-177). Neither was written (small effort each).

#### index/lucene/query/NumericNearQueryFactory.java

4 of 14 branches missed (lines 56, 85-167). Reachable, no scenario: every near scenario uses an integer origin and a pivot below Long.MAX_VALUE, so the double origin arms and the magnitude checks are not taken (`index/lucene/query/NumericNearQueryFactory.java:56,76-91,160-170`). Not written (small effort).

#### index/lucene/query/SearchQueryFactory.java

4 of 11 branches missed (lines 174-289). Reachable, no scenario: the legacy `search` operator with phrase prefix, with a query that analyzes to no tokens (:174), a last term that sorts after every indexed term (:195, :289), or a path with no indexed terms (:230) (`index/lucene/query/SearchQueryFactory.java:174-230,289`). Not written (small effort).

#### index/lucene/query/sort/MqlSortedSetSortField.java

4 of 22 branches missed (lines 104-110, 120).

- Defensive or shadowed (1, line 104): indexSorted false, as in MqlSortedNumericSortField.
- Defensive or shadowed (1, line 107): `this == obj`, as in MqlSortedNumericSortField.
- Defensive or shadowed (1, line 120): a selector mismatch cannot happen once reverse is equal (`index/query/sort/SortOptions.java:106`, `IndexSortUtils.java:72`).
- Reachable, no scenario (1, line 110): a token query sort compared with a numeric index sort field, for example `sort: {t: 1}` on an index sorted by a date. `query.sort-index.date-index-sort` sends no token sort.

#### index/lucene/query/util/DisableBulkScorerQuery.java

4 of 8 branches missed (lines 101).

- Reachable, no scenario (2, line 101): the equal outcome, reached with two identical `compound: {must, mustNot}` operators as FILTER or MUST_NOT clauses of one compound, which Lucene keeps in hash sets (Lucene `BooleanQuery.java:138-139`, :724-730). No scenario sends duplicate clauses.
- Not reproducible from outside (2, line 101): the class and inner query mismatches need a hash collision.

#### index/lucene/query/GeoQueryFactory.java

3 of 14 branches missed (lines 81-93). Defensive or shadowed: Box.fromBson already rejects the same corner orderings on the raw coordinates and LuceneGeoTranslator does not change them (`index/query/shapes/Box.java:30-38`, `index/lucene/query/GeoQueryFactory.java:78-87`), so the failing sides of :81 and :84 never run; GeoWithinOperator accepts only Polygon and MultiPolygon, so the default arm of :93 never runs (`index/query/operators/GeoWithinOperator.java:44`).

#### index/lucene/query/custom/WrappedQuery.java

3 of 10 branches missed (lines 79-82). Not reproducible from outside: equals; mongot calls it only through Objects.equals in rewrite, which checks identity first (`index/lucene/query/custom/WrappedQuery.java:65`), and Lucene calls it only from LRUQueryCache (segments of 10000+ documents) or from BooleanQuery clause sets on a hash collision (Lucene `LRUQueryCache.java:176`, `BooleanQuery.java:138-139`).

#### index/lucene/query/AutocompleteQueryFactory.java

2 of 24 branches missed (lines 142). Defensive or shadowed: both sides of the message check at :142. Lucene's Analyzer.normalize always throws its IllegalStateException with a message, and the autocomplete normalization chain has only one-token filters, so a "got 2+" message cannot occur (`index/lucene/query/AutocompleteQueryFactory.java:134-142`).

#### index/lucene/query/EmbeddedDocumentQueryFactory.java

2 of 16 branches missed (lines 80, 88).

- Unreachable in community (1, lines 80): DISABLE_BULK_SCORER_QUERY_FOR_EMBEDDED_DOCUMENT_CHILD falls back to true and community does not register it (`featureflag/dynamic/DynamicFeatureFlags.java:77-78`, `featureflag/dynamic/DynamicFeatureFlagRegistry.java:156-166`).
- Defensive or shadowed (1, lines 88): an embedded root equal to the operator path never reaches the factory, because the parser rejects an embeddedDocument path that is not a strict child of the current root (`index/query/operators/OperatorEmbeddedRootValidator.java:142-146`, `util/FieldPath.java:131-135`).

#### index/lucene/query/NumericRangeQueryFactory.java

2 of 10 branches missed (lines 92-133). Unreachable in community: the remaining sides are supportsEmbeddedNumericAndDateV2 false, which needs an index feature version below 4; community creates every index at version 4 (`server/command/management/util/IndexMapper.java:64,87`, `index/definition/SearchIndexCapabilities.java:76-77`). The flag sides are taken by the needs-hook `query.range-v2.*` scenarios.

#### index/lucene/query/QueryStringParser.java

2 of 6 branches missed (lines 93). Reachable, no scenario: scenarios use only `*:*` and trailing-star prefixes, which go through getPrefixQuery; an inner wildcard such as `g?dfather`, or `*` as the field with another term, reaches getWildcardQuery (`index/lucene/query/QueryStringParser.java:93-99`). Not written (small effort).

#### index/lucene/query/TermQueryFactory.java

2 of 9 branches missed (lines 49, 71).

- Defensive or shadowed (1, lines 71): the TermOperator arm; plain term is handled at :66-67 and span routes only non-TERM types here (`index/lucene/query/SpanQueryFactory.java:88-89`).
- Reachable, no scenario (1, lines 49): a term regex that Lucene rejects for a reason other than backslash misuse, which is rethrown as is (`index/lucene/query/TermQueryFactory.java:49-58`). Not written (small effort).

#### index/lucene/query/context/VectorQueryFactoryContext.java

2 of 6 branches missed (lines 110-116). Defensive or shadowed: autoEmbed fields become vector fields in the derived definition, so the auto-embed specification checks at :110 and :116 are never true (`embedding/utils/AutoEmbeddingIndexDefinitionUtils.java:153-160`).

#### index/lucene/query/custom/MongotKnnByteQuery.java

2 of 4 branches missed (lines 51-65). Reachable, no scenario: an approximate int8 or bit query with a filter (:51), and one whose filter is selective enough for HNSW to hit visitedLimit (:65). Not written: needs BinData int8 vector fixtures and a generated data set (medium effort).

#### index/lucene/query/sort/mixed/MixedOrdinalLeafComparator.java

2 of 11 branches missed (lines 64).

- Defensive or shadowed (1, line 64): the default arm (:69-70). Only STRING and SYMBOL, BINARY and OBJECT_ID map to the ordinal brackets 60, 90 and 100 (`index/lucene/query/sort/mixed/SortUtil.java:68`, :71, :72), and callers check the bracket first.
- Reachable, no scenario (1, line 64): the SYMBOL arm, which needs a searchAfter token holding a symbol. mongot never issues one, and the runner cannot encode a ProtoSequenceToken by hand.

#### index/lucene/query/util/BooleanComposer.java

2 of 8 branches missed (lines 105). Defensive or shadowed: collector(Occur) is only called with SHOULD (:122) or with the TextQueryFactory match criteria occur, which is SHOULD or MUST (`index/lucene/query/TextQueryFactory.java:37-39`, :190), so the FILTER and MUST_NOT arms never run.

#### index/lucene/query/DateRangeQueryFactory.java

1 of 4 branches missed (lines 66). Unreachable in community: the false side of supportsEmbeddedNumericAndDateV2 needs an index feature version below 4, and community creates every index at version 4 (`server/command/management/util/IndexMapper.java:64`, `index/definition/SearchIndexCapabilities.java:76-77`). The flag side is taken by the needs-hook `query.range-v2.*` scenarios.

#### index/lucene/query/ExistsQueryFactory.java

1 of 8 branches missed (lines 50). Unreachable in community: search indexes always support exists (`index/definition/SearchIndexCapabilities.java:66-68`), and vector indexes need feature version 4 (`index/definition/VectorIndexCapabilities.java:49-50`), which community always uses (`server/command/management/util/IndexMapper.java:87`, `index/definition/VectorIndexCapabilities.java:26`).

#### index/lucene/query/HasAncestorQueryFactory.java

1 of 2 branches missed (lines 68). Defensive or shadowed: the parser requires an embedded root for hasAncestor, so the case without one never reaches the factory (`index/query/operators/OperatorEmbeddedRootValidator.java:159`).

#### index/lucene/query/HasRootQueryFactory.java

1 of 2 branches missed (lines 74). Defensive or shadowed: the parser requires an embedded root for hasRoot (`index/query/operators/OperatorEmbeddedRootValidator.java:261`).

#### index/lucene/query/KnnQueryFactory.java

1 of 6 branches missed (lines 79). Defensive or shadowed: validateKnnSimilarityIsCalculable runs first for every path and reads the same knnVector definition, so the similarity is never empty here (`index/lucene/query/KnnQueryFactory.java:44-48`, `index/query/SearchQueryTimeMappingChecks.java:68-75`).

#### index/lucene/query/NearQueryFactory.java

1 of 4 branches missed (lines 28). Defensive or shadowed: the compiler-generated default of the switch over origin types; NearOperator accepts only date, geo and numeric origins (`index/query/operators/NearOperator.java:34-42`).

#### index/lucene/query/ObjectIdRangeQueryFactory.java

1 of 2 branches missed (lines 39). Unreachable in community: supportsObjectIdAndBooleanDocValues is always true for search indexes and for vector indexes at feature version 4, which community always uses (`index/definition/SearchIndexCapabilities.java:61-63`, `index/definition/VectorIndexCapabilities.java:44-46`, `server/command/management/util/IndexMapper.java:87`).

#### index/lucene/query/PhraseQueryFactory.java

1 of 6 branches missed (lines 78). Reachable, no scenario: a phrase with synonyms whose query analyzes to no tokens returns Optional.empty() (`index/lucene/query/PhraseQueryFactory.java:78,98`). Not written (small effort).

#### index/lucene/query/SpanQueryFactory.java

1 of 12 branches missed (lines 103). Reachable, no scenario: span term with more than one path or query builds a SpanOrQuery (`index/lucene/query/SpanQueryFactory.java:103-107`). Not written (small effort).

#### index/lucene/query/VectorSearchFilterQueryFactory.java

1 of 35 branches missed (lines 139). Reachable, no scenario: an empty `filter: {}` on an index with nestedRoot uses the embedded parent filter (`index/lucene/query/VectorSearchFilterQueryFactory.java:139-142`). Not written: nested vector setups were outside the scope of the scoring scenarios (small effort).

#### index/lucene/query/pushdown/project/StoredSourceStrategy.java

1 of 2 branches missed (lines 33). Defensive or shadowed: every root document gets a stored source field unless storedSource excludes everything (`index/ingestion/stored/StoredDocumentBuilder.java:27-32`, `index/lucene/document/single/RootDocumentBuilder.java:91-93`), and returnStoredSource on such an index is rejected first (`index/lucene/LuceneSearchIndexReader.java:293-299`, `server/command/search/VectorSearchCommand.java:230-232`).

#### index/lucene/query/range/RangeBoundToDoubleTransformer.java

1 of 18 branches missed (lines 87). Reachable, no scenario: an exclusive lower double bound such as `gt: 2.5` in a query that passes validation. The `gt` doubles in 06c-operators-typed.yaml all fail validation; small effort.

#### index/lucene/query/range/RangeBoundToLongTransformer.java

1 of 18 branches missed (lines 89). Reachable, no scenario: the same `gt` double range as RangeBoundToDoubleTransformer.

#### index/lucene/query/sort/MqlNullnessSortField.java

1 of 2 branches missed (lines 70). Defensive or shadowed: createNullnessSortField is only called for fields where needsNullnessField already required UserFieldSortOptions (`index/lucene/query/sort/LuceneSortFactory.java:130`, :204-205), or from the index sort factory with the user's options (`index/lucene/sort/LuceneIndexSortFactory.java:82-86`), whose `$meta` sorts IndexSortValidator rejects.

#### index/lucene/query/sort/comparator/InstrumentedChildBitSetProducer.java

1 of 6 branches missed (lines 60). Defensive or shadowed: the searcher's leaves are SegmentReaders, which always have a core cache helper.

#### index/lucene/query/sort/comparator/ScopeFilters.java

1 of 2 branches missed (lines 29). Defensive or shadowed: every scoped engine passes enablePruning false (`EmbeddedScopedLongSort.java:32`, `EmbeddedScopedDateSort.java:31`, `EmbeddedScopedDoubleSort.java:33`, `MqlSortedSetSortField.java:251`), so requirePruningDisabled always receives Pruning.NONE.

#### index/lucene/query/sort/mixed/MixedBooleanLeafComparator.java

1 of 10 branches missed (lines 39). Reachable, no scenario: a boolean top value of the other truth value. query.sort-mixed.getmore-* end a batch on one boolean value only.

#### index/lucene/query/sort/mixed/MixedFieldComparator.java

1 of 25 branches missed (lines 95). Defensive or shadowed: the throwing default arm (:134). createMixedFieldComparators passes only the eight TypeFields that have their own arms (`index/lucene/query/sort/mixed/MqlMixedSort.java:101-112`).

#### index/lucene/query/util/LucenePath.java

1 of 9 branches missed (lines 77). Reachable, no scenario: a wildcard path query on an index with a stringFacet field, whose `$facets` drill-down field (`index/lucene/document/single/IndexableFieldFactory.java:681-685`) the filter drops. No scenario combines the two; small effort.

#### index/lucene/query/util/SafeQueryBuilder.java

1 of 5 branches missed (lines 53). Reachable, no scenario: the DisjunctionMaxQuery arm (:59-61), reached by a synonym query whose multi-word synonym clause TextQueryFactory rewrites to dismax (`index/lucene/query/TextQueryFactory.java:209-215`, :255-283) with `matchCriteria`. No scenario sends it; small effort.

#### index/lucene/query/util/SynonymQueryUtil.java

1 of 4 branches missed (lines 38). Defensive or shadowed: Lucene QueryBuilder.createBooleanQuery never returns a top-level PhraseQuery here; it returns TermQuery, SynonymQuery or BooleanQuery (Lucene `QueryBuilder.java:504-563`), and the dismax rewrite keeps the outer BooleanQuery.

#### index/lucene/query/util/WrappedToChildBlockJoinQuery.java

1 of 2 branches missed (lines 37). Reachable, no scenario: a hasAncestor or hasRoot operator whose inner query rewrites to a different object, for example wildcard or regex, so withWrappedParentQuery runs (:40). No scenario sends it; small effort.

### com.xgen.mongot.index.query

#### index/query/collectors/DrillSidewaysInfoBuilder.java

152 of 252 branches missed (lines 224-228, 368-637, 682, 765, 786-800, 802, 826-845, 913, 919-981, 998).

- Defensive or shadowed (95, lines 228, 438, 570, 574, 583, 637, 786, 845, 919, 958-974): the traverseOperator switch (:228) only sees operators nested in a facet compound or embeddedDocument, so its allDocuments arm (not a parseable operator name), and its knnBeta and vectorSearch arms (both reject nesting, `index/query/operators/KnnBetaOperator.java:64`, `index/query/operators/VectorSearchOperator.java:36`) never run (3). propagateFacetOperatorsEmbedded (:438) only loops when the nested operatorsByFacet is non-empty, which needs a compound, embeddedDocument, range, equals or in inner operator, so its 18 other arms never run. operatorsByFacet only holds range, equals, in or embeddedDocument wrappers (:457-462, :472-478, :627-632, :777), so mapOperatorsForEmbeddedDoc (:570) never takes its compound arm or 18 other arms (19), and with them the clause switch (:574, 4) and the stream filter (:583, 2). extractFacetNameFromOperator's default (:643) is only reached from the range, equals and in arms at :483-488 (1). getLeafOperatorPaths (:845) is only called from handleLeafOperator, which receives range, equals and in (:235-237), so its 20 throwing arms never run. getDoesNotAffect (:919) only sees those operator types plus the scopedCompound built at :444-454, so 18 arms never run. That scopedCompound only has a filter clause (:445-454), so getCompoundDoesNotAffect never takes the present side of must, should and mustNot (:958, :968, :973) or their loops (:959, :969, :974) (9). The enum switch at :786 has a compiler-generated default that no enum value reaches (1).
- Reachable, no scenario (44, lines 368-471, 570, 626, 637, 826-830, 919, 958-981): drill-sideways propagation through embeddedDocument. The steps of `query.facet.dsw-shape.embedded` put doesNotAffect on items.sku and items.parts.x but name facet c on customer, so the leaf maps to no facet (pathToFacetNames, :160-170) and nestedState.operatorsByFacet stays empty. A facet on the embedded path would reach the generic exit and clause-type checks at :368, :376, :378, :390, the propagation loop and its five reachable arms (:434, :438), the wrappers at :447, :469, :471, the range, equals, in and embeddedDocument arms of :570, processLeafOperatorForEmbeddedDoc (:626) and the three typed arms of :637, the nested-embedding check at :826-830, the compound and embeddedDocument arms of :919, and the filter-only paths of getCompoundDoesNotAffect (:958, :963, :964, :968, :973, :981).
- Reachable, no scenario (5, line 228): the geoShape, geoWithin, moreLikeThis, search and term arms inside a facet compound. `query.facet.dsw-shape.leaf-operator-types` has no step for them because the items fixture has no geo mappings and the hit sets of the deprecated operators were not derived (07e notes, Skipped).
- Reachable, no scenario (8, lines 224, 682, 765, 799-802, 913, 998): the early GENERIC return at :224 needs a sibling clause after the operator that made the query generic; the generic steps put that operator last or alone. :682 and :765 need `doesNotAffect: []` on a compound; the empty-list step puts it on equals (07e-query-coverage.yaml:204). :799-802 need a prefilter made only of should or mustNot clauses. :913 needs one operator whose doesNotAffect lists two facet names, and :998 two operators mapped to the same facet name (the prefilter step maps g and g2 to one operator each).

#### index/query/collectors/GenericDrillSidewaysFacetOperatorBuilder.java

53 of 88 branches missed (lines 56, 112-146, 211-212, 278).

- Defensive or shadowed (6, lines 56, 136): the allDocuments arm (not a parseable operator name) and the knnBeta and vectorSearch arms (both reject nesting, `index/query/operators/KnnBetaOperator.java:64`, `index/query/operators/VectorSearchOperator.java:36`) of buildGenericQueryOperatorMap (:56) and filterOperatorByDoesNotAffect (:136). Both switches only see operators nested in a compound or embeddedDocument; a generic root is always compound, embeddedDocument, equals, in or range (`index/query/collectors/FacetCollector.java:80-84`).
- Reachable, no scenario (47, lines 56, 112-146, 211-212, 278): the builder runs at parse time for a generic query (`index/query/collectors/DrillSidewaysInfoBuilder.java:203-205`). `query.facet.dsw-shape.generic-shapes` and .generic-with-flag only send compounds of equals, so 14 leaf arms of :56, handleEmbeddedOperator (:112, :118), 20 arms of :136 and the in and range cases (:138-146), clause combinations without a filter clause (:211-212), and a generic range with doesNotAffect (:278) are not reached. The embedded steps of `query.facet.dsw-shape.embedded` do not become generic (see DrillSidewaysInfoBuilder.java), so no generic embeddedDocument is sent.

#### index/query/aggregation/ShardMergePipelineBuilder.java

28 of 92 branches missed (lines 304, 368-376, 411-416, 441-450, 500-593, 651-692, 780-805).

- Defensive or shadowed (1, line 304): the failing side of `checkArg(bucketLimit > 0)`. numBuckets is parsed within [1..1000] (`index/query/collectors/FacetDefinition.java:87-92`).
- Reachable, no scenario (27, lines 368, 374, 376, 411, 414, 416, 441, 450, 500, 536, 562, 593, 651, 664, 692, 780, 785, 801, 805): pipeline shapes that `planShardedSearch` builds for facet trees that `query.agg.plan.metrics-and-nesting` does not send. That scenario covers a flat string facet and a two-level string > number facet with `default`, with and without sort. Not sent: a boundary facet at the top level (368, 651), a boundary facet without `default` (536, 562, 692), a level without metrics or a nested level without terms limit (374, 376, 411-416, 441, 450, 593), and three-level nesting with its flat key expressions (500, 664, 780-805). The builder is reached only from `server/command/search/ShardedSearchPlanner.java:164`.

#### index/query/aggregation/BucketLongStore.java

27 of 40 branches missed (lines 103-162, 169-185, 198-200, 223-238).

- Reachable, no scenario (21, lines 103, 108, 134, 147, 162, 169, 181, 185, 198, 200, 223, 233, 238): the dense representation, which the store switches to only at 65,536 entries and 25% occupancy (`index/query/aggregation/BucketLongStore.java:29`, `:198`). A grouping over 65,536 distinct terms reaches it. There is no scenario because the runner's document generator cannot produce that many distinct values.
- Defensive or shadowed (6, lines 114, 123, 153): `has`, `put` and `size` have no production caller. The accumulators only use `add`, `get`, `forEach` and `addAll` (`index/query/aggregation/BucketsAccumulator.java:40-67`, `index/query/aggregation/CountAccumulator.java:33-60`, `index/query/aggregation/AvgAccumulator.java:46-76`).

#### index/query/operators/Operator.java

24 of 28 branches missed (lines 241). Defensive or shadowed: dead code. Operator.toBson is only reached through OperatorQuery.queryToBson (`index/query/OperatorQuery.java:47`) from SearchQuery.toBson (`index/query/SearchQuery.java:287`), and nothing in src/main encodes a parsed SearchQuery; SearchCommandDefinition.toBson writes the raw query document (`server/command/search/definition/request/SearchCommandDefinition.java:100`).

#### index/query/aggregation/BucketDoubleStore.java

23 of 32 branches missed (lines 89-133, 148-150, 173-188).

- Reachable, no scenario (17, lines 89, 94, 100, 107, 133, 148, 150, 173, 183, 188): the dense representation, entered at 65,536 entries and 25% occupancy (`index/query/aggregation/BucketDoubleStore.java:148`). The runner's document generator cannot produce 65,536 distinct grouping values.
- Not reproducible from outside (4, lines 126-127): `forEach`, called only by `addAll` when slices are merged (`index/query/aggregation/SumAccumulator.java:60`, `index/query/aggregation/AvgAccumulator.java:66`). A slice merge needs one reader searched in more than one Lucene slice (`index/lucene/AccumulatorCollectorManager.java:71-74`), which needs 6 or more segments, and Lucene's background merges make the segment count nondeterministic.
- Defensive or shadowed (2, line 117): `size` has no production caller.

#### index/query/aggregation/BucketObjectStore.java

21 of 32 branches missed (lines 89-100, 110-135, 145-147, 170-185).

- Reachable, no scenario (17, lines 89, 94, 100, 110, 135, 145, 147, 170, 180, 185): the dense representation, entered at 65,536 entries and 25% occupancy (`index/query/aggregation/BucketObjectStore.java:145`). The runner's document generator cannot produce 65,536 distinct grouping values.
- Not reproducible from outside (4, lines 128-129): `forEach` runs only in the min/max slice merge (`index/query/aggregation/MinMaxAccumulator.java:155`), which needs 6 or more segments searched as separate slices (`index/lucene/AccumulatorCollectorManager.java:71-74`). Lucene's background merges make the segment count nondeterministic.

#### index/query/sort/SequenceToken.java

19 of 46 branches missed (lines 73-80, 175, 202-214).

- Defensive or shadowed (19, lines 73, 80, 175, 202-214): tokens are only encoded from SequenceToken.of with an id (:73; `index/lucene/LuceneSearchBatchProducer.java:560`). SequenceToken.of always passes a non-null fields array, and Lucene FieldDocs from a sorted search carry one (:80). Sort values in mongot are Float (score) or BsonValue, so the else at :175 never runs. equals (:202-214, 16) has no caller in src/main.

#### index/query/optimizer/OperatorRewriteEngine.java

18 of 49 branches missed (lines 58-80, 115-117, 159).

- Unreachable in community (16, lines 80, 115-117): the optimizer runs only with QUERY_OPTIMIZER and RANGE_BOUNDS_MERGE_OPTIMIZATION on, and both default to false (`featureflag/dynamic/DynamicFeatureFlags.java:197-198`; communityDefault does not enable them, `featureflag/dynamic/DynamicFeatureFlagRegistry.java:156-166`). `query.optimizer.search-range-merge` and .search-range-merge-embedded turn them on through the test override and cover the shapes they send; the other 13 operator arms of :80 and a changed nested compound in must, mustNot or should (:115-117) stay behind the flags.
- Defensive or shadowed (2, lines 58, 159): the iteration cap (:58) is never reached, because the only rule turns half-open ranges into closed ones (`index/query/optimizer/rules/RangeBoundsMergeOperatorRule.java:124-126`) and closed ranges are not eligible again (:150, :153-154). The null counter at :159 cannot happen, because `index/IndexMetricsUpdater.java:986-997` registers a counter for each rule name.

#### index/query/aggregation/IntermediateAggregationMetaField.java

14 of 26 branches missed (lines 57-63, 72, 124-127, 167-185). Defensive or shadowed: the throwing sides of `assertNoReservedFields` (57, 60, 63) never fire, because metric partial names always carry an operator prefix such as `sum_` or `count_` (`index/query/aggregation/SumAggregationResult.java:12`, `index/query/aggregation/CountAggregationResult.java:10`). Grouping key aliases are `k<level>`, so parent and child keys never collide (72, `index/query/aggregation/MultiBucketAggregationResult.java:136`), and `describeValue` (185) runs only for such a collision. `matchIdFieldStage` is called only with GROUP_NAME (`index/query/aggregation/ShardMergePipelineBuilder.java:255`, `:394`), so the other sides of 124 and 127 never run. `idKeyExpression` is called only with `"$_id"` (`index/query/aggregation/ShardMergePipelineBuilder.java:625`, `:781`, `:788`, `:796`), so 3 of the 4 branches of 167 never run.

#### index/query/operators/bound/RangeBound.java

13 of 30 branches missed (lines 45-81).

- Defensive or shadowed (12, lines 74-81): equals has no caller on the query path. The optimizer keys on the bound class, not the bound value (`index/query/optimizer/rules/RangeBoundsMergeOperatorRule.java:201-207`), and the rewrite engines compare by identity.
- Measurement limit (1, line 45): branch ending in a throwing call. The side that leads to the "bounds must both be inclusive if they are equal" throw (:49) is reached by `operators.range.equal-exclusive`, but JaCoCo does not record the probe after the throw. The other side is covered by `query.numeric.nan-range-bound-accepted`.

#### index/query/highlights/Highlight.java

12 of 12 branches missed (lines 46-53). Defensive or shadowed: dead code. equals is never called in src/main; Highlight is not used as a map key, set element or in a compared record.

#### index/query/aggregation/DoubleArray.java

10 of 10 branches missed (lines 35-74).

- Reachable, no scenario (6, lines 35, 50, 58): DoubleArray backs only the dense mode of BucketDoubleStore (`index/query/aggregation/BucketDoubleStore.java:30`), which needs 65,536 distinct grouping values. The runner's document generator cannot produce them.
- Defensive or shadowed (4, lines 67, 74): `add` and `from` have no production caller.

#### index/query/collectors/AggregationFacetDefinition.java

9 of 24 branches missed (lines 118, 163-191).

- Unreachable in community (1, line 118): the 10k side. allow10k comes from ENABLE_10K_BUCKET_LIMIT (`server/command/search/SearchCommand.java:173-175`), which defaults to false (`featureflag/dynamic/DynamicFeatureFlags.java:43`) and is not enabled by communityDefault.
- Defensive or shadowed (8, lines 163-164, 186, 191): dead code. usesBoundaryGrouping (:163-164) has no caller in src/main. toBson (:186, :191) is only reached through Collector.toBson, which no production code calls (see Collector.java).

#### index/query/collectors/FacetCollector.java

9 of 32 branches missed (lines 74, 175).

- Unreachable in community (2, line 175): getTotalRequestedFacetBuckets runs only from IndexMetricsUpdater.recordTotalFacetBucketsIfApplicable, which returns early unless ENABLE_TOTAL_FACET_BUCKETS is on (`index/IndexMetricsUpdater.java:1089-1092`). The flag defaults to false (`featureflag/dynamic/DynamicFeatureFlags.java:59`) and communityDefault does not enable it (`featureflag/dynamic/DynamicFeatureFlagRegistry.java:156-166`).
- Defensive or shadowed (2, line 74): the vectorSearch arm, because a facet's root vectorSearch is rejected first (`index/query/operators/Operator.java:215-218`), and the knnBeta arm, because knnBeta under facet.operator is nested and rejected (`index/query/operators/KnnBetaOperator.java:64`).
- Reachable, no scenario (5, line 74): geoShape, geoWithin, moreLikeThis, search and term as the root facet operator. `query.facet.root-operator-types` skips them because the items fixture has no geo mappings and the hit sets of the deprecated operators were not derived (07e notes, Skipped).

#### index/query/aggregation/AggregationNodeStats.java

8 of 16 branches missed (lines 163-177).

- Not reproducible from outside (6, lines 163, 172, 177): `merge` runs only for an explained query searched in several slices (`index/lucene/AccumulatorCollectorManager.java:117`). That needs 6 or more segments, and Lucene's background merges make the segment count nondeterministic.
- Defensive or shadowed (2, line 163): the shape-mismatch sides. Every slice builds its tree from the same spec (`index/query/aggregation/AggregationNodeStats.java:158-160`).

#### index/query/aggregation/AggregationResults.java

8 of 26 branches missed (lines 30-50, 93, 102, 106). Defensive or shadowed: `get(String)` (49-50) has no production caller. Child names are distinct, because aggregations and nested facets on one node exclude each other (`index/query/collectors/AggregationFacetDefinition.java:122`) and both are map keys (30). Merged results come from the same spec in the same order (93-106).

#### index/query/aggregation/DenseTermsAccumulator.java

8 of 16 branches missed (lines 39-64, 80, 107).

- Defensive or shadowed (6, lines 39, 64): `assert` statements. mongot runs without `-ea`, so only the assertions-disabled branch is taken.
- Reachable, no scenario (1, line 80): the ordinal-order branch needs a spilled (dense) store, which needs 65,536 distinct terms (`index/query/aggregation/BucketLongStore.java:29`). The runner's document generator cannot produce them.
- Defensive or shadowed (1, line 107): the `limit > 0` false side. numBuckets must be at least 1 (`index/query/collectors/FacetDefinition.java:90`).

#### index/query/aggregation/DocValuesFieldReader.java

8 of 37 branches missed (lines 118-121, 156, 188, 207, 221, 251).

- Defensive or shadowed (4, lines 118, 121, 156): callers pass only supported types, the resolver (`index/lucene/LuceneAggregationContextFieldResolver.java:170`) and `index/query/aggregation/MinMaxAccumulator.java:90` with SUPPORTED_TYPES, so the unsupported-type throw and the switch default never run.
- Reachable, no scenario (4, lines 188, 207, 221, 251): one side of `advanceExact` for the numeric all-values, numeric min/max, ordinal all-values and single-ordinal columns. It needs a matching document with and one without a value of that type in a segment that has the column. `query.agg.token-metrics` and `query.agg.first-last-without-winners` reach the other side of each, but not this combination.

#### index/query/scores/expressions/Expression.java

8 of 8 branches missed (lines 96). Defensive or shadowed: dead code. Expression.toBson is only called from FunctionScore.scoreToBson (`index/query/scores/FunctionScore.java:18`), which only runs from Score.toBson, which only Operator.toBson uses, and that has no production caller (see Operator.java).

#### index/query/aggregation/BoundaryEncoder.java

7 of 27 branches missed (lines 42, 55, 64-66, 88-97).

- Defensive or shadowed (6, lines 42, 55, 64, 66, 88, 97): Decimal128 boundaries are rejected by the parser (`util/bson/parser/BsonNumberField.java:13`), so the default at 42 never runs. `isV2` either returns true or throws (`index/query/aggregation/BoundaryEncoder.java:97-101`), so the false sides of 55, 64 and 66 never run, and its throw at 97 does not run because `index/query/aggregation/SearchAggregationBootstrap.java:131-137` only resolves number and date V2 definitions. A date facet only accepts date boundaries (`index/query/collectors/FacetDefinition.java:224-231`), so `representationOf` never sees a non-numeric field (88).
- Reachable, no scenario (1, line 64): a NaN double boundary on an int64-represented field. `query.agg.int64-boundaries` sends its NaN boundary only on the double-represented field `pd`.

#### index/query/AutoEmbedQueryVectorReconciler.java

6 of 12 branches missed (lines 41-58). Reachable, no scenario: the SCALAR and BINARY_NO_RESCORE arms of `expectedVectorType` and `expectedInput` (41, 49) and the int8, packedBit and float16 names in `dtypeName` (58) need a `queryVector` on an autoEmbed field indexed with quantization scalar or binaryNoRescore, or a float16 vector. Scenarios only use float and binary. No scenario was written because it needs the auto-embed setup with an embedding provider, a medium to large effort that was left for a later auto-embed file.

#### index/query/MaterializedVectorSearchQuery.java

6 of 17 branches missed (lines 150-161, 179-186).

- Defensive or shadowed (1, line 150): the OperatorFilter arm. A MaterializedVectorSearchQuery always wraps a VectorSearchQuery, which parses its filter as CLAUSE (`index/query/VectorSearchQuery.java:69`). OperatorFilter only comes from the `$search` vectorSearch operator (`index/query/operators/VectorSearchOperator.java:46`).
- Reachable, no scenario (5, lines 161, 179, 186): `$and`, `$or` and `$nor` filters on an auto-embed vectorSearch (161, 186) and a filter path remapped under a nested root (179). No scenario because each needs the auto-embed setup with an embedding provider (medium effort, large for the nested index), left for a later auto-embed file.

#### index/query/aggregation/TermsAccumulator.java

6 of 26 branches missed (lines 100-112, 117, 190-191).

- Not reproducible from outside (3, lines 100, 117, 190): the single-segment sides (no global ordinals map, no MultiSortedSetDocValues). Whether the index has one segment or several depends on the initial sync flush timing.
- Not reproducible from outside (2, lines 109, 112): one side each of the multi-valued leaf collector (a document without the field, a document with one value). `query.agg.multi-valued-group-and-metric` indexes both kinds, but they reach this collector only when they share a segment with a multi-valued document, which the segment layout decides.
- Not reproducible from outside (1, line 191): more than Integer.MAX_VALUE unique terms, which no test index can hold.

#### index/query/operators/SpanOperator.java

6 of 6 branches missed (lines 72). Defensive or shadowed: dead code. operatorToBson is only called from Operator.toBson, which has no production caller (see Operator.java).

#### index/query/operators/mql/ClosedRangeBoundComparisonOperator.java

6 of 18 branches missed (lines 34-62).

- Defensive or shadowed (5, lines 34, 39, 56, 62): the only constructor call is `index/query/optimizer/rules/RangeBoundsMergeMqlSimpleClauseRule.java:118`. The non-numeric, non-date throw (:34) cannot happen after the rule's switch at :133-147. The missing-bound throws (:39) cannot happen because the rule passes both bounds. The lower > upper throw (:56) and the equal-bounds throw (:62) cannot happen because NumericRangeBound.create and DateRangeBound.create already run RangeBound.validate (`index/query/operators/bound/RangeBound.java:39-49`).
- Unreachable in community (1, line 59): an equal pair with an inclusive lower and an exclusive upper bound (a NaN lower such as `{$gte: NaN, $lt: 5}`). It is only built by the optimizer, whose QUERY_OPTIMIZER and RANGE_BOUNDS_MERGE_OPTIMIZATION flags default to false (`featureflag/dynamic/DynamicFeatureFlags.java:197-198`); `query.optimizer.vector-filter-range-merge` sends only the exclusive NaN pair under the test override.

#### index/query/optimizer/rules/RangeBoundsMergeMqlSimpleClauseRule.java

6 of 33 branches missed (lines 87, 96-108, 133).

- Unreachable in community (5, lines 87, 96, 97, 107, 108): the rule runs only with QUERY_OPTIMIZER and RANGE_BOUNDS_MERGE_OPTIMIZATION on, both false by default (`featureflag/dynamic/DynamicFeatureFlags.java:197-198`). `query.optimizer.vector-filter-range-merge` enables them through the test override; the remaining sides (a non-range operator next to a pair, a second partner after the deque emptied, an upper bound before its lower) are shapes it does not send.
- Defensive or shadowed (1, line 133): the default arm of the switch cannot run, because only NUMBER and DATE operators pass :87-88, and those always carry a NumericRangeBound or DateRangeBound (`index/query/operators/mql/OpenRangeBoundComparisonOperator.java:108-121`).

#### index/query/scores/Score.java

6 of 14 branches missed (lines 100). Defensive or shadowed: dead code. Score.toBson is only used when encoding an operator, which only Operator.toBson does (`index/query/operators/Operator.java:241`), and that has no production caller.

#### index/query/InvalidQueryException.java

5 of 10 branches missed (lines 40, 82). Defensive or shadowed: `argIsBetween` (82) has no caller in src/main. The throwing side of `validate(boolean, String)` (40) is not reachable through any caller: `index/lucene/query/GeoQueryFactory.java:80` and `:83` are shadowed by the parse-time check in `index/query/shapes/Box.java:33`; `index/lucene/query/LuceneSearchQueryFactoryDistributor.java:531` is shadowed by `index/query/SearchQuery.java:130`; `index/lucene/query/LuceneSearchQueryFactoryDistributor.java:538` needs an index feature version below 4, and `index/lucene/query/HasAncestorQueryFactory.java:57` and `index/lucene/query/HasRootQueryFactory.java:62` need NEW_EMBEDDED_SEARCH_CAPABILITIES off, neither of which community produces (`featureflag/FeatureFlags.java:291-293`).

#### index/query/SearchQuery.java

5 of 68 branches missed (lines 176, 226, 299-312).

- Defensive or shadowed (1, line 176): both collectors always return a present operator (`index/query/collectors/FacetCollector.java:214`, `index/query/collectors/AggregationCollector.java:147`).
- Unreachable in community (1, line 226): the false side of `searchAggregationEnabled()`. Feature.SEARCH_AGGREGATION defaults to ENABLED (`featureflag/Feature.java:95`) and `featureflag/FeatureFlags.java:288-308` does not disable it.
- Defensive or shadowed (3, lines 299, 312): `SearchQuery.toBson` (`index/query/SearchQuery.java:287`) has no production caller.

#### index/query/aggregation/LongArray.java

5 of 10 branches missed (lines 50-67).

- Reachable, no scenario (3, lines 50, 58): the no-growth paths, which run only for a dense BucketLongStore (`index/query/aggregation/BucketLongStore.java:29`). That needs 65,536 distinct grouping values, which the runner's document generator cannot produce.
- Defensive or shadowed (2, line 67): `add` has no production caller.

#### index/query/aggregation/MultiBucketAggregationResult.java

5 of 38 branches missed (lines 168, 203-208).

- Reachable, no scenario (3, line 168): the intermediate-output skip for a bucket with no sub-rows and no metric partials, with and without a group child (`index/query/aggregation/MultiBucketAggregationResult.java:162-171`). It needs `intermediate: 1` with an empty nested range or a leaf whose metrics have no partials. `query.agg.intermediate-rows` uses a nested facet where every leaf carries sum, min and first partials.
- Defensive or shadowed (2, lines 203, 208): child rows never carry GROUP_NAME, because only `index/query/aggregation/TopLevelAggregationResult.java:97` stamps it, and they always carry KEYS (`index/query/aggregation/MultiBucketAggregationResult.java:194`).

#### index/query/operators/ApproximateVectorSearchCriteria.java

5 of 26 branches missed (lines 58-60, 87, 114, 217).

- Defensive or shadowed (4, lines 58, 60, 114, 217): fromBson rejects the conditions of :58 and :60 with user errors at :122 and :130 before calling the constructor. :114 is the exact check already listed under this file in the earlier section (`index/query/operators/VectorSearchCriteria.java:127` routes on the exact field). Both VectorSearchFilter variants write their content under the key `filter` (`index/query/operators/VectorSearchFilter.java:37-40, 52-55, 59-66`), so the containsKey check at :217 is never false.
- Reachable, no scenario (1, line 87): a FLOAT16 or packedBit BSON query vector against a binary-quantized field. It has no scenario because the expected reply (no documents in the KNN_BIT field) could not be derived from source with confidence (07e notes, Skipped).

#### index/query/operators/IndexNamespaceFilter.java

5 of 10 branches missed (lines 31-35, 44-48).

- Defensive or shadowed (2, line 48): compiler-generated try-with-resources null and close paths.
- Reachable, no scenario (3, lines 31, 35, 44): a non-document indexNamespace, a multi-key one and a non-$eq predicate. No scenario was written because each branch ends in a throwing handleSemanticError, so JaCoCo would still report it as missed (07e notes, Skipped).

#### index/query/operators/OperatorEmbeddedRootValidator.java

5 of 68 branches missed (lines 137-138, 149, 166-180).

- Defensive or shadowed (3, lines 137, 138, 180): validateEmbeddedDocsAllowedOperator (:136, :180) already rejects allDocuments and moreLikeThis, so the second test at :137-138 never fires. The allDocuments side of :180 cannot occur, because allDocuments is not a parseable operator name and only appears as the collector default (`index/query/collectors/FacetCollector.java:56`).
- Measurement limit (2, lines 149, 166): branch ending in a throwing call. `query.embedded.root-validation-errors` sends an embeddedDocument score path and a hasAncestor score path outside the root and gets the errors raised at :150 and :169, but JaCoCo does not record the probe of a branch that ends in handleSemanticError.

#### index/query/operators/Operators.java

5 of 31 branches missed (lines 121, 140-157).

- Measurement limit (1, line 121): branch ending in a throwing call. The MULTI_FIELD case ends in handleSemanticError (:124); `operators.in.multi-path`, `operators.range.multi-path` and `operators.near.multi-path` reach it and expect "multi field not permitted for this operator".
- Defensive or shadowed (4, lines 140, 157): parseStringPath rejects wildcard paths before converting them (:75), so the wildcard case at :140 never runs. At :157 the allDocuments arm cannot occur (not a parseable operator name), and the knnBeta and vectorSearch arms are shadowed because both reject nesting before EmbeddedDocumentOperator.fromBson calls this method (`index/query/operators/KnnBetaOperator.java:64`, `index/query/operators/VectorSearchOperator.java:36`).

#### index/query/operators/mql/OpenRangeBoundComparisonOperator.java

5 of 13 branches missed (lines 68-100). Defensive or shadowed: equals (:68, 4) has no caller on the query path; the optimizer compares by identity (`index/query/optimizer/OperatorRewriteEngine.java:114-117`, `ClauseRewriteEngine.java:71, 93`) and groups by path and value type (`RangeBoundsMergeMqlAndClauseRule.java:102`). The GeoPoint arm of the switch at :100 is shadowed by the type check at :95-98.

#### index/query/optimizer/ClauseRewriteEngine.java

5 of 23 branches missed (lines 39-57, 83, 96).

- Unreachable in community (3, lines 57, 83): the $nor arm of rewriteChildren (:57) and the $or and $nor rebuilds (:83). The engine runs only with QUERY_OPTIMIZER and RANGE_BOUNDS_MERGE_OPTIMIZATION on, both false by default (`featureflag/dynamic/DynamicFeatureFlags.java:197-198`, `index/query/optimizer/QueryOptimizer.java:69-80`); `query.optimizer.vector-filter-range-merge` enables them through the test override but sends no $nor and no changed $or child.
- Defensive or shadowed (2, lines 39, 96): the iteration cap (:39) is never hit, because the And rule rewrites to two-operator SimpleClauses, the Simple rule rewrites those to closed ranges, and closed ranges match neither rule (`index/query/optimizer/rules/RangeBoundsMergeMqlSimpleClauseRule.java:87`, `RangeBoundsMergeMqlAndClauseRule.java:112`). The null counter at :96 cannot happen, because `index/IndexMetricsUpdater.java:986-997` registers a counter for each rule name.

#### index/query/optimizer/rules/RangeBoundsMergeMqlAndClauseRule.java

5 of 32 branches missed (lines 66-67, 77, 108). Unreachable in community: the rule runs only with QUERY_OPTIMIZER and RANGE_BOUNDS_MERGE_OPTIMIZATION on, both false by default (`featureflag/dynamic/DynamicFeatureFlags.java:197-198`). `query.optimizer.vector-filter-range-merge` enables them through the test override; the remaining sides (a date or non-numeric single open range at :66-67, a partner deque emptied by an earlier fusion at :77, a SimpleClause with more than one operator at :108) are shapes it does not send.

#### index/query/aggregation/BoundaryAccumulator.java

4 of 44 branches missed (lines 70, 120-125, 138).

- Defensive or shadowed (1, line 70): `lastEdgeInclusive` is true only when the last double boundary exceeds Long.MAX_VALUE on an int64 field (`index/query/aggregation/BoundaryEncoder.java:78-84`), which encodes that edge as Long.MAX_VALUE, so a value at or above it always equals it and the `v != edge` side never runs.
- Not reproducible from outside (3, lines 120, 125, 138): one side each of the multi-valued collector. `query.agg.boundary-edges` indexes a missing, a single and an array value, but the multi-valued collector is used per segment only when the segment holds a multi-valued document (`index/query/aggregation/BoundaryAccumulator.java:94-117`), so which of these documents share a segment with the array value decides which sides run. The initial sync flush timing decides the segment layout.

#### index/query/aggregation/BoundaryAggregationResult.java

4 of 8 branches missed (lines 110-150). Defensive or shadowed: every partition builds its result from the same spec and emits every range bucket in the same order (`index/query/aggregation/BoundaryAccumulator.java:180`), so the name, path, count and key checks never fail.

#### index/query/aggregation/TermsAggregationResult.java

4 of 20 branches missed (lines 112, 151-163). Defensive or shadowed: the `keep > 0` false side of 112 needs keep to be 0, which happens only with no buckets, when the loop does not run. The name, path and limit mismatch throws (151, 157, 163) never fire, because every partition builds its result from the same spec.

#### index/query/aggregation/TopLevelAggregationResult.java

4 of 16 branches missed (lines 39-51, 90). Defensive or shadowed: facet names are map keys, so they are unique (39). Partition results come from one spec, so the names always match (50-51). Child rows never carry GROUP_NAME, because only `index/query/aggregation/TopLevelAggregationResult.java:97` stamps it (90).

#### index/query/collectors/Collector.java

4 of 10 branches missed (lines 109, 131-136).

- Unreachable in community (2, lines 131, 136): the 10k sides, because ENABLE_10K_BUCKET_LIMIT defaults to false (`featureflag/dynamic/DynamicFeatureFlags.java:43`, `server/command/search/SearchCommand.java:173-175`).
- Defensive or shadowed (2, line 109): dead code. Collector.toBson is only called from CollectorQuery.queryToBson (`index/query/CollectorQuery.java:31-32`), which only SearchQuery.toBson calls (`index/query/SearchQuery.java:306`), and no class in src/main encodes a parsed SearchQuery.

#### index/query/operators/RangeOperator.java

4 of 21 branches missed (lines 116-117). Defensive or shadowed: operatorToBson has no caller on the community query path. Search queries are never serialized (see Operator.java), and the only query re-serialization, the materializeVectorSearch reply, carries $vectorSearch clause filters, not operators (`server/command/search/MaterializeVectorSearchCommand.java:277`).

#### index/query/operators/mql/CompoundClause.java

4 of 4 branches missed (lines 43). Defensive or shadowed: equals has no caller on the query path; the rewrite engines compare clauses by identity (`index/query/optimizer/ClauseRewriteEngine.java:35, 71, 93`).

#### index/query/optimizer/RuleRegistry.java

4 of 12 branches missed (lines 55). Defensive or shadowed: Filtered.isEmpty has no caller. QueryOptimizer tests clauseRules().isEmpty() and operatorRules().isEmpty() separately (`index/query/optimizer/QueryOptimizer.java:76, 96`).

#### index/query/points/NumericPoint.java

4 of 4 branches missed (lines 12). Defensive or shadowed: dead code. The static fromBson has no caller in src/main; every point field parses through Point.fromBson (`index/query/operators/RangeOperator.java:59`).

#### index/query/aggregation/AutoCloseables.java

3 of 6 branches missed (lines 46-53). Defensive or shadowed: these branches run only when a `close()` throws, and the accumulator stores only release buffers (`index/query/aggregation/BucketLongStore.java:231-242`, `index/query/aggregation/BucketDoubleStore.java:181-192`, `index/query/aggregation/BucketObjectStore.java:178-189`).

#### index/query/aggregation/MetricFieldPaths.java

3 of 13 branches missed (lines 42). Defensive or shadowed: `collectMixed` (`index/query/aggregation/MetricFieldPaths.java:38`) has no caller. min and max paths are checked in AggregationValidator instead.

#### index/query/aggregation/MinMaxAccumulator.java

3 of 24 branches missed (lines 125-132). Reachable, no scenario: the empty-column sides need min or max where a matching document lacks the path in a segment that has the column, so every column returns no value. `query.agg.token-metrics` sends min and max on `genre`, which every matching document has.

#### index/query/aggregation/SearchAggregationBootstrap.java

3 of 13 branches missed (lines 40-83, 132).

- Unreachable in community (1, line 40): the false side of `isEnabled(Feature.SEARCH_AGGREGATION)`, which defaults to ENABLED (`featureflag/Feature.java:95`).
- Defensive or shadowed (1, line 83): shadowed by MetricSpec, which rejects a path on count first (covered by `query.agg.error.count-with-path`, see the comment at `index/query/aggregation/SearchAggregationBootstrap.java:76-81`).
- Defensive or shadowed (1, line 132): the switch default. Only the constants at `index/query/aggregation/SearchAggregationBootstrap.java:102` and `:105` are passed.

#### index/query/collectors/AggregationValidator.java

3 of 58 branches missed (lines 206, 315, 318).

- Unreachable in community (1, line 206): the disabled branch needs Feature.SEARCH_AGGREGATION off, and it is State.ENABLED by default (`featureflag/Feature.java:95`, read at `index/lucene/LuceneSearchIndexReader.java:741`).
- Reachable, no scenario (2, lines 315, 318): a number or date boundary facet with aggregations on a path that has neither the number (date) mapping nor the legacy numberFacet (dateFacet) mapping. `query.agg.error.legacy-facet-field` only sends paths that carry the legacy mapping.

#### index/query/collectors/FacetDefinition.java

3 of 17 branches missed (lines 110, 195, 260). Unreachable in community: the 10k bounds sides of the allow10k ternaries in StringFacetDefinition, NumericFacetDefinition and DateFacetDefinition. allow10k comes from ENABLE_10K_BUCKET_LIMIT, which defaults to false (`featureflag/dynamic/DynamicFeatureFlags.java:43`, `server/command/search/SearchCommand.java:173-175`).

#### index/query/operators/GeoWithinOperator.java

3 of 5 branches missed (lines 59). Defensive or shadowed: dead code. operatorToBson is only reached from Operator.toBson (`index/query/operators/Operator.java:241`), which has no production caller.

#### index/query/optimizer/QueryOptimizer.java

3 of 20 branches missed (lines 59, 96-141). Unreachable in community: the optimizer runs only with QUERY_OPTIMIZER on, false by default (`featureflag/dynamic/DynamicFeatureFlags.java:197`). Under the test override, :59 needs a fused knnBeta filter (an OperatorFilter, `index/lucene/query/LuceneSearchQueryFactoryDistributor.java:726`), which the items fixture cannot send without a knnVector mapping (07e notes, Skipped); :96 needs a search operator query with queryOptimizer on and rangeBoundsMergeOptimization off, which `query.optimizer.vector-filter-optimizer-only` sends only for a vector filter; :141 needs FINE logging (`loggingVerbosity: DEBUG`, `config/provider/community/LoggingConfig.java:20-21`) and only changes the log.

#### index/query/points/LongPoint.java

3 of 5 branches missed (lines 17). Defensive or shadowed: dead code. The static fromBson has no caller in src/main; every point field parses through Point.fromBson (`index/query/operators/RangeOperator.java:59`).

#### index/query/aggregation/Accumulator.java

2 of 12 branches missed (lines 169). Not reproducible from outside: `mergeChildStatesFrom` runs only in a slice merge (`index/lucene/AccumulatorCollectorManager.java:71-74`), which needs 6 or more segments searched as separate slices. Lucene's background merges make the segment count nondeterministic.

#### index/query/aggregation/BoundaryGroupAggregationSpec.java

2 of 14 branches missed (lines 68, 79). Defensive or shadowed: the check at 68 is shadowed by the 2-entry minimum in the parser (`index/query/collectors/FacetDefinition.java:171`). The rangeKeys size check at 79 cannot fail, because both callers build n-1 keys (`index/query/aggregation/SearchAggregationBootstrap.java:143-148`, `index/query/aggregation/BoundaryGroupAggregationSpec.java:104-106`).

#### index/query/aggregation/BucketWinners.java

2 of 6 branches missed (lines 82, 114).

- Not reproducible from outside (1, line 82): the reuse branch needs two documents of one bucket in the same segment, which the initial sync flush timing decides.
- Defensive or shadowed (1, line 114): a sub-collector is created only when a document is collected (`index/query/aggregation/BucketWinners.java:86-94`), so its topDocs are never empty.

#### index/query/aggregation/FirstLastAggregationResultBase.java

2 of 12 branches missed (lines 137-141).

- Reachable, no scenario (1, line 137): the `$nullness` skip in `sortKey`. The query sort carries nullness fields only when the index's sort definition expands it (comment at `index/query/aggregation/FirstLastAggregationResultBase.java:122-126`). `query.agg.intermediate-rows` uses an index without an index sort.
- Defensive or shadowed (1, line 141): the sort comparators produce BsonValues, and a `$meta` sort is rejected for first and last (`index/query/collectors/AggregationValidator.java:161`).

#### index/query/aggregation/GroupAggregationSpec.java

2 of 16 branches missed (lines 36, 97). Defensive or shadowed: the `groupChildren > 1` throw (36) and the false side of the check at 97 are shadowed by the parser, which rejects two nested branches (`index/query/collectors/AggregationFacetDefinition.java:135`, covered by `query.agg.error.two-nested-branches`).

#### index/query/aggregation/MinMaxSelection.java

2 of 4 branches missed (lines 41-46). Reachable, no scenario: one side each of `isSmaller` and `isLarger`, called only from the Min and Max result builders on a partition fold. `query.agg.partitioned-metrics` folds two partitions whose extrema compare in one direction only; data where the other partition holds the extremum reaches the other side.

#### index/query/aggregation/MinMaxShardMerge.java

2 of 7 branches missed (lines 31-58).

- Reachable, no scenario (1, line 31): the null-to-MinKey side of `encode`. It needs min or max in intermediate output where the extremum is BSON null. `query.agg.intermediate-rows` takes min over `price`, which has no null values.
- Defensive or shadowed (1, line 58): the switch default. Only MinAggregationSpec and MaxAggregationSpec call it, with MIN or MAX.

#### index/query/aggregation/NumericMetricValues.java

2 of 4 branches missed (lines 56). Defensive or shadowed: `decodeToBson` (`index/query/aggregation/NumericMetricValues.java:55`) has no caller.

#### index/query/aggregation/TopAggregationSpec.java

2 of 12 branches missed (lines 105). Defensive or shadowed: the throwing sides of the ordinal check. `buildTopLevelResult` always passes `LongArray.from(0L)` (`index/query/aggregation/Accumulator.java:114`).

#### index/query/operators/ExactVectorSearchCriteria.java

2 of 8 branches missed (lines 26, 111). Defensive or shadowed: the exact check at :26 cannot fail because `index/query/operators/VectorSearchCriteria.java:127` picks the criteria type from the exact field (already listed under ApproximateVectorSearchCriteria.java in the earlier section). Both VectorSearchFilter variants write their content under `filter` (`index/query/operators/VectorSearchFilter.java:37-40, 52-55`), so the containsKey check at :111 is never false.

#### index/query/operators/mql/AndClause.java

2 of 12 branches missed (lines 23, 67). Defensive or shadowed: the explicit-empty check at :23 cannot fail because CompoundClause.Values.CLAUSES is mustNotBeEmpty (`index/query/operators/mql/CompoundClause.java:16-20`). The multi-key failure at :67 cannot happen because an implicit AndClause gets one child per top-level key (`index/query/operators/mql/Clause.java:30-49`), and each child serializes to a one-key document.

#### index/query/optimizer/rules/RangeBoundsMergeOperatorRule.java

2 of 45 branches missed (lines 162-168). Defensive or shadowed: the "lower and upper both present" side at :162 cannot happen after the half-open check at :154, and the default arm at :168 cannot run after isSupportedBoundType at :157-159.

#### index/query/points/BooleanPoint.java

2 of 2 branches missed (lines 12). Defensive or shadowed: dead code. The static fromBson has no caller in src/main; every point field parses through Point.fromBson (`index/query/operators/RangeOperator.java:59`).

#### index/query/points/DatePoint.java

2 of 2 branches missed (lines 14). Defensive or shadowed: dead code. The static fromBson has no caller in src/main; every point field parses through Point.fromBson (`index/query/operators/RangeOperator.java:59`).

#### index/query/points/DoublePoint.java

2 of 4 branches missed (lines 17). Defensive or shadowed: dead code. The static fromBson has no caller in src/main; every point field parses through Point.fromBson (`index/query/operators/RangeOperator.java:59`).

#### index/query/points/GeoPoint.java

2 of 2 branches missed (lines 14). Defensive or shadowed: dead code. GeoPoint.fromBson has no caller (already listed in the earlier section); geo operators parse points through Point.java.

#### index/query/points/ObjectIdPoint.java

2 of 2 branches missed (lines 13). Defensive or shadowed: dead code. The static fromBson has no caller in src/main; every point field parses through Point.fromBson (`index/query/operators/RangeOperator.java:59`).

#### index/query/points/StringPoint.java

2 of 4 branches missed (lines 15). Defensive or shadowed: a StringPoint is only built from a BsonString value (`index/query/points/Point.java:65`), so neither the other point nor its value can be null.

#### index/query/sort/SortOrder.java

2 of 10 branches missed (lines 32, 43).

- Measurement limit (1, line 43): branch ending in a throwing call. The path to "sort order must be 1 or -1" (:48) is reached by `query.sort.error.bad-order-number`, but the branch ends in handleSemanticError.
- Reachable, no scenario (1, line 32): a non-numeric `order`. No scenario was written because the branch ends in a throwing handleUnexpectedType (:35), so JaCoCo would still report it as missed (07e notes, Skipped).

#### index/query/SearchQueryTimeMappingChecks.java

1 of 28 branches missed (lines 140). Reachable, no scenario: the absent side of `stringFieldDefinition.isPresent()` in `isStringFieldIndexedWithPositionInfo`, called only for sequential autocomplete (`index/lucene/query/AutocompleteQueryFactory.java:251`). It needs `tokenOrder: sequential` on a path mapped as autocomplete but not as string. `query.mapping.autocomplete-sequential-positions` maps `title` as string in both of its indexes.

#### index/query/VectorSearchQuery.java

1 of 4 branches missed (lines 106). Unreachable in community: the missed side needs Feature.VECTOR_STORED_SOURCE off, which defaults to ENABLED (`featureflag/Feature.java:69`) and is not disabled by `featureflag/FeatureFlags.java:288-308`.

#### index/query/aggregation/AggregationContextImpl.java

1 of 2 branches missed (lines 40). Defensive or shadowed: the reader builds the sort and the inverted sort from the same sortSpec (`index/lucene/LuceneSearchIndexReader.java:1092-1104`, `:1157-1170`).

#### index/query/aggregation/AggregationHeapAccountant.java

1 of 2 branches missed (lines 34). Defensive or shadowed: `disabled()` (`index/query/aggregation/AggregationHeapAccountant.java:29`) has no production caller, so `recording` is always true.

#### index/query/aggregation/AvgAccumulator.java

1 of 8 branches missed (lines 41). Reachable, no scenario: one of the two skip conditions (missing or multi-valued metric field) for avg. `query.agg.multi-valued-group-and-metric` sends avg only on the items collection; its edges step, which has a missing and an array-valued price, uses count and sum only.

#### index/query/aggregation/MaxAggregationResult.java

1 of 6 branches missed (lines 72). Reachable, no scenario: one side of `MinMaxSelection.isLarger` in the partition fold. `query.agg.partitioned-metrics` folds two partitions whose maxima compare in one direction only.

#### index/query/aggregation/MinAggregationResult.java

1 of 6 branches missed (lines 72). Reachable, no scenario: one side of `MinMaxSelection.isSmaller` in the partition fold, for the same reason as MaxAggregationResult.

#### index/query/aggregation/RemapTermsAccumulator.java

1 of 8 branches missed (lines 68). Defensive or shadowed: parents pass every collected bucket ordinal (`index/query/aggregation/BoundaryAccumulator.java:172`, `index/query/aggregation/DenseTermsAccumulator.java:79`), and terminal top-N pruning never applies above a remap child, because RemapTermsAccumulator does not support state merge (`index/query/aggregation/Accumulator.java:127`), so the index is never negative.

#### index/query/aggregation/ShardMergeAliasExpressions.java

1 of 22 branches missed (lines 66). Defensive or shadowed: every `$$` reference the specs build is `$$b.<partial>` and has a dot (`index/query/aggregation/MinMaxShardMerge.java:67`, `index/query/aggregation/FirstLastShardMerge.java:86`).

#### index/query/aggregation/ShardMergeAliasPlan.java

1 of 20 branches missed (lines 96). Defensive or shadowed: `from` only walks the children of the top spec (`index/query/aggregation/ShardMergeAliasPlan.java:37`), and those are always group specs, since every facet node has a grouping (`index/query/collectors/AggregationFacetDefinition.java:110`).

#### index/query/aggregation/ShardMergeWireFields.java

1 of 9 branches missed (lines 36). Reachable, no scenario: first or last without a query sort on planShardedSearch, an intermediate query or a partitioned index. `query.agg.plan.metrics-and-nesting` sends first and last only with `sort`; its unsorted step leaves them out.

#### index/query/aggregation/TermsGroupAggregationSpec.java

1 of 2 branches missed (lines 23). Defensive or shadowed: numBuckets is already bounded to [1..1000] by the parser (`index/query/collectors/FacetDefinition.java:90`).

#### index/query/collectors/AggregationCollector.java

1 of 18 branches missed (lines 70). Unreachable in community: the 10k side needs ENABLE_10K_BUCKET_LIMIT, which falls back to false (`featureflag/dynamic/DynamicFeatureFlags.java:43`, read at `server/command/search/SearchCommand.java:173-175`) and is not seeded by `featureflag/dynamic/DynamicFeatureFlagRegistry.java:156-167`.

#### index/query/operators/VectorEmbeddedOptions.java

1 of 4 branches missed (lines 75). Defensive or shadowed: ScoreMode has two values, so the joined list of more than two values is never built.

#### index/query/operators/mql/NorClause.java

1 of 2 branches missed (lines 19). Defensive or shadowed: CompoundClause.Values.CLAUSES rejects an empty array first (`index/query/operators/mql/CompoundClause.java:16-20`).

#### index/query/operators/mql/NotOperator.java

1 of 2 branches missed (lines 25). Defensive or shadowed: MqlFilterOperator.atLeastOneFromBson requires at least one operator (`index/query/operators/mql/MqlFilterOperator.java:43-50`) before :25 runs.

#### index/query/operators/mql/OrClause.java

1 of 2 branches missed (lines 14). Defensive or shadowed: CompoundClause.Values.CLAUSES rejects an empty array first (`index/query/operators/mql/CompoundClause.java:16-20`).

#### index/query/points/Point.java

1 of 12 branches missed (lines 36). Measurement limit: branch ending in a throwing call. The default arm ends in handleSemanticError (:73); `operators.range.array-bound` reaches it and expects "Type is not supported: ARRAY".

#### index/query/scores/expressions/PathExpression.java

1 of 3 branches missed (lines 27). Reachable, no scenario: a function score `path` that is neither a string nor a document. No scenario was written because the default arm ends in a throwing handleUnexpectedType (:39), so JaCoCo would still report it as missed (07e notes, Skipped).

#### index/query/sort/NullEmptySortPosition.java

1 of 2 branches missed (lines 56). Reachable, no scenario: the HIGHEST arm is used only for the $nullness companion sort field, and the index sort adds that field only for a number field with `representation: int64` or a date field (`index/lucene/sort/LuceneIndexSortFactory.java:76-86`, `index/lucene/query/sort/LuceneSortFactory.java:128-139`). `query.sort.nodata-highest-with-index-sort` sorts the index on a default (double) number field, so no $nullness field exists and the arm is not reached.

#### index/query/sort/SortOptions.java

1 of 16 branches missed (lines 109). Defensive or shadowed: compiler-generated try-with-resources close path of the parser opened at :81.

### com.xgen.mongot.replication

#### replication/mongodb/autoembedding/MaterializedViewManager.java

186 of 288 branches missed (lines 385-506, 674-677, 712-844, 865-898, 1029-1223, 1273-1289, 1319-1352, 1385-1394, 1419-1531, 1571-2119, 2230-2361, 2458-2553). Includes the inner class ActiveGenerationIdCatalog (lines 2458-2525).

- Unreachable in community (79, lines 476, 497, 506, 712, 896, 898, 1046, 1049, 1110, 1119, 1165, 1174, 1175, 1212, 1273, 1836-1946, 1993, 2022-2042, 2069-2088): community wires the static lease manager (`config/provider/community/OnPremMongotBootstrapper.java:1006-1012`, `config/provider/CommonUtils.java:359`; `getDynamicLeaseManager` has no caller). Every DynamicLeaderLeaseManager branch is dead: lease acquisition in refreshStatus (1836-1946), heartbeat passes (2022-2042, 2069-2088) and the non-static sides of 896-898, 1046-1049 and 1273. StaticLeaderLeaseManager keeps the default `supportsFencingRecovery() == false` (`embedding/mongodb/leasing/LeaseManager.java:459-461`), so no fencing handler is installed (1212) and `handleFencingRejection`/`transitionToFollower` (1110-1175) never run. Also fixed in community: `create()` passes registerGauges=false (607, so 476), the embedding supplier is always present (497, `OnPremMongotBootstrapper.java:1056`), LIFECYCLE_ATTRIBUTION_METRICS is enabled by default (506, `featureflag/Feature.java:86`), MV_GC_ENABLED is seeded on (1993, `featureflag/dynamic/DynamicFeatureFlagRegistry.java:156-160`), and `isInitialized()` (712) has no caller in src/main.
- Defensive or shadowed (18, lines 726, 865, 1223, 1289, 1394, 1419, 1634, 1692, 1814, 1816, 1989, 2270, 2329, 2458, 2512, 2523): after-shutdown `checkState` in add and dropIndex (726, 1289); the lower-definition-version guards (865, 2458, which logs "likely a bug" at 2461-2463), since the config manager adds generations in version order; generator creation failure (1223, 2329), because `create` only throws when the factory state is missing (`MaterializedViewGeneratorFactory.java:138,148-149`); an uninitialized factory while replication is enabled (2270), ruled out by `restartReplication` (2203-2207) and `prepareForShutdown` (961-964); missing metadata for a registered generation (1634, 1692); a duplicate drop of the same generation, which the comments at 1395 and 1420 describe (1394 and the both-null outcome of 1419); the retired and already-leader guards on deferred activation (one branch each of 1814 and 1816, see the comment at 1812-1813); a null scanner future in the gauge (1989), registered only after construction (607-610); more than one stale UUID at once (2512); a null `remaining` set (2523), since `moveOffStaleUuids` only passes UUIDs it read from the same map (2479-2486) under the add() lock (725).
- Not reproducible from outside (8, lines 385, 677, 1989, 1991, 1992, 2119, 2268): the updater lambda seeing shutdown (385), an index closed between snapshot and filter (677), the GC gauge read after `shutdown()` cancelled the scanner (1989-1992, 1718-1730), a generator replaced between snapshot and lock in the heartbeat (2119), and refreshStatus running after shutdown (one branch of 2268).
- Reachable, no scenario (18, lines 1319, 1455, 1486, 1519, 1531, 1571, 1574, 1575, 1588, 1625, 1651, 1657, 1704, 1969): variants of `vector.autoembed.drop.index-drops-mv-and-lease` and `vector.autoembed.drop.source-collection-drops-mv-and-lease`: a leftover lease after a dimensions change (1571-1575), an error reply on the MV `drop` (1519, 1531, 1651, 1657, 1969) or on the lease `delete` (1588, 1704), `isAutoEmbeddingViewWriter: false` (1486, 1625), a retired generation that keeps its index (1455) and a drop while another attempt still references the generator (1319). Left out to keep the drop scenarios to the base case; each error variant needs its own trial of what the reply does to the detached cleanup future.
- Reachable, no scenario (17, lines 741, 1785, 2012, 2230, 2241, 2268, 2275, 2281, 2301, 2309): the disk-utilization replication gate (`config/provider/community/DiskMonitorConfig.java:17-21`) and the generator recreation retry after it reopens (2230-2309). The resume half needs disk usage to fall while mongot runs, and the runner cannot free space under the data path in a controlled way.
- Reachable, no scenario (12, lines 1029, 1804, 1808, 1814, 1816): a same-generation replacement (1029), which defers becomeLeader to refreshStatus (1800-1820). The comment at 1030-1032 names an oplog fall-off or a Lucene rebuild as the trigger; no scenario makes the config manager replace a generator with the same generation id, and the trigger from outside has not been traced.
- Reachable, no scenario (12, lines 738, 759, 1352, 1385, 2488, 2499, 2500, 2525): an MV collection whose UUID changed (`moveOffStaleUuids`, 2480-2518; `registeredCollectionUuid`, 1352-1364). What makes mongot recreate the MV collection was not traced, so no scenario was written.
- Reachable, no scenario (9, lines 844, 2325, 2332, 2335, 2336, 2357, 2361): retirement after the source namespace cannot be resolved (2325-2370). It needs a fault that hits only the initial sync's `listCollections`; a `times: 1` fault can be consumed by the MV resolver or the config updater instead (scenario-format.md).
- Reachable, no scenario (6, lines 394, 1978): the stale-lease GC, whose first sweep runs 30 minutes after startup (`StaleLeaseGarbageCollector.java:137-139`). Not written because of the 30-minute wall clock and hand-built lease documents.
- Reachable, no scenario (4, lines 1419, 1428, 1437): a drop of a generation whose generator was never created, for example while add() returned at the disk gate (741). Left out with the disk gate items above.
- Reachable, no scenario (3, lines 674, 2553): a follower that waits past one 30 s status refresh (`AutoEmbeddingMaterializedViewConfig.java:41-42`). The seeded lease document must match what a leader writes, including the encoded `commitInfo` and status map, and that shape has not been confirmed.

#### replication/mongodb/RecyclableReplicationIndexManager.java

136 of 136 branches missed (lines 428-1196). Unreachable in community: the class only manages custom vector engine indexes. `replication/mongodb/ReplicationIndexManagerFactory.java:54-55` picks it only when `isCustomVectorEngineIndex()` is true, and community cannot create such an index (`index/lucene/LuceneIndexFactory.java:629`).

#### replication/mongodb/common/ChangeStreamDocumentUtils.java

114 of 182 branches missed (lines 164, 430-434, 438-441, 518, 535-566, 583-586, 611-667, 691-710, 728-809, 842-860, 875-994, 1023-1067). Includes ChangeStreamBatchMetrics (line 164).

- Unreachable in community (6, lines 430, 434, 583, 586, 857): `forceFullUpdate` is always false. The control knob evaluator defaults to `disabledControlKnobs` (`AutoEmbeddingMaterializedViewConfig.java:63-65,237-238,323-325`) and nothing in src/main calls `setControlKnobEvaluator` (`AutoEmbeddingMaterializedViewConfig.java:318`). One branch of 857.
- Defensive or shadowed (13, lines 535, 842, 843, 875, 876, 938, 978, 983, 985, 990, 994, 1023): lifecycle and OTHER events never reach `getDocumentEvent` (one branch of 535): trailing lifecycle events are trimmed and other non-CRUD events throw first (`replication/mongodb/steadystate/changestream/DecodingExecutorChangeStreamIndexManager.java:435,446-466`). The second branch of 535 and the one at 1023 are the synthetic default javac adds to an exhaustive enum switch. Community rejects dynamic mappings and mappings or filters under `_autoEmbed` on auto-embed indexes (`config/provider/community/embedding/AutoEmbeddingIndexValidator.java:74-125,277-286`), so `enumeratesAllIndexedPaths()` is always true (`embedding/utils/AutoEmbedFieldMappingCreator.java:108-112,328-341`), no passthrough field sits in the MV namespace (842, 843, 875, 876) and the dynamic-is-true outcomes at 938, 978, 983, 985, 990 and 994 (one branch each) cannot occur.
- Reachable, no scenario (41, lines 566, 611-667, 800, 805, 938, 978, 983, 985, 990, 994): partial and full update decisions for an auto-embed index defined on a view (626-664, 938-994, using ViewFieldDependencies). The suite has no view-based auto-embed index; it needs a view with `$addFields`/`$match` plus several update kinds, and whether mongot accepts such a view index was not confirmed.
- Reachable, no scenario (20, lines 880, 899, 901, 904, 911-916): updates on a Search index with an autoEmbed field (899-918), including ANCESTOR_OVERWRITE. Not written; the update paths of a Search autoEmbed field were not verified.
- Reachable, no scenario (11, lines 438, 441, 561, 791, 807, 809): several events for the same document in one batch (441-448, 561-569, 791-811), for example two updates in one transaction. Not written; it was grouped with the change stream decoding items whose expected MV writes were not confirmed.
- Reachable, no scenario (8, lines 691, 708, 709, 710, 728, 730): text and `$unset` updates on a non-view auto-embed index (684-731). `vector.autoembed.replication.text-update` covers one side of 710 only; the `$unset` fallback to a full replace has no scenario.
- Reachable, no scenario (7, lines 164, 541, 542, 549): an UPDATE event without `fullDocument` or without `fullDocument._id`, treated as a delete (541-555). Needs a transformReply edit of a change event, and whether mongot accepts the rewritten event was not confirmed.
- Reachable, no scenario (6, lines 750, 751, 857, 860): a replace event on an auto-embed source collection (746-755, 856-865). Not written; grouped with the decoding items above.
- Reachable, no scenario (1, lines 518): a view event without the metadata namespace field (518-529). Needs a transformReply edit of `fullDocument`, not confirmed.
- Reachable, no scenario (1, lines 1067): an OTHER event inside a batch (1067-1068). Needs a rewritten `operationType`, not confirmed.

#### replication/mongodb/common/ViewFieldDependencies.java

93 of 97 branches missed (lines 143-389, 505-541). Includes RefCollector (lines 505-541).

- Defensive or shadowed (4, lines 144, 149, 154): derivation runs lazily on the first decoded batch (`replication/mongodb/initialsync/BufferlessChangeStreamApplier.java:160-164`), after opening the change stream has already failed on a stage with more than one key, an unknown stage or a non-document body (`ViewPipeline.java:72-75,82,112`). One branch of 154 is the synthetic default of an exhaustive enum switch.
- Reachable, no scenario (89, lines 143-389, 505-541): the class only serves auto-embed indexes defined on a view (`ChangeStreamDocumentUtils.java:927-950`), and the suite has none. A view with `$addFields`, `$match`, `$$ROOT` and `$getField` expressions would reach it; not written because the view-based auto-embed setup and its expected MV writes were not confirmed. The empty-path branch at 541 also needs mongod to accept a view expression that ends in a bare `$` prefix, which was not checked.

#### replication/mongodb/ReplicationIndexManager.java

90 of 242 branches missed (lines 307-340, 371-450, 467-492, 522-530, 548-576, 578-594, 625, 669-689, 737, 749-763, 827-834, 866-895, 950-965, 984, 1058-1203, 1216-1217, 1236, 1302, 1373-1681, 1719).

- Unreachable in community (3, lines 371-372, 578): 371-372 test for a custom vector engine index (`index/lucene/LuceneIndexFactory.java:629`). 578 compares the committed internal database with the resolved one, and community resolves every source database to the fixed `__mdb_internal_search` (`config/provider/community/OnPremMongotBootstrapper.java:1005`, `embedding/mongodb/common/DefaultInternalDatabaseResolver.java:22-24`).
- Unreachable in community (20, lines 482, 576, 669, 689, 749, 834, 895, 1161, 1199, 1203, 1216-1217, 1236, 1535, 1551, 1567): feature flags fixed by the community defaults (`featureflag/FeatureFlags.java:288-308`). SHUT_DOWN_REPLICATION_WHEN_COLLECTION_NOT_FOUND is on, so its off side at 482 and 895 and the retry path it leads to (669, 689, only called from `scheduleInitialSyncRetry`) never run. RESET_STALE_INTERNAL_SEARCH_CHECKPOINT is on by default (`featureflag/Feature.java:99`), so the off side of 576 never runs. RETAIN_FAILED_INITIAL_SYNC_DATA_ON_DISK (749, 834, 1236, 1535, 1551, 1567) and RESYNC_ON_RENAME_AFTER_MISSING_FULL_DOCUMENT (1161, 1199, 1203) are off by default (`featureflag/Feature.java:48,151`). PARALLEL_CHANGE_STREAM_READERS is off by default (`featureflag/Feature.java:102`); the steady-state scenarios that enable it through the test override never resync, so 1216-1217 stay missed.
- Defensive or shadowed (32, lines 307, 492, 522, 548, 594, 625, 763, 866, 877-882, 950, 1080, 1136, 1193, 1302, 1373, 1401, 1481, 1610, 1615, 1653, 1681): every production caller passes `Optional.of(synonymManager)` (307, `replication/mongodb/MongoDbReplicationManager.java:886`). 492, one branch of 763 and one of 1080 are the compiler-generated default of an enum switch whose constants all have a case. IndexCommitUserData factories that set resume info also set the format version (522, 548, `replication/mongodb/common/IndexCommitUserData.java:172-195`). 594, 950 and 1302 are `checkState` failures no caller triggers. 625, 1401, 1481 and 1653 repeat `isShutDown` checks the callers already made under the same monitor (450, 736, 1058). The cause is never absent at 866, 1136 and 1193 (`replication/mongodb/common/InitialSyncException.java:98`, `replication/mongodb/common/SteadyStateException.java:60-67`). The INVALIDATED case of 763, 877-882 and 1373 need BufferlessInitialSyncManager to throw INVALIDATED, which it does only when the resume info type disagrees with `useNaturalOrderScan` (`replication/mongodb/initialsync/BufferlessInitialSyncManager.java:281-288`), and InitialSyncQueue prevents that (`replication/mongodb/initialsync/InitialSyncQueue.java:477,539-543`). Every caller of 1610, 1615 and 1681 passes a throwable and a status with a reason (1517, 1524, 1677).
- Not reproducible from outside (21, lines 339-340, 417, 450, 467, 530, 737, 965, 984, 1058, 1063-1067, 1080, 1438, 1719): 339-340 need init itself to throw. 417 (INITIALIZING), 450, 737, 984, 1058 and the shut-down side of 965 need an index drop or process shutdown in the few milliseconds between two lifecycle executor tasks. 467 needs a committed STALE state; 1063-1067 need a steady-state failure that is not a SteadyStateException, the only way into `staleIndex` with STALE_STATE_TRANSITION on (`featureflag/FeatureFlags.java:295`), so its `isShutDown` check at 1438 is missed too. The DOCS_EXCEEDED case of 1080 needs more than 2,100,000,000 documents (`index/lucene/config/LuceneConfig.java:217`, `config/provider/community/LuceneConfigMapper.java:94`); its SHUT_DOWN case needs a shut-down SteadyStateException while the manager is live (`replication/mongodb/steadystate/SteadyStateManager.java:164`). 530 needs a commit whose `backendIndexVersion` differs from its directory's format version (`index/lucene/directory/IndexDirectoryHelper.java:290-296`), which the suite cannot forge. 1719 is an OutOfMemoryError.
- Reachable, no scenario (6, lines 475, 483): a restart over a committed COLLECTION_NOT_FOUND or INDEX_DROPPED state, read at init (`ReplicationIndexManager.java:475-487`). `initial-sync.real.collection-missing-stays-down-after-restart` aims at 483 but does not reach init this way; the cause was not traced. The INDEX_DROPPED side (475) may not occur in community, because mongod removes the search index with the collection.
- Reachable, no scenario (1, line 965): force merge after initial sync with `-Dmongot.perf.forceMergeMaxNumSegments` passed through `--jvm-flags`. Not written: JVM flag items were left out.
- Reachable, no scenario (2, line 1080): REQUIRES_RESYNC and INVALIDATED in steady state through rewritten invalidate and rename events. Not written: the crafted resume tokens must be accepted by mongod, which is unconfirmed.
- Reachable, no scenario (5, lines 827, 1107-1108, 1121): view pipeline errors on a view index and a QueryRejectedBySettings error. Not written: the recovering status messages are not verified.

#### replication/mongodb/common/EmbeddingIndexingWorkScheduler.java

83 of 188 branches missed (lines 400-604, 661-693, 766-779, 788-824, 960-961, 1001-1045, 1080, 1096, 1190-1240, 1245-1352, 1404, 1419).

- Unreachable in community (20, lines 686, 797, 798, 1205, 1274, 1328, 1331, 1333, 1336, 1337, 1352): EMBEDDING_RETRY_CACHE and AUTO_EMBEDDING_400_SKIP are off by default (`featureflag/dynamic/DynamicFeatureFlags.java:159,196`, not enabled in `featureflag/dynamic/DynamicFeatureFlagRegistry.java:156-163`), so the cache path (1205, 1274-1337) and the skip predicate (one branch of 686) never run. The static lease manager's tenure is always `Long.MAX_VALUE` (`embedding/mongodb/leasing/LeaseManager.java:367-368,398-402`), so INVALID_LEASE (797, 798, 1352) never occurs.
- Defensive or shadowed (19, lines 400, 477, 661, 693, 824, 960, 1080, 1096, 1190, 1240, 1245, 1247, 1248, 1348, 1404, 1419): unregistered models are rejected at index creation (400, `config/provider/community/embedding/AutoEmbeddingIndexValidator.java:186`); the sub-batch path only runs with a bounded budget and a non-zero estimate (zero and unbounded sides of 477 and 1404, 466-468, 1384-1393); `getCause()` never returns the throwable itself (661); the providers throw no checked exceptions (693, AssertionError at 696); an empty batch makes no provider call (824); documents are required before 960 and 1419 (950, 1417-1419, `ChangeStreamDocumentUtils.java:541-555`); 1080 and 1096 are `Check.checkState` failures; Multimap `asMap` holds no empty collections (1190); the Voyage client returns one vector per non-empty input (1240-1248, `embedding/providers/clients/VoyageClient.java:893-902`); MV batches always carry a MaterializedViewGenerationId (one branch of 1348).
- Not reproducible from outside (8, lines 415, 690, 693, 766, 779, 788, 794, 804): metadata removed by an index drop while a batch is queued (415, race); a JVM Error in an embedding future (690, 693); the INITIAL_SYNC_CHANGE_STREAM leg of each priority check (766, 779, 788, 804), which needs the failure to land in the short change stream catch-up phase of an initial sync; an exception other than the four typed ones (794), which only Check failures or executor rejection produce.
- Reachable, no scenario (14, lines 457, 466, 475, 477, 573, 604, 1404): per-batch sub-batching and the global memory budget (457-488, 552-650). Both need a small heap (`-Xmx256m`) so a 1 % budget is smaller than a batch, and the runner does not pass JVM flags.
- Reachable, no scenario (13, lines 661, 684, 685, 686, 772, 775, 779, 824): a transient provider failure that outlives the retry policy (50 retries, `embedding/providers/EmbeddingProviderManager.java:260-268`) and reaches `handleBatchException` (772-783, 824-839). One run takes about 7.5 minutes.
- Reachable, no scenario (4, lines 766, 788): the steady-state legs of the non-transient provider check (766) and of the MV transient-write check (788). `vector.autoembed.initial-sync.batching-error-fails` covers the initial sync leg; in steady state every indexing call must fail while the resync's own calls succeed, which the fake provider's `times` counter cannot separate. A retryable MV write error (code 91 on the MV `update`) was not written.
- Reachable, no scenario (4, lines 1001, 1027, 1045): duplicated-array-element sampling (1038-1046), which only changes metrics.
- Reachable, no scenario (1, lines 961): a filter-only update under a nested root (960-970). Not written; listed with the metrics-only and status items left out.

#### replication/mongodb/initialsync/AutoEmbeddingSortedIdCollectionScanner.java

66 of 132 branches missed (lines 108, 162-208, 232-245, 297-330, 350-368, 426-443, 461, 481-495, 524-536, 551-660, 686, 699, 737, 746, 783-833).

- Unreachable in community (12, lines 245, 595-614, 639): the hash-join path needs AE_RESYNC_HASH_JOIN, off by default (`featureflag/Feature.java:137`).
- Unreachable in community (2, lines 312, 330): the FAIL mode of the id-order tripwire needs AE_RESYNC_ID_ORDER_TRIPWIRE_FAIL_FAST, off by default (`featureflag/Feature.java:131`).
- Defensive or shadowed (2, lines 108, 737): InitialSyncQueue forces an `_id`-order scan for every auto-embedding index, so the check at 108 cannot fail (`replication/mongodb/initialsync/InitialSyncQueue.java:547`). One branch of 737 is the compiler-generated default of a switch over the three DocumentEvent types (`index/DocumentEvent.java:18-22`).
- Reachable, no scenario (21, lines 162-208): string and symbol `_id`s compared under a non-simple source collation. Not written: needs a collated source collection plus a resync with renamed ids, many steps.
- Reachable, no scenario (10, lines 439, 443, 461, 495, 532, 536, 560, 699, 737, 746): resync merge variants against a populated materialized view (source documents deleted, so surplus MV documents and DELETE events, and mixed insert and update windows). `vector.autoembed.steady.history-lost-resyncs-without-re-embedding` covers the matched case only. Not written: the variants need many steps.
- Reachable, no scenario (6, lines 232, 368, 783, 789): multi-batch source scans, where later MV windows use `$gt` (`AutoEmbeddingSortedIdCollectionScanner.java:779-797`). Not written: the exact MV `find` window shapes were not traced.
- Reachable, no scenario (5, lines 426, 481, 524, 551, 833): an auto-embedding index on a view, and a source document without its metadata namespace. Not written: needs the keyTemplate hook.
- Reachable, no scenario (8, lines 297, 312, 328, 330, 350, 660, 686): the id-order tripwire in REPORT mode and the classification shadow mismatch, by swapping two documents in a source scan reply during a resync. Not written: needs many steps.

#### replication/mongodb/autoembedding/StaleLeaseGarbageCollector.java

60 of 60 branches missed (lines 152-438).

- Unreachable in community (2, lines 165, 222): the MV_GC_ENABLED-off and MV_GC_DELETION_ENABLED-off sides; both flags are seeded on (`featureflag/dynamic/DynamicFeatureFlagRegistry.java:156-160`).
- Reachable, no scenario (58, lines 152-438): the first sweep is delayed by `max(staleLeaseScanIntervalMs, staleLeaseMarkGracePeriodMs)` (137-139), 30 minutes in community because the mapper passes Optional.empty for both (`config/provider/community/AutoEmbeddingMaterializedViewConfigMapper.java:41-70`, `AutoEmbeddingMaterializedViewConfig.java:45-47`). Not written because of the 30-minute wall clock and the hand-built lease documents it needs.

#### replication/mongodb/steadystate/changestream/ChangeStreamActivityObserver.java

50 of 50 branches missed (lines 250-463). Unreachable in community: the observer is built only when the static flag changeStreamActivityObserver is on (`replication/mongodb/MongoDbReplicationManager.java:348-349`), off by default (`featureflag/Feature.java:101`).

#### replication/mongodb/common/ConcurrentBatchSchedulerQueue.java

46 of 46 branches missed (lines 92-214). Unreachable in community: the queue is only built when `expectedConcurrentScanBatchesPerIndex > 1` (`IndexingWorkScheduler.java:120-121`), which needs parallel natural-order scan (`replication/mongodb/MongoDbReplicationManager.java:357-360`); community leaves it off (`config/provider/community/InitialSyncConfigMapper.java:29-37`).

#### replication/mongodb/initialsync/ParallelCollectionScanDispatcher.java

42 of 42 branches missed (lines 111-321). Unreachable in community: parallel natural-order scan (`config/provider/community/InitialSyncConfigMapper.java:29-37`). Created only by ParallelCollectionScanSession (`replication/mongodb/initialsync/ParallelCollectionScanSession.java:76`).

#### replication/mongodb/initialsync/InitialSyncQueue.java

36 of 78 branches missed (lines 477-500, 518-526, 564-679, 859-908, 998-1007).

- Unreachable in community (11, lines 998-1007): InitialSyncDispatcher code for avoidNaturalOrderScanSyncSourceChangeResync, which community leaves false (`config/provider/community/InitialSyncConfigMapper.java:29-37`, `replication/mongodb/initialsync/config/InitialSyncConfig.java:195`).
- Defensive or shadowed (14, lines 477, 518, 524, 526, 603, 616, 623, 864, 908): 477 is shadowed by `replication/mongodb/ReplicationIndexManager.java:636`. 518 and 864 are dead: `InitialSyncPauseState.updatePausedIndexIds` has no caller (`replication/mongodb/initialsync/InitialSyncPauseState.java:14`). 524, 526, 616 and the in-queue-and-in-progress case of 623 are invariants the queue lock keeps (`InitialSyncQueue.java:851-907`). 603 and 908 are compiler-generated try-with-resources branches for a LockGuard close that throws; close only unlocks (`util/concurrent/LockGuard.java:74-75`).
- Not reproducible from outside (4, lines 500, 635, 679): enqueue after the queue shut down, cancel after the entry left inProgress but before the state changed, and hasEntry finding the old generation still queued or in progress (2 of 4 at 679).
- Reachable, no scenario (4, lines 623, 630, 859): cancel of a queued entry and the dispatcher skipping it. `initial-sync.queue.cancel-while-queued` targets these branches and passes, but the report shows them missed, so the drop in that run did not reach `cancel` while the entry was queued; not traced further.
- Reachable, no scenario (1, line 564): the embedding initial sync limit being hit (`InitialSyncQueue.java:562-575`). Not written: needs version-1 vector indexes with `type: text` fields.
- Reachable, no scenario (2, line 679): hasEntry after an auto-embedding generator replacement (`replication/mongodb/autoembedding/MaterializedViewManager.java:1801-1806`). `vector.autoembed.update.filter-only-keeps-mv` does not reach it; which definition update keeps the generation id with a higher version is not confirmed.

#### replication/mongodb/steadystate/changestream/CollectionRoster.java

36 of 36 branches missed (lines 62-194). Unreachable in community: created only by ChangeStreamActivityObserver (`replication/mongodb/steadystate/changestream/ChangeStreamActivityObserver.java:200`), whose flag is off by default (`featureflag/Feature.java:101`).

#### replication/mongodb/common/PartitionedChangeStreamClient.java

35 of 92 branches missed (lines 157, 174-231, 326-337, 358-363, 396, 415-423, 467, 495, 518, 670-697, 757, 772-811). Includes Reader (lines 670-811). The class runs only with PARALLEL_CHANGE_STREAM_READERS, which is off by default (`featureflag/Feature.java:102`, `replication/mongodb/ReplicationIndexManager.java:1216`); the suite turns it on with the test override.

- Unreachable in community (12, lines 157, 415, 670, 688, 689, 694, 697, 757): partitionCount is always the default of 3 (157, `MongoDbReplicationConfig.java:69,363`, `config/provider/community/MongoDbReplicationConfigMapper.java:64-83`). The rest needs the flag: a non-last partition whose lifecycle batch starts with documents (415), reader pacing pauses once a reader is 60 s ahead (670-697) and a fetch that fails with an Exception (757). With the override these are reachable, but need delayed getMore replies of 1 to 75 s per partition.
- Defensive or shadowed (9, lines 174, 178, 228, 229, 231, 396, 811): reader creation does no I/O and the token was parsed before `resume` (174, 178; `ChangeStreamMongoCursorClient.java:159`, `replication/mongodb/steadystate/changestream/ChangeStreamMongoClientFactory.java:294-299`); the constructor always gets the 60 s `DEFAULT_MAX_OPTIME_GAP` and a non-empty list (228-231, 66, 170); the caller stops after the lifecycle batch (396, `DecodingExecutorChangeStreamIndexManager.java:183-184`); `Reader.close` is guarded by `closed.getAndSet` (811, 518-523).
- Not reproducible from outside (14, lines 326, 337, 358, 363, 423, 467, 495, 518, 757, 772, 787, 803): `getNext` concurrent with `close()`, executor rejection during shutdown or a second `close()` (326, 337, 358, 363, 423, 495, 518, 803); a JVM Error inside a fetch (757); a fetch that ends in `rename` with the `invalidate` in the next reply (467, 772, 787), which depends on where mongod cuts a batch.

#### replication/mongodb/initialsync/BufferlessInitialSyncManager.java

35 of 64 branches missed (lines 137-143, 253-259, 281, 283, 338-382, 392-452, 514-722).

- Unreachable in community (21, lines 253-259, 382, 392, 514, 534-576): parallel natural-order scan, off in community (`config/provider/community/InitialSyncConfigMapper.java:29-37`, `replication/mongodb/initialsync/config/InitialSyncConfig.java:196`).
- Defensive or shadowed (3, lines 281, 283, 338): an `_id`-order resume always runs with natural order off (`replication/mongodb/initialsync/InitialSyncQueue.java:541-543`); a natural-order token without natural order support is dropped earlier (`replication/mongodb/ReplicationIndexManager.java:636`); the driver never returns a null error code name, so the "unknown" arm at 338 never runs (driver `MongoCommandException.java:50,105-106`).
- Not reproducible from outside (8, lines 139, 141, 143, 426, 452, 722): the 1GB_5GB, 5GB_10GB and gt_10GB size buckets need syncs of 1 GB or more; 426 and 452 need a sync that finishes in under 1 ms; the INVALID_LEASE side of 722 needs the lease tenure to end between the last batch and the first commit (`replication/mongodb/autoembedding/TenureFencedMaterializedViewDocumentIndexer.java:177-186`).
- Reachable, no scenario (3, lines 137, 139, 722): the 100MB_1GB size bucket (metrics only, no scenario syncs 100 MB), and a FENCING_REJECTION on the first commit by raising the lease version during a delayed scan. Not written: the lease edit has to land inside the delay window, which is timing-dependent.

#### replication/mongodb/initialsync/InitialSyncPartitionPlanner.java

30 of 30 branches missed (lines 147-354). Unreachable in community: parallel natural-order scan, invoked only after the parallel check at `replication/mongodb/initialsync/BufferlessInitialSyncManager.java:534` (`config/provider/community/InitialSyncConfigMapper.java:29-37`).

#### replication/mongodb/autoembedding/MaterializedViewGenerator.java

29 of 56 branches missed (lines 155-316, 406, 432-465, 493).

- Unreachable in community (8, lines 243, 291, 297, 298, 432): static lease manager only (`config/provider/community/OnPremMongotBootstrapper.java:1006-1012`), so `becomeLeaderAfterReacquiringLease` is never used (`MaterializedViewManager.java:1273-1276`) and the reacquire branches are dead; no fencing handler is set (432) because `supportsFencingRecovery` is false (`embedding/mongodb/leasing/LeaseManager.java:459-461`, `MaterializedViewManager.java:1212`).
- Defensive or shadowed (2, lines 155, 240): the indexer is always a TenureFencedMaterializedViewDocumentIndexer (155, `MaterializedViewGeneratorFactory.java:140-142`); becomeLeader on a generator that is already leader (one branch of 240), which the static manager calls once per generator (`MaterializedViewManager.java:896-897`).
- Not reproducible from outside (10, lines 240, 284, 293, 316, 461, 465): shutdown landing between becomeLeader and init (240, 284, 293), a second shutdown call (316), and a commit rejected because this generator's own shutdown raced in (461, 465; comment at 445-452).
- Reachable, no scenario (4, lines 222, 406): the collection-missing retirement (222), which needs a fault that hits only the initial sync's `listCollections` (see MaterializedViewManager); a fencing rejection during initial sync (406). `vector.autoembed.steady.mv-write-fencing-resyncs-in-place` covers the steady-state case only; the initial sync variant was not written.
- Reachable, no scenario (3, lines 493): CappedPositionLost (136) and BSONObjectTooLarge causes of a steady-state resync (`Errors.java:140-145`, `SteadyStateException.java:168-175`). `vector.autoembed.steady.history-lost-resyncs-without-re-embedding` covers code 286 only.
- Reachable, no scenario (2, lines 259, 308): init failure and a terminal state from commit data, by editing the lease `commitInfo` while mongot is stopped (`ReplicationIndexManager.java:461-470,1728-1731`). Not confirmed: the leader may read the lease before the edit takes effect.

#### replication/mongodb/common/MongoDocumentLookupClient.java

24 of 24 branches missed (lines 113-293). Defensive or shadowed: no class in src/main references MongoDocumentLookupClient.

#### replication/mongodb/common/PartitionPlanningMongoClient.java

24 of 24 branches missed (lines 121-197). Unreachable in community: parallel natural-order initial sync, see "Code that community cannot run" (`config/provider/community/InitialSyncConfigMapper.java:29-37`).

#### replication/mongodb/initialsync/ParallelCollectionScanner.java

24 of 24 branches missed (lines 130-381). Unreachable in community: parallel natural-order scan, created only by ParallelCollectionScanSession (`replication/mongodb/initialsync/ParallelCollectionScanSession.java:104`, `config/provider/community/InitialSyncConfigMapper.java:29-37`).

#### replication/mongodb/common/SchedulerQueue.java

23 of 56 branches missed (lines 98-197, 231, 284-288, 337, 385-442, 452-463). Includes IndexBatches and SchedulerBatch.

- Unreachable in community (7, lines 385, 393, 394, 429): `peekHead`, `hasCancelledAttempt` and `requireIncreasingSequence == false` are only used by ConcurrentBatchSchedulerQueue (380-395, `ConcurrentBatchSchedulerQueue.java:73`), which community never builds.
- Defensive or shadowed (12, lines 98, 196, 284, 288, 337, 428, 430, 436, 442, 461): every caller passes an attempt id (196, `replication/mongodb/initialsync/InitialSyncContext.java:304,314`); 284, 288, 428, 430 and 442 are `checkState` failures; empty IndexBatches are removed (295-299), so 337, 436 and 461 cannot see one; sequence numbers come from one counter (93); `elapsed()` is called once per batch (98, `IndexingWorkScheduler.java:190`, `DecodingWorkScheduler.java:144`).
- Not reproducible from outside (3, lines 197, 231, 452): a batch added after `cancel` recorded its attempt (197, 322-330), and `cancel` emptying an IndexBatches between `take()` and the synchronized block (231, 452).
- Reachable, no scenario (1, lines 463): batches of different priority waiting at the same moment. Whether both priorities are queued together depends on load.

#### replication/mongodb/steadystate/changestream/ChangeStreamManager.java

23 of 58 branches missed (lines 170-195, 391, 454-491, 547-627, 666-738).

- Unreachable in community (5, lines 170, 454, 547): community passes Optional.empty for enableSteadyStateChangeStreamProjection and the MV path forces true (`config/provider/community/MongoDbReplicationConfigMapper.java:64-83`, `replication/mongodb/autoembedding/MaterializedViewGeneratorFactory.java:307`); steadyStateSchedulingMethod stays TOP_K_WORST_LAG, so the FIFO and OPTIME_LAG arms never run (`replication/mongodb/common/MongoDbReplicationConfig.java:62-63,352-353`).
- Unreachable in community (7, lines 195, 666, 708, 710, 719): activity observer code, gated by changeStreamActivityObserver, off by default (`featureflag/Feature.java:101`).
- Unreachable in community (4, lines 187, 391, 470, 491): the off side of LIFECYCLE_ATTRIBUTION_METRICS, on by default (`featureflag/Feature.java:86`).
- Defensive or shadowed (6, lines 623, 710, 728, 738): the duplicate-add `checkState`, the `observer == null` arm (both maps are updated together under one lock, 670-673), and two `@TestOnly` accessors.
- Not reproducible from outside (1, line 627): add after shutdown.

#### replication/mongodb/common/Projection.java

19 of 57 branches missed (lines 123, 133-195, 211-228, 258, 270-307). Includes IndexDefinitionProjectionBuilder.

- Unreachable in community (3, lines 139, 142): an `indexNamespace` makes the index a custom vector engine index (`index/definition/VectorIndexDefinition.java:146-150`), which community refuses to create (`index/lucene/LuceneIndexFactory.java:625-631`).
- Defensive or shadowed (1, lines 150): synthetic default of an exhaustive enum switch.
- Reachable, no scenario (15, lines 123, 133, 190, 195, 211, 227, 228, 258, 270, 291, 307): definition shapes that change or drop the initial-sync `$project`: an empty static mapping (123), filter paths `$tenant` or `meta.$x` (133, 211), storedSource exclusions (190, 195), malformed storedSource paths (227, 228), field names `"a.b"`, `"$a"` or `""` (258, 291), a field with both document and string types (270), and an ancestor already projected (307). Not written; whether the definition parser accepts the malformed names and paths was not checked.

#### replication/mongodb/MongoDbReplicationManager.java

18 of 34 branches missed (lines 332-623, 720-867, 902).

- Unreachable in community (5, lines 343, 359, 720, 772): LIFECYCLE_ATTRIBUTION_METRICS is on by default (343, `featureflag/Feature.java:86`); parallel natural-order scan is off (359, `config/provider/community/InitialSyncConfigMapper.java:29-37`); the bootstrapper never sets `mongodUris` (720, 772, `config/provider/community/OnPremMongotBootstrapper.java:516-523`).
- Defensive or shadowed (9, lines 332, 546, 623, 854, 867): an empty sync source config builds the no-op manager instead (332, 623, `config/provider/CommonUtils.java:111-116`); the overload holding 546 is `@VisibleForTesting` with no production caller; `isInitialized` (854) has no caller; 867 guards a double add that IndexActions already rejects (`config/manager/IndexActions.java:103-113`).
- Not reproducible from outside (2, lines 859, 902): an add or drop racing process shutdown.
- Reachable, no scenario (2, lines 413, 738): a sharded sync source. Not written: needs faked sharded topology replies.

#### replication/mongodb/SessionFencedDocumentIndexer.java

18 of 18 branches missed (lines 104-190). Unreachable in community: its only constructor call is in RecyclableReplicationIndexManager (`replication/mongodb/RecyclableReplicationIndexManager.java:1257`), which community never creates (`index/lucene/LuceneIndexFactory.java:629`).

#### replication/mongodb/steadystate/changestream/OptimeLagPriorityStrategy.java

18 of 18 branches missed (lines 33-94). Unreachable in community: built only for SteadyStateSchedulingMethod.OPTIME_LAG (`replication/mongodb/steadystate/changestream/ChangeStreamManager.java:548-550`), and community never sets the method, so it stays TOP_K_WORST_LAG (`config/provider/community/MongoDbReplicationConfigMapper.java:64-83`, `replication/mongodb/common/MongoDbReplicationConfig.java:62-63,352-353`).

#### replication/mongodb/synonyms/SynonymMappingManager.java

18 of 51 branches missed (lines 142, 187, 227-302, 359, 381-426).

- Defensive or shadowed (7, lines 232, 381-382, 403, 406): the AssertionError and default arms at 232 are guarded by the `isTerminated` check at 227; every caller of 381-382 is synchronized and checks `isTerminated` first or runs while the state is live; the default of the switch at 403; an INVALID result without a high-water mark at 406, because a scan reply without operationTime fails to parse (`util/mongodb/serialization/FindCommandResponseProxy.java:41`).
- Not reproducible from outside (5, lines 142, 187, 227, 273, 391): init failing or running after shutdown, a queued scan dequeued after shutdown, shutdown while INITIALIZING, and a non-SynonymSyncException from the sync, which `wrapIfThrows` only lets through for internal errors (`replication/mongodb/common/SynonymSyncException.java:158-200`).
- Reachable, no scenario (6, lines 246, 302, 359, 403, 426): a scheduled change stream or scan result arriving after the mapping was dropped (246, 302), a FAILED mapping (359 and the FAILED arm of 403), a sync stopped by mongot shutdown (SHUTDOWN arm of 403), and DROPPED with a high-water mark (426). Not written: timing-dependent or the expected outcome is unverified (synonym regex budget, SIGTERM during a sync).

#### replication/mongodb/MongoDbNoOpReplicationManager.java

17 of 28 branches missed (lines 80-95, 176-204, 247-248).

- Unreachable in community (1, line 80): the bootstrapper always builds a sync source config (`config/provider/community/OnPremMongotBootstrapper.java:516-523`).
- Unreachable in community (2, lines 95, 197): the off sides of LIFECYCLE_ATTRIBUTION_METRICS (`featureflag/Feature.java:86`) and SHUT_DOWN_REPLICATION_WHEN_COLLECTION_NOT_FOUND, both on in community (`featureflag/FeatureFlags.java:298`).
- Defensive or shadowed (6, lines 247-248): `isInitialized` has no caller.
- Not reproducible from outside (1, line 176): needs a committed STALE state (see ReplicationIndexManager 467).
- Reachable, no scenario (6, lines 192, 198): restart under the no-op manager over a committed DOES_NOT_EXIST state; blocked by the same untraced problem as ReplicationIndexManager 475 and 483.
- Reachable, no scenario (1, line 204): restart under the no-op manager over committed initial sync resume info (kill mid-scan). Not written: depends on a commit landing before the kill.

#### replication/mongodb/common/AutoEmbeddingMaterializedViewConfig.java

17 of 30 branches missed (lines 460-957, 982).

- Unreachable in community (13, lines 503, 509, 542, 567, 568, 578, 582, 631, 982): the community mapper passes Optional.empty for the backoff, socket timeout, stale lease and interval settings (`config/provider/community/AutoEmbeddingMaterializedViewConfigMapper.java:59-70`), so only the positive defaults reach these checks. `getPerBatchMemoryBudgetBytes` (982) has no caller (`IndexingWorkSchedulerFactory.java:219-222`).
- Defensive or shadowed (2, lines 957): the community parser already rejects heap percents outside 1 to 100 (`config/provider/community/CommunityAutoEmbeddingConfig.java:182-205`).
- Measurement limit (2, lines 460, 481): Crash halt. `process.config.mat-view-writer-max-connections-above-16` and `process.config.embedding-provider-rps-limit-above-100` reach the failing `checkArg` at startup, and bootstrap failure goes through `Crash.because("failed to bootstrap")` (`community/MongotCommunity.java:83`), so their coverage is never written.

#### replication/mongodb/common/FragmentBuffer.java

17 of 44 branches missed (lines 64-90, 105-122, 161-185, 196-205).

- Defensive or shadowed (3, lines 176, 185, 205): `currentEventOpTime` is set and cleared with the fragment list (99-103, 147-151); `reassemble` only follows an added fragment (130-133); `_id` is always put at 202.
- Reachable, no scenario (14, lines 64, 78, 90, 105, 112, 122, 161, 176, 196, 205): malformed or mismatched split-event fragments, by rewriting `splitEvent` or `_id` in a getMore reply. Whether mongot accepts the rewritten events was not confirmed.

#### replication/mongodb/common/ResumeTokenUtils.java

17 of 46 branches missed (lines 84-109, 123-125, 131-161).

- Unreachable in community (15, lines 84, 85, 92, 93, 99, 106, 109, 123, 124, 125, 131, 139, 141): `tryParseResumeTokenPrefix` and the BY_STREAM_POSITION comparison only run to pick a partitioned resume policy (`replication/mongodb/steadystate/changestream/ChangeStreamMongoClientFactory.java:294-298`), which needs PARALLEL_CHANGE_STREAM_READERS, off by default (`featureflag/Feature.java:102`). These are the rejection sides for malformed tokens; with the override they need a rewritten committed token and a restart.
- Reachable, no scenario (2, lines 160, 161): a malformed `postBatchResumeToken` in a change stream reply. The driver's behavior on the rewritten reply is unconfirmed.

#### replication/mongodb/initialsync/BufferlessChangeStreamApplier.java

17 of 44 branches missed (lines 262-295, 337-398, 496, 515-601).

- Unreachable in community (3, lines 295, 398, 591): matchCollectionUuidForUpdateLookup is always true (`replication/mongodb/common/CommonReplicationConfig.java:85`, `config/provider/community/MongoDbReplicationConfigMapper.java:39`); 398 needs a parallel natural-order resume state; 591 needs avoidNaturalOrderScanSyncSourceChangeResync, false in community (`config/provider/community/InitialSyncConfigMapper.java:29-37`).
- Not reproducible from outside (5, lines 359-360, 581): the change stream has to end a catch-up phase more than changeStreamLagTime (1 minute) behind the cluster time, or hit the 5 minute catch-up timeout (`replication/mongodb/initialsync/config/InitialSyncConfig.java:109,112`), which depends on mongod falling behind a write backlog.
- Reachable, no scenario (9, lines 262, 337, 496, 515, 601): a second scan window, shutdown inside the catch-up loop, and drop, rename, unknown and invalidate events on the initial-sync change stream. Not written: five-minute windows or timing-dependent shutdown.

#### replication/mongodb/initialsync/CollationUtils.java

17 of 26 branches missed (lines 35-112).

- Defensive or shadowed (1, line 35): the only caller passes the collation through `Optional.flatMap`, which never hands over null (`replication/mongodb/initialsync/AutoEmbeddingSortedIdCollectionScanner.java:142`).
- Reachable, no scenario (16, lines 39-112): auto-embedding indexes on source collections with other collation options (caseLevel, caseFirst, normalization, alternate) or a rewritten listCollections reply. Not written: collation option variants, not attempted.

#### replication/mongodb/common/PartitionResumeInfo.java

16 of 16 branches missed (lines 109-120). Unreachable in community: per-partition resume state of parallel natural-order initial sync (`config/provider/community/InitialSyncConfigMapper.java:29-37`).

#### replication/mongodb/common/StaleStateInfo.java

16 of 16 branches missed (lines 165-189).

- Defensive or shadowed (14, lines 178-189): `equals`, which no code in src/main calls.
- Defensive or shadowed (1, lines 165): a stored record with an empty message; every writer sets one (83-84, `replication/mongodb/ReplicationIndexManager.java:1443-1450`).
- Reachable, no scenario (1, lines 165): an index made STALE by an unexpected steady-state error (`replication/mongodb/ReplicationIndexManager.java:1062-1066`), for example through a malformed change event. The driver's behavior on the rewritten reply is unconfirmed.

#### replication/mongodb/synonyms/SynonymManager.java

15 of 26 branches missed (lines 256-314, 373-388).

- Defensive or shadowed (4, lines 262, 264, 289): `checkState` calls asserting a mapping is enqueued or cancelled once.
- Not reproducible from outside (1, line 256): enqueue after the manager shut down.
- Not reproducible from outside (2, line 388): the shutdown interrupt landing while the dispatcher waits for `queueLock` instead of in the queue take.
- Reachable, no scenario (8, lines 293-314, 373): cancel of a mapping whose sync is queued or in progress, and the dispatcher skipping a cancelled request. `steady-state.synonyms.scan-transient-backoff-then-drop` only cancels a mapping with nothing queued. Not written: timing-dependent.

#### replication/mongodb/common/BufferlessParallelNaturalOrderInitialSyncResumeInfo.java

14 of 14 branches missed (lines 136-147). Unreachable in community: resume state of parallel natural-order initial sync (`config/provider/community/InitialSyncConfigMapper.java:29-37`).

#### replication/mongodb/common/SynonymSyncException.java

14 of 22 branches missed (lines 129-133, 190-230).

- Defensive or shadowed (6, lines 133, 190, 198, 204): a Throwable that is neither Error nor Exception (133); UNKNOWN_MAPPING and MAPPING_NOT_READY only come from query-time registry lookups (190, `index/lucene/synonym/LuceneSynonymRegistry.java:154,159`); the outer operation time is always empty here (198, 112, 150); the callables throw only the types caught above (204).
- Not reproducible from outside (2, lines 129, 190): a JVM Error in a synonym future (129); an IOException from Lucene's in-memory FST build (BUILD_ERROR at 190, `index/lucene/synonym/LuceneSynonymMapBuilder.java:82-86`).
- Reachable, no scenario (6, lines 226, 230): a synonym scan error that arrives after the mapping manager shut down. It depends on a held reply arriving after the drop completes, which is timing-dependent.

#### replication/mongodb/common/BufferlessNaturalOrderInitialSyncResumeInfo.java

12 of 12 branches missed (lines 92-102). Defensive or shadowed: `equals`, with no caller in src/main.

#### replication/mongodb/common/IndexStateInfo.java

12 of 12 branches missed (lines 63-76).

- Defensive or shadowed (8, lines 69, 72, 76): `equals`, with no caller in src/main.
- Reachable, no scenario (4, lines 63, 64): a restart that reads back a committed IndexStateInfo while the dropped index is still in the catalog (`replication/mongodb/ReplicationIndexManager.java:474-488`); DroppedCollectionIndexCleaner normally removes the entry first (`config/provider/community/DroppedCollectionIndexCleaner.java:189`). `initial-sync.real.collection-missing-stays-down-after-restart` targets this and does not reach it; a variant that faults the catalog delete was not written.

#### replication/mongodb/common/SourceCollectionCountUpdater.java

11 of 16 branches missed (lines 102-214).

- Unreachable in community (1, lines 102): FORCE_DISABLE_SOURCE_COLLECTION_COUNT_UPDATER is off by default (`featureflag/FeatureFlags.java:288-308`).
- Defensive or shadowed (1, lines 163): a RuntimeException from the gauge setter on an open index; `fetchCount` catches its own errors (188-200).
- Not reproducible from outside (2, lines 138, 163): an index that closes between the catalog read and the metric update.
- Reachable, no scenario (7, lines 150, 210, 213, 214): the updater first runs 5 minutes after start (41, 44); a scenario would need a `$match` view index and an auto-embed index alive past that point. Not written because of the wait.

#### replication/mongodb/common/BufferlessIdOrderInitialSyncResumeInfo.java

10 of 10 branches missed (lines 74-82). Defensive or shadowed: `equals`, with no caller in src/main.

#### replication/mongodb/common/HeuristicChangeStreamModeSelector.java

10 of 24 branches missed (lines 152, 194-195, 226, 249, 290). Includes Refresher and ModeSelectionContext.

- Not reproducible from outside (2, lines 152, 249): a shutdown signal while the refresher iterates (152); a sample that comes back empty for a collection collStats just counted at 10,000 or more documents (one branch of 249, 116, 206-208).
- Reachable, no scenario (8, lines 194, 195, 226, 249, 290): a view with `$match` and a static mapping (194-195), a large collection where projection saves less than 8x (226, 249), and an auto-embed index with an empty regular-query projection (290). Not written; grouped with the change stream decoding items whose setups were not confirmed.

#### replication/mongodb/initialsync/InitialSyncPartitionPlan.java

10 of 10 branches missed (lines 39-82). Unreachable in community: PartitionRange and PartitionedResult are built only by InitialSyncPartitionPlanner for the parallel natural-order scan (`config/provider/community/InitialSyncConfigMapper.java:29-37`).

#### replication/mongodb/steadystate/changestream/ChangeStreamIndexManager.java

10 of 40 branches missed (lines 249, 365-403, 410-414).

- Defensive or shadowed (2, lines 396, 410): a CompletionException without a cause, and a ChangeStreamEventCheckException without a cause, whose only constructor takes one (`replication/mongodb/common/ChangeStreamDocumentUtils.java:1041-1047`).
- Not reproducible from outside (5, lines 396, 403, 410, 414): a non-CompletionException at 396, a thread interrupt inside the regex budget (403, `util/regex/RegexBudget.java:50-53`), a ChangeStreamEventCheckException raised in the indexing stage (410), and the docs limit (414), fixed at `LuceneConfig.MAX_DOCS_LIMIT` (`config/provider/community/LuceneConfigMapper.java:94`).
- Reachable, no scenario (3, lines 249, 365, 400): a batch without `$clusterTime`, an event other than INVALIDATE after RENAME (needs a rewritten reply), and a regex budget overrun while indexing. Not written: rewritten change events whose acceptance is unconfirmed, and unverified catastrophic-regex timing.

#### replication/mongodb/common/ChangeStreamThrottlingRetry.java

9 of 16 branches missed (lines 86-115).

- Unreachable in community (8, lines 86, 100, 101, 103): RETRY_THROTTLED_GETMORE_ON_SAME_CURSOR is off by default (`featureflag/Feature.java:104`, `replication/mongodb/MongoDbReplicationManager.java:819`). The suite turns it on through the test override in one scenario (05-steady-state.yaml:1839), which covers a single retry; exhausting the budget, a non-throttling error and the stop condition have no scenario.
- Not reproducible from outside (1, lines 115): the owner stopping during a sleep of at most 100 ms between retries (38).

#### replication/mongodb/common/InitialSyncException.java

9 of 58 branches missed (lines 140-165, 191, 196, 220, 301).

- Defensive or shadowed (3, lines 165, 220, 301): a Throwable that is neither Error nor Exception (165); a checked exception from a callable (220); a MongoCommandException with a null message, which the driver builds from the reply (301).
- Not reproducible from outside (1, lines 161): a JVM Error in an initial sync future.
- Reachable, no scenario (2, lines 140, 141): an error that reaches the handler after the index manager shut down (`replication/mongodb/ReplicationIndexManager.java:735-737`). It depends on a held reply arriving after the drop completes, which is timing-dependent.
- Reachable, no scenario (1, lines 191): a MongoSecurityException during initial sync (RESUMABLE_TRANSIENT), for example a failed re-authentication after the connection closes mid-scan. Not written (estimated medium effort).
- Reachable, no scenario (1, lines 196): BSONObjectTooLarge outside the scan phase (`replication/mongodb/initialsync/DefaultInitialSyncMongoClient.java:176-188`). It needs a fault on `listCollections`, which the MV resolver and config updater also send, so a counted fault can be consumed by the wrong component.
- Reachable, no scenario (1, lines 220): a RuntimeException from the namespace lookup, see DefaultNamespaceResolver.java. The resulting index status was not determined.

#### replication/mongodb/common/MongoExceptionUtils.java

9 of 34 branches missed (lines 33-78).

- Unreachable in community (3, lines 60, 61): the cause-chain `isThrottling` is only called by ChangeStreamThrottlingRetry (`ChangeStreamThrottlingRetry.java:100`), behind RETRY_THROTTLED_GETMORE_ON_SAME_CURSOR, off by default (`featureflag/Feature.java:104`).
- Defensive or shadowed (2, lines 60, 78): the cause-depth guards; driver and mongot exception chains are far shorter than 16 (20).
- Not reproducible from outside (2, lines 46): MongoConfigurationException comes from SRV/TXT DNS resolution and MongoServerUnavailableException from the driver dropping a server during a topology change.
- Reachable, no scenario (2, lines 33, 46): a retryable client exception such as MongoTimeoutException (33, after the 30 s server selection timeout) or MongoSecurityException (46). Not written (estimated small to medium effort).

#### replication/mongodb/steadystate/changestream/DecodingExecutorChangeStreamIndexManager.java

9 of 43 branches missed (lines 169-192, 320-400, 448, 503-510).

- Defensive or shadowed (1, line 400): a tracker always has a partitioned batch, because it is created exactly when the index is eligible for parallel readers (`replication/mongodb/steadystate/changestream/ChangeStreamManager.java:645-648`).
- Not reproducible from outside (5, lines 169, 192, 320, 364, 503): a batch or indexing step after the lifecycle failed, `failLifecycle` called twice, and batch boundaries between RENAME or DROP and the INVALIDATE that follows, which mongod chooses.
- Reachable, no scenario (3, lines 448, 510): a DROP or unknown operation type that is not one of the last two events, and a RENAME without `to`, by rewriting a getMore reply. Not written: acceptance of the rewritten events by mongot is unconfirmed.

#### replication/mongodb/steadystate/changestream/SyncChangeStreamDispatcher.java

9 of 28 branches missed (lines 205-261, 318-369, 429).

- Unreachable in community (2, line 205): the stop condition of the throttled getMore retry needs retryThrottledGetMoreOnSameCursor, off by default (`featureflag/Feature.java:104`).
- Defensive or shadowed (4, lines 318, 369, 429): the fullness is set on the decoding thread before indexing completes (`replication/mongodb/steadystate/changestream/DecodingExecutorChangeStreamIndexManager.java:220`); an ExecutionException always has a cause; 429 is a `@TestOnly` accessor.
- Not reproducible from outside (2, lines 205, 330): `manager == null` right after the client is created, and the dispatcher shutdown flag winning over the index shutdown.
- Reachable, no scenario (1, line 261): a queued getMore task drained after shutdown. Not written: depends on load and SIGTERM timing.

#### replication/mongodb/steadystate/changestream/TopKWorstLagPriorityStrategy.java

9 of 10 branches missed (lines 48-81).

- Defensive or shadowed (1, line 48): the ratio is fixed at 1 and checked positive first (`replication/mongodb/common/MongoDbReplicationConfig.java:53,360`).
- Unreachable in community (8, lines 75-81): computePreferredSet runs only under enableChangeStreamPriorityScheduling, off by default (`featureflag/Feature.java:100`), and only once an index lags 60 s or more (`replication/mongodb/steadystate/changestream/RecomputingLagPriorityStrategy.java:173`). `steady-state.scheduling.priority-scheduling-progress` enables the flag through the test override but never builds such a lag.

#### replication/mongodb/autoembedding/MaterializedViewStatusUpdater.java

8 of 18 branches missed (lines 90-105, 147-155).

- Unreachable in community (1, lines 147): the resolver client is always present (`config/provider/community/OnPremMongotBootstrapper.java:1000-1004`, `embedding/mongodb/common/AutoEmbeddingMongoClient.java:96`).
- Not reproducible from outside (2, lines 94, 155): a generator that became leader between the snapshot and the check, and an index closed meanwhile.
- Reachable, no scenario (5, lines 90, 94, 105): the follower status copy (94-112) and the retired skip (90). See MaterializedViewManager.java: the follower lease document shape is unconfirmed and retirement needs a `listCollections` fault that only the initial sync consumes.

#### replication/mongodb/common/AggregateCommandCollectionScanMongoClient.java

8 of 30 branches missed (lines 95, 121, 127, 133-137).

- Defensive or shadowed (2, lines 95, 136): every builder passes `requestResumeToken: true` (95, `replication/mongodb/initialsync/BufferlessCollectionScanner.java:168`); after the earlier checks the minor version is 2 at 136, so its false side and the fallback at 139 cannot run.
- Reachable, no scenario (6, lines 121, 127, 133, 137): the natural-order version gate for 7.x, 8.1, 8.2.0, 8.2.1 and 8.3 (115-140). The coverage run uses one mongod version, and no scenario rewrites the `buildInfo` reply; left out with the items that need flags or a faked topology.

#### replication/mongodb/common/ChangeStreamResumeInfo.java

8 of 8 branches missed (lines 44-51). Defensive or shadowed: `equals`, with no caller in src/main.

#### replication/mongodb/common/CollectionScanCommandMongoClient.java

8 of 35 branches missed (lines 118-130, 154, 170, 229, 258-265).

- Defensive or shadowed (2, lines 130): `getMinValidOpTime` has no caller in src/main.
- Defensive or shadowed (4, lines 118, 154, 170, 229): CLOSED ends in `Check.unreachable` (113, 121); GET_MORE is set together with operationTime (154, `AggregateCommandCollectionScanMongoClient.java:83,107`); a failed `checkState` (170); a zero cursor id never reaches `killCursor` (229, `AggregateCommandCollectionScanMongoClient.java:87-90`).
- Reachable, no scenario (2, lines 258, 265): the resumed-scan overload of `checkResponse` (255-270). `initial-sync.fault.missing-post-batch-resume-token` and `initial-sync.fault.missing-initial-sync-id` hit the non-resumed check; a resumed first batch without a token, or with `$initialSyncId: null`, has no scenario. The null variant needs a BSON null through `transformReply.set`, which the runner was not confirmed to encode.

#### replication/mongodb/common/IndexingWorkSchedulerFactory.java

8 of 18 branches missed (lines 37-220, 255, 265).

- Unreachable in community (6, lines 56, 118, 255, 265): the boolean overloads have no caller (`replication/mongodb/MongoDbReplicationManager.java:366,375`); the embedding supplier is always passed (255, `config/provider/community/OnPremMongotBootstrapper.java:1043,1056`); custom vector engine indexes cannot be created (265, `index/lucene/LuceneIndexFactory.java:573,629`).
- Defensive or shadowed (1, lines 37): every factory method puts a DEFAULT entry (103-106, 152-154, 235-243).
- Reachable, no scenario (1, lines 220): an unbounded per-batch budget (heap percent 100). Listed with sub-batching in EmbeddingIndexingWorkScheduler.java, which needs a JVM heap flag the runner does not pass.

#### replication/mongodb/common/MongoViewExceptionUtils.java

8 of 16 branches missed (lines 23-53).

- Defensive or shadowed (1, lines 53): only called after `isViewPipelineRelated` returned true, which requires a MongoQueryException or MongoCommandException (37-38, `replication/mongodb/ReplicationIndexManager.java:827-831,1108-1113`).
- Reachable, no scenario (7, lines 23, 27, 32, 37, 38, 51): error replies on a view index (codes 43, 91, 2) and a rename during view initial sync. The resulting recovering status messages were not verified.

#### replication/mongodb/steadystate/changestream/RecomputingLagPriorityStrategy.java

8 of 12 branches missed (lines 72-173).

- Defensive or shadowed (2, lines 72, 76): the interval is the constant 15 (`replication/mongodb/steadystate/changestream/TopKWorstLagPriorityStrategy.java:21`) and the threshold is checked positive first (`replication/mongodb/common/MongoDbReplicationConfig.java:342-343`).
- Unreachable in community (6, lines 140-141, 167, 173): removeIndex, the empty snapshot and a lag of 60 s or more run only under enableChangeStreamPriorityScheduling, off by default (`featureflag/Feature.java:100`); `steady-state.scheduling.priority-scheduling-progress` enables it through the test override but does not drop indexes, start empty or lag 60 s.

#### replication/mongodb/common/ChangeStreamMongoCursorClient.java

7 of 26 branches missed (lines 156, 260-269, 333-340).

- Defensive or shadowed (3, lines 156, 340): CLOSED and unknown states end in `Check.unreachable` (172-175); a failed `checkState` (340).
- Reachable, no scenario (4, lines 260, 269, 333): replies without `postBatchResumeToken` or `$clusterTime`, or with a non-timestamp clusterTime. The driver's behavior on the rewritten replies is unconfirmed.

#### replication/mongodb/common/ReplicationOptimeUpdater.java

7 of 18 branches missed (lines 210, 272-360).

- Defensive or shadowed (2, lines 337, 338): STALE and RECOVERING_NON_TRANSIENT statuses always carry an optime (`replication/mongodb/ReplicationIndexManager.java:1229,1430`, `index/status/IndexStatus.java:186`), so `ifPresentOrElse` routes them away (312-318).
- Not reproducible from outside (5, lines 210, 272, 274, 360): the NoOp manager running before the single-host URI is known (210, `config/provider/community/OnPremMongotBootstrapper.java:510-517`); a status change between filter and unset (272, 274; comment at 278-280); an index closed during the metric update (360).

#### replication/mongodb/initialsync/InitialSyncContext.java

7 of 12 branches missed (lines 287-351).

- Unreachable in community (5, lines 298, 350-351): scheduleParallelScanBatch and ParallelCollectionScanSession, parallel natural-order scan (`replication/mongodb/initialsync/InitialSyncContext.java:340-343`, `config/provider/community/InitialSyncConfigMapper.java:29-37`).
- Defensive or shadowed (1, line 292): dead code; `InitialSyncPauseState.updatePausedIndexIds` has no caller (`replication/mongodb/initialsync/InitialSyncPauseState.java:14`).
- Not reproducible from outside (1, line 287): the disk-based initial sync gate has to close between two batches; it follows real disk use of the data volume (`config/provider/community/OnPremMongotBootstrapper.java:318-325`).

#### replication/mongodb/synonyms/SynonymDocumentIndexer.java

7 of 11 branches missed (lines 53-163).

- Unreachable in community (5, lines 53, 59, 118): Limits is built only when maxDocumentsPerSynonymCollection is configured (`replication/mongodb/synonyms/SynonymDocumentIndexer.java:106`), and the community mapper passes Optional.empty (`config/provider/community/LuceneConfigMapper.java:96`).
- Defensive or shadowed (1, line 163): the default arm of the switch.
- Reachable, no scenario (1, line 163): the FAILED arm, through a regex budget overrun in the synonym analyzer. Not written: the catastrophic-regex timing is unverified.

#### replication/mongodb/common/InitialSyncResumeInfo.java

6 of 16 branches missed (lines 93-94, 107-117, 178).

- Unreachable in community (4, lines 107, 117, 178): the parallel natural-order variant (`config/provider/community/InitialSyncConfigMapper.java:29-37`).
- Reachable, no scenario (2, lines 93, 94): the deprecated buffered resume info (33-39). Only a pre-bufferless mongot writes it, so the fixture would have to write Lucene commit user data directly (large effort).

#### replication/mongodb/common/SplitEventChangeStreamClient.java

6 of 30 branches missed (lines 102-103, 143-153).

- Not reproducible from outside (3, lines 102, 103): a fragment that is the first event of a batch while buffering; where mongod cuts batches at its 16 MiB limit is not under scenario control.
- Reachable, no scenario (3, lines 143, 153): a batch of `[insert, fragment 1]` and a variant without the insert's `_id`. Needs held getMore replies and rewritten events whose acceptance is unconfirmed.

#### replication/mongodb/common/SteadyStateException.java

6 of 14 branches missed (lines 122-160, 228).

- Defensive or shadowed (2, lines 160, 228): a checked exception from a driver callable (160); the failed `checkState` at 228, since `getResumeInfo` is only called for RENAMED and INVALIDATED (`replication/mongodb/ReplicationIndexManager.java:1152-1180`).
- Reachable, no scenario (2, lines 228): an invalidate event without a preceding rename. The crafted resume token must be accepted by mongod, which is unconfirmed.
- Reachable, no scenario (2, lines 122, 123): a steady-state error after the index manager shut down. It depends on a held reply arriving after the drop completes, which is timing-dependent.

#### replication/mongodb/initialsync/BufferlessCollectionScanner.java

6 of 24 branches missed (lines 106-126, 264-273).

- Unreachable in community (1, line 273): avoidNaturalOrderScanSyncSourceChangeResync is always false (`config/provider/community/InitialSyncConfigMapper.java:29-37`).
- Defensive or shadowed (3, lines 123, 264): 123 holds compiler-generated try-with-resources branches for a close that throws while the body throws, and the close swallows killCursors failures (`replication/mongodb/common/CollectionScanCommandMongoClient.java:161-167,236-240`); 264 only runs for a non-empty batch, already checked at 233.
- Reachable, no scenario (2, lines 106, 126): shutdown signalled between scan batches. Not written: timing-dependent.

#### replication/mongodb/synonyms/SynonymCollectionScanner.java

6 of 12 branches missed (lines 74-157). Defensive or shadowed: `signalShutdown` has no caller, so 74 is never true; the scanner only throws SynonymSyncException, so the InitialSyncException check at 89-91 is always false; a missing operationTime at 157 fails the find reply parse first (`util/mongodb/serialization/FindCommandResponseProxy.java:41`).

#### replication/mongodb/common/DefaultSessionRefresher.java

5 of 8 branches missed (lines 96, 147-156).

- Defensive or shadowed (1, lines 96): a session registered twice; every caller registers a fresh session.
- Not reproducible from outside (2, lines 147, 156): a refresh that fails during shutdown, and a non-Mongo runtime exception from the driver.
- Reachable, no scenario (2, lines 147, 156): a failed `refreshSessions`. The first refresh runs 10 minutes after start (34, 87); not written because of the wait.

#### replication/mongodb/common/IndexingWorkScheduler.java

5 of 14 branches missed (lines 106-120, 303-383).

- Unreachable in community (2, lines 106, 120): `expectedConcurrentScanBatchesPerIndex` is 1 without parallel natural-order scan (`replication/mongodb/MongoDbReplicationManager.java:357-360`).
- Defensive or shadowed (3, lines 303, 308, 383): each scheduler is shut down once, after the managers that feed it (`replication/mongodb/MongoDbReplicationManager.java:940-968`), so the repeat-shutdown, non-empty-queue and schedule-after-shutdown checks never fire.

#### replication/mongodb/common/QueryRejectedBySettingsExceptionUtils.java

5 of 8 branches missed (lines 51-55).

- Defensive or shadowed (3, lines 53, 55): server error replies reach mongot as MongoCommandException or MongoQueryException, so the other MongoException side is never taken (33-37).
- Reachable, no scenario (2, lines 51, 53): a QueryRejectedBySettings error carried by a MongoQueryException (a getMore reply). The resulting status message was not verified.

#### replication/mongodb/common/ChangeStreams.java

4 of 16 branches missed (lines 79-84, 133, 160).

- Defensive or shadowed (1, lines 160): a failed `checkArg`; only called for RENAME events (`replication/mongodb/steadystate/changestream/DecodingExecutorChangeStreamIndexManager.java:508-516`).
- Reachable, no scenario (3, lines 79, 84, 133): a Search index with an autoEmbed field and a subpath update (79), whose update paths are unverified; a vector index update of an unindexed field (84), which has no observable effect; a top-level numeric field name such as `"0"` (133), whose mapping was not verified.

#### replication/mongodb/common/PeriodicIndexCommitter.java

4 of 10 branches missed (lines 63-95, 99).

- Defensive or shadowed (2, lines 63, 66): `start` is only called once, from `create` (41-45).
- Not reproducible from outside (2, lines 95, 99): a commit run starting after `close()` cancelled the task (88-91), or the index closing while still INITIAL_SYNC or STEADY.

#### replication/mongodb/steadystate/changestream/AutoEmbeddingExecutor.java

4 of 8 branches missed (lines 53, 76-88).

- Defensive or shadowed (2, lines 53, 88): the semaphore is always present, because the executor is only built with `Optional.of` (`replication/mongodb/steadystate/changestream/ChangeStreamManager.java:502-506`); the "executor still active" arm of 88 cannot happen because the delegate queue is unbounded.
- Reachable, no scenario (2, lines 76, 88): the in-flight embedding getMore semaphore being full, and a reschedule rejected during shutdown. Not written: depends on load and shutdown timing.

#### replication/mongodb/steadystate/changestream/ChangeStreamMongoClientFactory.java

4 of 18 branches missed (lines 165-227, 295). Unreachable in community: split large events and matchCollectionUuidForUpdateLookup are always true (`replication/mongodb/common/CommonReplicationConfig.java:83-86`, `config/provider/community/MongoDbReplicationConfigMapper.java:33-39`), so 165, 194 and the false arm of 227 never run; 295 (an unparseable resume token prefix) runs only with parallel change stream readers, off by default (`featureflag/Feature.java:102`).

#### replication/mongodb/synonyms/SynonymMappingHighWaterMark.java

4 of 18 branches missed (lines 31, 71-74). Defensive or shadowed: the factories set at most one of operation time and resume token, so the `checkState` at 31 holds; `equals` is only called with a non-null mark of the same class from `replication/mongodb/synonyms/ResettableChangeStreamClient.java:100`, and every reset uses a new mark object, so the identity, null and class arms at 71-74 are not taken.

#### replication/mongodb/autoembedding/TenureFencedMaterializedViewDocumentIndexer.java

3 of 6 branches missed (lines 79-178).

- Unreachable in community (1, lines 79): StaticLeaderLeaseManager's tenure is always `Long.MAX_VALUE` (`embedding/mongodb/leasing/LeaseManager.java:398-402`).
- Defensive or shadowed (1, lines 102): a second `endTenure`, which the generator's own guard prevents (`MaterializedViewGenerator.java:316-318,326`).
- Not reproducible from outside (1, lines 178): a commit after the tenure ended, the shutdown race at `MaterializedViewGenerator.java:459-476`.

#### replication/mongodb/common/ChangeStreamAggregateOperationBuilder.java

3 of 8 branches missed (lines 130-234). Unreachable in community: `splitLargeEvent(false)` (130), since enableSplitLargeChangeStreamEvents keeps its built-in value (`MongoDbReplicationConfig.java:228-248`); a partition count of 1 (149), since numParallelChangeStreamReaders stays at its default (`config/provider/community/MongoDbReplicationConfigMapper.java:64-83`); a fullDocument other than updateLookup (234), since both builders pass UPDATE_LOOKUP (`ChangeStreamAggregateOperationFactory.java:56`, `ChangeStreamAggregateCommandFactory.java:65`).

#### replication/mongodb/common/DefaultDocumentIndexer.java

3 of 6 branches missed (lines 72-120).

- Unreachable in community (1, lines 120): the only CommitDataStagingWriter (`index/MeteredStagingIndexWriter.java:13`) is never built.
- Not reproducible from outside (1, lines 115): a delayed checkpoint update arriving after a later batch failed analysis (110-116).
- Reachable, no scenario (1, lines 72): a document that exceeds the regex analysis budget, so later documents in the batch throw the stored failure (71-73). The resulting FAILED status text was not verified.

#### replication/mongodb/initialsync/InitialSyncManager.java

3 of 6 branches missed (lines 120-124).

- Defensive or shadowed (1, line 124): the async work can only throw InitialSyncException (`replication/mongodb/initialsync/InitialSyncManager.java:138-154`).
- Not reproducible from outside (2, lines 120, 124): a JVM Error inside the sync thread.

#### replication/mongodb/synonyms/SynonymSyncMetrics.java

3 of 6 branches missed (lines 53-55).

- Defensive or shadowed (1, line 53): a bare RegexLimitExceededException is wrapped by `wrapIfThrows` first (`replication/mongodb/common/SynonymSyncException.java:164-166`).
- Not reproducible from outside (1, line 53): a Throwable that is not a SynonymSyncException, which only internal errors produce.
- Reachable, no scenario (1, line 55): a synonym sync failing on the regex budget. Not written: the catastrophic-regex timing is unverified.

#### replication/mongodb/synonyms/SynonymSyncMongoClient.java

3 of 6 branches missed (lines 106-119). Reachable, no scenario: mongosHealthCheck runs only with `syncSource.router` configured (`config/provider/community/OnPremMongotBootstrapper.java:522`); a router can be simulated by faulting getCmdLineOpts and listShards. Not written: needs faked sharded topology.

#### replication/mongodb/DurabilityConfig.java

2 of 4 branches missed (lines 57). Defensive or shadowed: a zero or negative interval is rejected first by the config parser (`commitIntervalMs` is `mustBePositive`, `config/provider/community/CommunityDurabilityConfig.java:21-23`, covered by `process.config.durability-not-positive`), and the bootstrapper passes no other value (`config/provider/community/OnPremMongotBootstrapper.java:1246-1252`).

#### replication/mongodb/common/ChangeStreamPartition.java

2 of 4 branches missed (lines 10). Defensive or shadowed: every partition is built in a loop `0 <= id < count` (`replication/mongodb/steadystate/changestream/ChangeStreamManager.java:416-418`, `PartitionedChangeStreamClient.java:159-161`).

#### replication/mongodb/common/CustomVectorEngineIndexingWorkScheduler.java

2 of 2 branches missed (lines 47). Unreachable in community: custom vector engine indexes throw at creation (`index/lucene/LuceneIndexFactory.java:573,629`).

#### replication/mongodb/common/DecodingWorkScheduler.java

2 of 4 branches missed (lines 191-230). Defensive or shadowed: the decoding scheduler is shut down after the managers that feed it (`replication/mongodb/MongoDbReplicationManager.java:940-963`), so its queue is empty and nothing is scheduled afterwards.

#### replication/mongodb/common/DefaultChangeStreamMongoClient.java

2 of 9 branches missed (lines 199, 284). Defensive or shadowed: the CLOSED case throws IllegalStateException and callers stop after close (199-203); 284 is a failed `checkState`.

#### replication/mongodb/common/PartitionedChangeStreamProgressTracker.java

2 of 8 branches missed (lines 31-37). Defensive or shadowed: the only caller seeds one entry per partition (`replication/mongodb/steadystate/changestream/ChangeStreamManager.java:414-420`).

#### replication/mongodb/initialsync/DefaultInitialSyncMongoClient.java

2 of 4 branches missed (lines 133-211).

- Unreachable in community (1, line 211): splitLargeChangeStreamEventsForInitialSync is always false (`replication/mongodb/common/CommonReplicationConfig.java:85`, `config/provider/community/MongoDbReplicationConfigMapper.java:35`).
- Reachable, no scenario (1, line 133): a rename noticed when the initial-sync change stream opens, by delaying the scan's listCollections check. Not attempted.

#### replication/mongodb/initialsync/InitialSyncMetricsMetadata.java

2 of 2 branches missed (lines 28). Defensive or shadowed: dead code. The only caller passes a path from `metadataPathOptional`, hard-coded to Optional.empty (`replication/mongodb/initialsync/InitialSyncQueue.java:919`).

#### replication/mongodb/initialsync/ParallelCollectionScanResumeState.java

2 of 2 branches missed (lines 54). Unreachable in community: parallel natural-order scan, built only after the parallel check (`replication/mongodb/initialsync/BufferlessInitialSyncManager.java:534`).

#### replication/mongodb/initialsync/ParallelCollectionScanSession.java

2 of 2 branches missed (lines 100). Unreachable in community: parallel natural-order scan, created only from a parallel resume state (`replication/mongodb/initialsync/BufferlessInitialSyncManager.java:375`).

#### replication/mongodb/initialsync/PartitionPoolExecutor.java

2 of 2 branches missed (lines 46). Unreachable in community: parallel natural-order scan, created only by ParallelCollectionScanSession (`replication/mongodb/initialsync/ParallelCollectionScanSession.java:70`).

#### replication/mongodb/steadystate/SteadyStateIndexManager.java

2 of 4 branches missed (lines 33-38). Defensive or shadowed: the change stream lifecycle future is only completed exceptionally, and directly rather than through a dependent stage, so the `checkState` at 33 holds and the CompletionException arm at 38 is not taken (`replication/mongodb/steadystate/changestream/ChangeStreamIndexManager.java:267`, `DecodingExecutorChangeStreamIndexManager.java:330`).

#### replication/mongodb/steadystate/SteadyStateManager.java

2 of 4 branches missed (lines 159-163).

- Defensive or shadowed (1, line 159): asserts that a generation is added once.
- Not reproducible from outside (1, line 163): an add racing the replication shutdown.

#### replication/mongodb/ReplicationIndexManagerFactory.java

1 of 4 branches missed (lines 55). Unreachable in community: the custom vector engine side of `replication/mongodb/ReplicationIndexManagerFactory.java:54-55` needs a custom vector engine index (`index/lucene/LuceneIndexFactory.java:629`).

#### replication/mongodb/autoembedding/MaterializedViewGeneratorFactory.java

1 of 2 branches missed (lines 247). Defensive or shadowed: the `checkState` in `abortClients` only fails before shutdown marks the factory uninitialized; its only caller runs after `prepareForShutdown` (`MaterializedViewManager.java:797,961-964`).

#### replication/mongodb/common/ChangeStreamAggregateCommandFactory.java

1 of 4 branches missed (lines 71). Unreachable in community: INDEXED_FIELDS mode; the only caller uses `ChangeStreamMode.getDefault()` (`replication/mongodb/initialsync/BufferlessChangeStreamApplier.java:290-297`).

#### replication/mongodb/common/DefaultNamespaceResolver.java

1 of 6 branches missed (lines 57). Reachable, no scenario: two collections with the index UUID in one listCollections reply, by duplicating `cursor.firstBatch.0` with transformReply. The resulting index status after the IllegalStateException was not determined.

#### replication/mongodb/common/ViewFieldDependenciesMetricCounters.java

1 of 6 branches missed (lines 64). Reachable, no scenario: view filter-only partial updates only happen for view-based auto-embed indexes; see ViewFieldDependencies.java.

#### replication/mongodb/common/ViewPipeline.java

1 of 9 branches missed (lines 80). Defensive or shadowed: synthetic default of an exhaustive enum switch.

#### replication/mongodb/initialsync/CollectionScanBatchPreprocessor.java

1 of 4 branches missed (lines 58). Reachable, no scenario: a view index document whose metadata namespace lacks `_id` is skipped. Not written: needs the keyTemplate hook.

#### replication/mongodb/steadystate/changestream/TimedChangeStreamClient.java

1 of 4 branches missed (lines 82). Not reproducible from outside: `close()` has to run while the TTL restart is creating the replacement client (`replication/mongodb/steadystate/changestream/TimedChangeStreamClient.java:76-89`).

#### replication/mongodb/synonyms/ResettableChangeStreamClient.java

1 of 6 branches missed (lines 117). Defensive or shadowed: every call to `enqueueChangeStream` is preceded by a high-water-mark presence check (`replication/mongodb/synonyms/SynonymMappingManager.java:406,426`) and a terminated check (246).

#### replication/mongodb/synonyms/SynonymSourceNamespace.java

1 of 2 branches missed (lines 21). Reachable, no scenario: the DerivedLocalIndexGeneration arm runs for a synonym mapping on a search index with a `type: autoEmbed` field (`index/autoembedding/AutoEmbeddingIndexGeneration.java:45-49`). Not written: the synonym and update paths of such an index are unverified.

### com.xgen.mongot.server

#### server/command/search/AutoEmbedQueryPathValidator.java

60 of 85 branches missed (lines 121-123, 137-170, 185-467).

- Defensive or shadowed (1, line 170): dynamic mappings, because community rejects an autoEmbed search index with dynamic mappings at any level (`config/provider/community/embedding/AutoEmbeddingIndexValidator.java:277-285`).
- Defensive or shadowed (1, line 203): the served definition declaring the autoEmbed type itself. The served definition of an auto-embedding index is the derived one, with vector fields at the materialized view paths (`server/command/search/SearchCommand.java:387-390`).
- Defensive or shadowed (1, line 358): a `$search` vectorSearch filter that is not an OperatorFilter; the operator form always parses filters as operators (`index/query/operators/VectorSearchFilter.java:84`).
- Reachable, no scenario (57, lines 121, 123, 137, 150, 185, 199, 203, 224, 231, 234, 241, 244, 272, 274, 305, 357, 358, 378, 415, 442, 452, 454, 456, 467): `$search` queries on a search index with autoEmbed fields that read the field outside vectorSearch (operators, filters, sort, highlight, facets, queryString with `*`), and the served-definition lag after a definition update (199, 203). Left out as a large setup (embedding provider plus an autoEmbed search index, and a staged swap for 199 and 203).

#### server/command/search/VectorSearchCommand.java

60 of 156 branches missed (lines 181-184, 207-214, 216, 306-323, 430, 453, 484-619, 652-670, 729-781, 786, 809, 830-904, 931-950, 978-1003).

- Unreachable in community (2, lines 320, 781): envoy metadata absent (`server/grpc/SearchEnvoyMetadataInterceptor.java:38`).
- Unreachable in community (5, lines 896, 897, 904): indexNamespace exists only on custom vector engine indexes, which community cannot create (`index/lucene/LuceneIndexFactory.java:629`).
- Unreachable in community (3, lines 216, 323, 862): flag-gated sides. ENABLE_VALIDATION_OF_RETURN_STORED_SOURCE is ENABLED by default and 216 needs it off (`featureflag/Feature.java:68`); INDEX_UNAVAILABLE_RETRY is off by default (`featureflag/dynamic/DynamicFeatureFlags.java:183`); INDEX_SIZE_QUANTIZATION_METRICS is DISABLED by default (`featureflag/Feature.java:74`).
- Defensive or shadowed (4, lines 181, 184): `maybeLoadShed` never runs here, because the executor calls it on the wrapping DeprecatedVectorSearchCommand (`server/executors/BulkheadCommandExecutor.java:241`, `server/command/search/DeprecatedVectorSearchCommand.java:158-166`).
- Defensive or shadowed (9, lines 207, 430, 590, 592, 729, 892, 931, 1003): an empty or missing index, a non-vector definition or reader, all ruled out by the VECTOR check at `server/command/search/DeprecatedVectorSearchCommand.java:147-154`.
- Defensive or shadowed (2, line 306): the RuntimeException-wrapping-InvalidQueryException guard (`server/command/search/VectorSearchCommand.java:308-310`).
- Defensive or shadowed (4, lines 786, 809, 830, 838): the default branch javac adds to enum switches; every constant is covered.
- Defensive or shadowed (6, line 484): compiler-generated try-with-resources close of the span guard opened at line 429 (`trace/Tracing.java:248-251`).
- Not reproducible from outside (2, lines 563, 619): an explain document over 16 MiB; vector results are capped at 10k (`server/command/search/VectorSearchCommand.java:620`).
- Not reproducible from outside (5, lines 978, 980, 982): an index of 1 GiB or more.
- Reachable, no scenario (3, lines 319, 320, 323): an IndexUnavailableException from vectorSearch, for example a query during INITIAL_SYNC. Skipped with the flag-on variant, which needs dynamic feature flags.
- Reachable, no scenario (15, lines 214, 453, 543, 551, 563, 570, 652, 670, 754, 755, 950): no cached mongod version (214), explain with envoy metadata routed from another shard (453), explain at queryPlanner and executionStats (543-570), expectedModel on a router-materialized query (652, 670), a query through a view (754, 755) and a nested query without a filter (950). Small items, not written.

#### server/command/search/VectorQueryEmbedder.java

25 of 64 branches missed (lines 98, 126, 146-197, 221-235, 270, 309-320, 366, 384-469, 483).

- Defensive or shadowed (4, lines 98, 309, 316, 320): a non-vector definition (VectorSearchCommand only gets vector indexes, `server/command/search/DeprecatedVectorSearchCommand.java:154`); no query when embedText runs (VectorSearchCriteria requires exactly one of query and queryVector, `server/command/search/VectorQueryEmbedder.java:208-210`); a missing model and a null embedding service (COVERAGE.md, VectorQueryEmbedder.java and SearchAutoEmbeddingHelper.java entries).
- Defensive or shadowed (6, lines 146, 221, 270): compiler-generated try-with-resources closes of span guards (`trace/Tracing.java:248-251`).
- Not reproducible from outside (1, line 469): no catalog entry, which needs the index dropped between this lookup and the one that picked the reader (`server/command/search/VectorQueryEmbedder.java:461-463`).
- Reachable, no scenario (14, lines 126, 160, 184, 192, 197, 235, 366, 384, 408, 410, 483): materializeVectorSearch on autoEmbed and search autoEmbed indexes, a non-autoEmbed path with query text, float output for a float-indexed field, and the persisted field mapping of a STALE-served index. Left out as large autoEmbed setups.

#### server/command/search/MaterializeVectorSearchCommand.java

19 of 30 branches missed (lines 108-124, 172-225, 234, 241-242).

- Unreachable in community (1, line 108): the disabled side of AUTO_EMBEDDING_MATERIALIZE_VECTOR_SEARCH, which communityDefault enables (`featureflag/dynamic/DynamicFeatureFlagRegistry.java:163`).
- Unreachable in community (5, lines 123, 124, 201): the deadline check runs only with VECTOR_SEARCH_QUERY_TIMEOUT on (`server/command/search/MaterializeVectorSearchCommand.java:121-124`), which is off by default (`featureflag/dynamic/DynamicFeatureFlags.java:104`).
- Defensive or shadowed (4, line 181): the RuntimeException-wrapping-InvalidQueryException guard; nothing in the delegate path wraps one.
- Defensive or shadowed (1, line 172): a null message. Every EmbeddingProviderTransientException is built with a message or a cause (`embedding/providers/clients/VoyageClient.java:270-934`).
- Not reproducible from outside (2, line 185): the generic catch only gets internal failures that are neither embedding nor query errors.
- Not reproducible from outside (1, line 225): more than one candidate needs a collection dropped and recreated under the same name before mongot sees the drop (`server/command/search/MaterializeVectorSearchCommand.java:213-218`).
- Reachable, no scenario (1, line 172): a transient embedding failure with a message. Skipped: it depends on how the client classifies the provider error, and the reply could not be pinned.
- Reachable, no scenario (4, lines 234, 241, 242): a command for another database, and views that match or do not match the index (`server/command/search/MaterializeVectorSearchCommand.java:131-139,233-242`). Small, not written.

#### server/executors/BulkheadCommandExecutor.java

19 of 35 branches missed (lines 188-200, 293-295).

- Not reproducible from outside (6, lines 293, 294, 295): an OutOfMemoryError "unable to create native thread" while submitting a command.
- Reachable, no scenario (13, lines 188, 196, 197, 198, 199, 200): the would-have-rejected check for a sheddable query in FIXED_POOL_UNBOUNDED_QUEUE mode with a virtual capacity (`server/executors/BulkheadCommandExecutor.java:132-146,187-201`). `process.config.admission-virtual-queue` selects that mode but sends no query; filling the pool needs several concurrent slow searches. Not written.

#### server/command/search/VectorSearchStageAutoEmbedValidator.java

17 of 38 branches missed (lines 38, 83-88, 90-126, 149-155).

- Defensive or shadowed (3, lines 88, 90, 91): `isVectorOnlyPath` is true only for a path under `_autoEmbed`, and lines 71-73 reject those first.
- Defensive or shadowed (1, line 126): the served definition declaring the autoEmbed type, for the reason given under AutoEmbedQueryPathValidator.java.
- Defensive or shadowed (1, line 149): a filter that is not a ClauseFilter; the `$vectorSearch` stage parses its filter as an MQL clause (`index/query/operators/VectorSearchFilter.java:85`).
- Reachable, no scenario (12, lines 38, 83, 88, 98, 100, 101, 102, 122, 126, 155): reserved `_autoEmbed` paths, `$and` filters over autoEmbed and plain fields, and the served-definition lag after a definition update. Left out as large autoEmbed setups.

#### server/util/NettyUtil.java

16 of 20 branches missed (lines 36-96).

- Unreachable in community (12, lines 36, 39, 51, 53, 64, 67, 93, 96): the UNIX_DOMAIN cases, the macOS choice inside them and the non-TCP side of getSocketType. Community always binds to an InetSocketAddress from `server.grpc.address` (`config/provider/community/OnPremMongotBootstrapper.java:756-764,1130`).
- Defensive or shadowed (4, lines 80, 83): dead code, getClientChannelType has no caller in src/main.

#### server/command/search/SearchCommand.java

13 of 84 branches missed (lines 282, 296-299, 360, 413-443, 515-528, 610-627, 687).

- Unreachable in community (1, line 296): envoy metadata absent (`server/grpc/SearchEnvoyMetadataInterceptor.java:38`).
- Unreachable in community (1, line 299): the INDEX_UNAVAILABLE_RETRY true side; the flag is off by default (`featureflag/dynamic/DynamicFeatureFlags.java:183`).
- Unreachable in community (2, lines 515, 528): the searchAggregation off side; the static flag is ENABLED by default (`featureflag/Feature.java:95`).
- Defensive or shadowed (1, line 282): the RuntimeException-wrapping-InvalidQueryException guard.
- Defensive or shadowed (1, line 687): compiler-generated try-with-resources close of a span guard, which `Tracing.simpleSpanGuard` always creates (`trace/Tracing.java:248-251`).
- Not reproducible from outside (2, lines 360, 413): an auto-embedding definition that is not a search definition behind a served search index; index type is immutable (`config/util/Invariants.java:608`), so this needs a drop and recreate as a vector index during the query.
- Reachable, no scenario (3, lines 431, 443): `$search` vectorSearch with text or queryVector on an autoEmbed field. Left out as a large autoEmbed setup.
- Reachable, no scenario (2, lines 610, 627): intermediate query with explain verbosity queryPlanner (`server/command/search/SearchCommand.java:608-633`). Small, not written.

#### server/grpc/ServerCallHandler.java

12 of 66 branches missed (lines 144, 183, 251, 267, 297-300, 318).

- Unreachable in community (8, lines 267, 297, 298, 300, 318): the IndexUnavailableException retry paths. They need INDEX_UNAVAILABLE_RETRY, which is off by default (`featureflag/dynamic/DynamicFeatureFlags.java:183`), so SearchCommand never rethrows the error (`server/command/search/SearchCommand.java:295-302`).
- Defensive or shadowed (1, line 183): CommandFactory always reports COMMAND_FACTORY (`server/command/CommandFactory.java:9`).
- Defensive or shadowed (1, line 251): every LoadSheddingRejectedException has a message (`server/executors/LoadSheddingRejectedException.java:23-25`).
- Defensive or shadowed (1, line 300): the false side; the command only rethrows after evaluating the same flag as true (`server/command/search/SearchCommand.java:296-299`).
- Not reproducible from outside (1, line 144): an InterruptedException as a command failure, which needs a thread interrupt inside mongot.

#### server/command/search/DeprecatedVectorSearchCommand.java

10 of 28 branches missed (lines 147, 203-242, 254-265).

- Unreachable in community (1, line 203): envoy metadata absent; the interceptor always supplies it (`server/grpc/SearchEnvoyMetadataInterceptor.java:38`).
- Unreachable in community (2, lines 206, 211): the INDEX_UNAVAILABLE_RETRY true side, and the rethrow of the CompletionException that VectorSearchCommand only throws with that flag (`server/command/search/VectorSearchCommand.java:319-325`). The flag is off by default (`featureflag/dynamic/DynamicFeatureFlags.java:183`) and communityDefault does not enable it (`featureflag/dynamic/DynamicFeatureFlagRegistry.java:156-166`).
- Defensive or shadowed (1, line 211): a CompletionException whose cause is not IndexUnavailableException; the only thrower wraps one (`server/command/search/VectorSearchCommand.java:325`).
- Defensive or shadowed (1, line 242): a non-search definition, because this branch runs only for an initialized index that is not VECTOR.
- Not reproducible from outside (1, line 254): a vector auto-embedding definition behind a served search index, which needs the index to be dropped and recreated as a vector index during the query.
- Reachable, no scenario (3, lines 147, 203, 206): vectorSearch on an index that is not initialized, which throws IndexUnavailableException into the catch at 202-208. Skipped together with the flag-on half, which needs dynamic feature flags.
- Reachable, no scenario (1, line 265): an autoEmbed source path already present among the materialized view paths. Left out as a large autoEmbed setup.

#### server/command/search/SearchAutoEmbeddingHelper.java

10 of 22 branches missed (lines 56-90, 167-226).

- Defensive or shadowed (2, lines 167, 186): the memoized embedding supplier never returns null once auto-embedding is configured, and the provider returns one result per input (COVERAGE.md, SearchAutoEmbeddingHelper.java entry).
- Defensive or shadowed (1, line 90): a generation that is neither AutoEmbeddingIndexGeneration nor unresolved. Auto-embedding definitions are held only in those two classes (`index/autoembedding/AutoEmbeddingIndexGenerationFactory.java:121,316,333`).
- Not reproducible from outside (1, line 79): no catalog entry, which needs the index dropped between two lookups in one query.
- Reachable, no scenario (6, lines 56, 83, 90, 191, 226): materializeVectorSearch and `$search` vectorSearch text and queryVector queries on autoEmbed fields, and the STALE-served index after materialized view resolution fails. Left out as large autoEmbed setups.

#### server/message/MessageSectionDocumentSequence.java

10 of 14 branches missed (lines 49, 72-77). Defensive or shadowed: append (49) only runs when mongot serializes a message, and every reply has a single body section (`server/message/MessageMessage.java:24-28`); equals (72-77) has no caller in src/main.

#### server/command/search/definition/PlanShardedSearchCommandResponseDefinition.java

8 of 8 branches missed (lines 77-85). Defensive or shadowed: `ShardedSearchPlan.equals` is test-only; src/main only builds and serializes plans (`server/command/search/ShardedSearchPlanner.java:75`, `server/command/search/PlanShardedSearchCommand.java:73`).

#### server/grpc/GrpcStreamingServer.java

7 of 20 branches missed (lines 280-314, 330-334, 364-430).

- Unreachable in community (2, lines 280, 314): createCommunity always passes a security config (`server/grpc/GrpcStreamingServer.java:103-110`), and the address is always TCP (`config/provider/community/OnPremMongotBootstrapper.java:756-764`).
- Defensive or shadowed (2, lines 330, 334): createSslContext is only called when tlsMode is not DISABLED, with that config present (`server/grpc/GrpcStreamingServer.java:316-318`).
- Defensive or shadowed (1, line 364): mtls without caFile is rejected by the config parser first (`config/provider/community/ServerConfig.java:198-200`).
- Defensive or shadowed (2, line 430): dead code, getAddress has no caller in src/main.

#### server/command/management/util/IndexEntryMapper.java

6 of 60 branches missed (lines 108-208, 253). Reachable, no scenario: indexStats rows with an unreadable main and a readable staged generation (108-130), a generation without userDefinition whose definition parses (138), a definitionVersion outside the int range (208) and a staged generation at a non-latest version (253) (`server/command/management/util/IndexEntryMapper.java:108-140,202-210,253`). Not written; the rows can be written directly as in the existing index-management.status scenarios.

#### server/command/search/ShardedSearchPlanner.java

6 of 27 branches missed (lines 132-194, 300).

- Unreachable in community (1, line 160): the false side of ENABLE_SEARCH_AGGREGATION_REQUESTED_BUCKET_LIMIT, which defaults to true (`featureflag/dynamic/DynamicFeatureFlags.java:67-68`, read at `server/command/search/PlanShardedSearchCommand.java:55-59`).
- Defensive or shadowed (1, line 132): searchAggregation off; the parser never builds an AggregationCollector then (`index/query/SearchQuery.java:225-227`).
- Defensive or shadowed (1, line 171): a null validation message; AggregationValidationException is only built with message strings (`index/query/collectors/AggregationValidator.java:40,74-251`).
- Defensive or shadowed (1, line 194): an empty sort, rejected at parse time (`index/query/sort/SortSpec.java:43-44`).
- Reachable, no scenario (2, line 300): planShardedSearch with a plain date or number facet. The 07e planShardedSearch scenarios send aggregation facets only.

#### server/message/MessageSectionBody.java

6 of 6 branches missed (lines 40-43). Defensive or shadowed: dead code, equals has no caller in src/main.

#### server/auth/SecurityConfig.java

5 of 12 branches missed (lines 23-33).

- Unreachable in community (3, line 23): community builds its only SecurityConfig with createAuthDisabled, so the mode is never KEYFILE (`config/provider/community/OnPremMongotBootstrapper.java:748-753`).
- Defensive or shadowed (2, lines 28, 33): the config parser rejects tls without certificateKeyFile and mtls without caFile first (`config/provider/community/ServerConfig.java:193-200`).

#### server/command/management/aic/AicCreateSearchIndexesCommand.java

5 of 36 branches missed (lines 219, 221-235).

- Not reproducible from outside (1, line 219): createIndex throwing something other than MetadataServiceException. The catalog wraps every MongoException (`catalogservice/MetadataServiceException.java:34-47`), so only a non-Mongo RuntimeException from the driver gets there.
- Reachable, no scenario (4, lines 221, 232, 235): a catalog insert write error that is not a duplicate key (221), and a duplicate-key insert error while the re-read finds the row (232-235), both with proxy faults on `__mdb_internal_search.indexCatalog`. Small, not written.

#### server/command/WireCommandParser.java

4 of 6 branches missed (lines 42-44). Defensive or shadowed: dead code, `parse(InboundMessage)` has no caller. WireMessageCallHandler calls the MessageMessage overload directly (`server/grpc/WireMessageCallHandler.java:44`).

#### server/command/management/aic/InstrumentedAicCommand.java

4 of 12 branches missed (lines 99-104). Defensive or shadowed: every AIC reply has a numeric `ok`, and every error goes through MessageUtils.createError, which always writes a string `codeName` (`server/message/MessageUtils.java:67-72`).

#### server/message/ReplyMessage.java

4 of 4 branches missed (lines 38-59). Defensive or shadowed: dead code, OP_REPLY is never built; replies are always OP_MSG (`server/message/MessageMessage.java:24-28`).

#### server/command/management/util/IndexMapper.java

3 of 49 branches missed (lines 132, 154, 163).

- Defensive or shadowed (1, line 154): the only status left there is DELETING, which ExternalStatus.fromStatusCode never returns (`server/command/management/util/IndexMapper.java:234-242`).
- Reachable, no scenario (2, lines 132, 163): main and staged status combinations (main DOES_NOT_EXIST with staged STALE or STEADY, main STALE with staged FAILED) written as indexStats rows (`server/command/management/util/IndexMapper.java:141-170`). Small, not written.

#### server/grpc/ManageSearchIndexUnaryCallHandler.java

3 of 14 branches missed (lines 85, 115).

- Defensive or shadowed (1, line 85): CommandFactory is the only CommandFactoryMarker in src/main (`server/command/CommandFactory.java:9`).
- Defensive or shadowed (1, line 115): CancelledStreamSkipException, since this handler passes `() -> false` as the cancellation check (`server/grpc/ManageSearchIndexUnaryCallHandler.java:92`).
- Not reproducible from outside (1, line 115): an InterruptedException, which needs a thread interrupt inside mongot.

#### server/command/management/aic/AicUpdateSearchIndexCommand.java

2 of 30 branches missed (lines 121, 248). Reachable, no scenario: line 121 needs an update by name on a collection where another index's row is listed first; `process.index-management.update-vector-search-by-id` updates by id, so the name test never fails. Line 248 needs an update of a search index to a definition with autoEmbed fields (`server/command/management/aic/AicUpdateSearchIndexCommand.java:246-253`); `process.autoembed-validation.update-plain-vector-dimensions` covers only the vector arm. Medium effort, not written.

#### server/grpc/CommandManager.java

2 of 10 branches missed (lines 118, 162). Reachable, no scenario: a retryable gRPC status after the client has half-closed, so the failure is the last pending call. Needs send and half-close in one write, which the client step cannot do.

#### server/grpc/HealthManager.java

2 of 8 branches missed (lines 63). Line numbers follow the patched file of the coverage build, which adds the test health hook.

- Not reproducible from outside (1, line 63): the terminated side. The status updater shuts itself down once replication is initialized (patched `server/grpc/HealthManager.java:67-72`), so it needs mongot to stop before replication initializes and a tick to land after enterTerminalState, inside the shutdown hook (`util/Shutdown.java:20-30`).
- Reachable, no scenario (1, line 63): the forcedForTesting side needs the health hook before replication is initialized; `process.health.test-hook-round-trip` sets it after mongot is healthy, when the updater has already stopped.

#### server/grpc/RawBsonMarshaller.java

2 of 4 branches missed (lines 65). Defensive or shadowed: the single-byte read() of KnownLengthStream is never used; grpc-java copies the stream through the bulk read (`server/grpc/RawBsonMarshaller.java:68-75`).

#### server/grpc/SearchEnvoyMetadataInterceptor.java

2 of 16 branches missed (lines 56, 62). Reachable, no scenario: a call without `:authority` (56) needs raw HTTP/2 frames, which the runner cannot send; an authority ending in ":" (62) is a client header, small and not written (`server/grpc/SearchEnvoyMetadataInterceptor.java:56-65`).

#### server/message/MessageUtils.java

2 of 8 branches missed (lines 88). Reachable, no scenario: the label loop of createErrorBodyWithLabels, which only MaterializeVectorSearchCommand calls on a transient embedding failure (`server/command/search/MaterializeVectorSearchCommand.java:164-173`). Skipped: it depends on how the embedding client classifies a 429, and the reply could not be pinned.

#### server/message/QueryMessage.java

2 of 2 branches missed (lines 51). Defensive or shadowed: the gRPC marshaller rejects every opcode other than OP_MSG before parsing a body (`server/grpc/MessageMarshaller.java:51-52`), and nothing else builds a QueryMessage.

#### server/command/management/definition/SearchIndexCommandDefinition.java

1 of 10 branches missed (lines 53). Defensive or shadowed: the parser group requires exactly one sub-command (`server/command/management/definition/SearchIndexCommandDefinition.java:35-43`), so when the first four are absent dropSearchIndex is present.

#### server/command/management/definition/common/UserVectorIndexDefinition.java

1 of 12 branches missed (lines 75). Reachable, no scenario: toBson with indexNamespace present, from a create with `indexNamespace` (`index/definition/VectorIndexDefinition.java:470-485`). Not written: the index becomes a custom vector engine index, and LuceneIndexFactory throws UnsupportedOperationException for it (`index/lucene/LuceneIndexFactory.java:629`), which can crash mongot.

#### server/command/search/definition/request/BatchOptionsDefinition.java

1 of 4 branches missed (lines 27). Defensive or shadowed: docsRequested together with batchSize is rejected first by `atMostOneOf` (`server/command/search/definition/request/BatchOptionsDefinition.java:38`).

#### server/command/search/definition/request/PlanShardedSearchCommandDefinition.java

1 of 6 branches missed (lines 63). Reachable, no scenario: an explicit `shardedSort: 0` in planShardedSearch searchFeatures. Small, not written.

#### server/executors/ExecutorManager.java

1 of 4 branches missed (lines 79). Unreachable in community: the cache hit. Community builds one gRPC server (`config/provider/community/OnPremMongotBootstrapper.java:1128-1130`), which asks once each for the WORKER and BOSS groups (`server/grpc/GrpcStreamingServer.java:306-312`).

#### server/executors/RegularBlockingRequestSettings.java

1 of 20 branches missed (lines 49). Defensive or shadowed: resolvedQueueCapacity is only called after maybeResolvedQueueCapacity has returned empty for a multiplier of 0 or less (`server/executors/RegularBlockingRequestSettings.java:55-59`).

#### server/http/TestHealthRequestHandler.java

1 of 7 branches missed (lines 47). Reachable, no scenario: the class exists only in the patched coverage build, and its line numbers follow that file. The missed branch is the default arm for an unknown state (`server/http/TestHealthRequestHandler.java:47-53`); `process.health.test-hook-round-trip` sends only healthy and unhealthy because the `http` step has no body field.

### Totals

| Category | Missed branches |
| --- | --- |
| Unreachable in community | 1141 |
| Defensive or shadowed | 1229 |
| Not reproducible from outside | 295 |
| Measurement limit | 64 |
| Reachable, no scenario | 1618 |
| Total | 4347 |

The categories sum to 4347, the total of missed branches in the report (4347).
