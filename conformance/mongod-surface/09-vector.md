# mongod surface: vector search and auto-embedding

This file lists the commands mongot sends to `mongod` for vector search, and the HTTP requests it
sends to the embedding provider, so that the proxy recordings and the fake provider in the
`09-vector*.yaml` scenarios can be asserted exactly. Paths are relative to
`src/main/java/com/xgen/mongot/` unless they start with `src/`.

Plain vector indexes (`type: vector` and `type: filter` fields only) send nothing vector-specific to
`mongod`. They replicate the source collection with the same initial-sync scan and change stream as
search indexes, which the replication chapters cover. Everything below is about auto-embedding
indexes (`type: autoEmbed`).

## Auto-embedding in the community build

Auto-embedding is on only when both `embedding.queryKeyFile` and `embedding.indexingKeyFile` are set
and readable (`config/provider/community/OnPremMongotBootstrapper.java`). A key file must exist, be
a regular file and be readable by its owner only; its content is trimmed
(`util/SecretsParser.java`). If either check fails, mongot starts anyway with an empty model
catalog, so every `autoEmbed` index is rejected with
`The following embedding model(s) are not supported: <models>. Supported models: none (embedding service not configured).`
(`config/provider/community/embedding/AutoEmbeddingIndexValidator.java:195`).

The same settings exist as flags: `--embeddingProviderEndpoint`, `--embeddingQueryKeyFile`,
`--embeddingIndexingKeyFile`, `--isAutoEmbeddingViewWriter`
(`config/provider/community/embedding/EmbeddingConfig.java:62`).

The community build uses `StaticLeaderLeaseManager`
(`config/provider/CommonUtils.java`, `embedding/mongodb/leasing/StaticLeaderLeaseManager.java`).
`isAutoEmbeddingViewWriter: true` makes this mongot the leader. Only the leader writes the
materialized view (MV) collection and the lease documents. A follower sends none of the writes
below. The static leader owns lease version `Long.MAX_VALUE`
(`embedding/mongodb/leasing/LeaseManager.java:398`).

### Names

| What | Value | Source |
|---|---|---|
| Internal database | `__mdb_internal_search` | `index/mongodb/MaterializedViewWriter.java:97` |
| Lease collection | `auto_embedding_leases` | `embedding/mongodb/leasing/StaticLeaderLeaseManager.java` |
| MV collection | `<indexId hex>-<hash>-<nameFormatVersion>-<autoEmbeddingDefinitionVersion>` | `embedding/mongodb/MaterializedViewCollectionResolver.java:290` |

The index id is the id at creation time (24 hex characters). A new index gets name format version
`1` and definition version `0`, so the name ends in `-1-0`.

`<hash>` is the first 16 bytes of SHA-256, as lowercase hex (32 characters), of the concatenation
of one entry per `autoEmbed` field, sorted by path, with no separator between entries
(`MaterializedViewCollectionResolver.java:517`):

```
<path>;<model>;<modality>;<numDimensions>;<QUANTIZATION>
```

`<model>` and `<modality>` are lowercased at parse time
(`index/definition/VectorAutoEmbedFieldSpecification.java:170`). `<QUANTIZATION>` is the enum name:
`FLOAT`, `SCALAR`, `BINARY` or `BINARY_NO_RESCORE`. `<numDimensions>` is the resolved value, so an
omitted `numDimensions` hashes as the model's `outputDimensions` (1024 for every bundled model in
`src/main/resources/config/community/embedding-service-configs.yml`).

Worked examples used by the scenarios:

| Hash input | Hash |
|---|---|
| `description;voyage-4;text;256;FLOAT` | `5eb1c7716802069b19eb3fcd56e82386` |
| `description;voyage-4;text;512;FLOAT` | `24f7e37beb0dafd61792de2af0e7eda7` |
| `description;voyage-4;text;1024;FLOAT` | `88f8d1d48c2cccef55e9848d8ce6f1e1` |

## MV collection resolution

When an auto-embedding index generation starts, `MaterializedViewCollectionResolver` makes these
calls, each through a retrying operation executor:

1. `listCollections` on `__mdb_internal_search`, without a filter, to see whether the MV collection
   already exists (`MaterializedViewCollectionResolver.java:305`, `util/mongodb/MongoDbDatabase.java:32`).
2. If it does not exist:
   1. `listCollections` on the source database, to read the source collection's default collation
      (`MaterializedViewCollectionResolver.java:439`).
   2. `create: <mv name>` on `__mdb_internal_search`. The command carries `collation` only when the
      source collation is not the simple collation (`MaterializedViewCollectionResolver.java:396`).
      `maxVariable` is not copied.
3. If it exists, nothing is created and the log says "Reusing existing materialized view
   collection" (`MaterializedViewCollectionResolver.java:327`). A restart therefore sends no second
   `create`.

After resolution, mongot reads the collection info again to learn the MV collection's UUID.

## MV document writes

Writes go through the Java driver's `bulkWrite` on the MV collection with `ordered: false`
(`MaterializedViewWriter.java:94`) and write concern `majority` (`MaterializedViewWriter.java:535`).
On the wire, the driver splits a bulk write into `update` and `delete` commands. Batch boundaries
and statement order are driver behaviour, so scenarios record them as goldens.

Statement shapes, per source change event (`MaterializedViewWriter.java:185`):

| Source event | Statement | Shape |
|---|---|---|
| insert | replace with upsert | `{ q: { _id: <id> }, u: <mv doc>, upsert: true }` |
| update that changes only filter fields | update | `{ q: { _id: <id> }, u: { $set: { <filter path>: <value>, ... } } }` |
| any other update or replace | replace with upsert | `{ q: { _id: <id> }, u: <mv doc>, upsert: true }` |
| delete | delete | `{ q: { _id: <id> }, limit: 1 }` |

Fencing (`MaterializedViewWriter.java:710`): a writer whose lease version is `Long.MAX_VALUE`, which
is the static leader in community, skips fencing, so the shapes above are what community sends. A
writer with a finite lease version `v` instead sends:

- `q: { $and: [ { _id: <id> }, { $or: [ { "_autoEmbed._leaseVersion": { $lte: v } }, { "_autoEmbed._leaseVersion": { $exists: false } } ] } ] }`
- replacements with `_autoEmbed: { _leaseVersion: NumberLong(v), ... }` merged in
- `$set` updates with `"_autoEmbed._leaseVersion": NumberLong(v)` added

### MV document shape

Built by `AutoEmbeddingDocumentUtils.buildMaterializedViewDocumentEvent`
(`embedding/utils/AutoEmbeddingDocumentUtils.java:196`):

```
{
  _id: <source _id>,                       // set by the upsert filter, stripped from the replacement
  <filter path>: <source value>, ...       // every type: filter field, at its source path
  _autoEmbed: {
    <autoEmbed path>: <BSON vector>,       // binData subtype 9
    _hash: { <autoEmbed path>: "<sha256 hex of the source text>" }
  }
}
```

- The BSON vector header is `0x27 0x00` plus little-endian float32 values for `float` and `binary`
  quantization, `0x03 0x00` plus int8 values for `scalar`, and `0x10 <padding>` plus packed bits for
  `binaryNoRescore` (`util/bson/BsonVectorParser.java`).
- The hash is `Hashing.sha256().hashString(text, UTF_8)` as lowercase hex
  (`AutoEmbeddingDocumentUtils.java:1473`), at `_autoEmbed._hash.<path>` for MV schema version 1
  (`embedding/utils/AutoEmbedFieldMappingCreator.java:357`).
- Filter fields under a `nestedRoot` are written under `_autoEmbed.<path>` instead.
- Empty strings are never sent to the provider, so they get no vector.
- A filter-only update keeps the stored vector and does not call the provider.

## Lease documents

All lease reads and writes use the collection with read concern `linearizable` and read preference
`primary` (`StaticLeaderLeaseManager.java:139`).

| When | Command | Shape | Source |
|---|---|---|---|
| Startup | `find` | `{ find: "auto_embedding_leases", filter: {} }` | `StaticLeaderLeaseManager.java:154` |
| Read one lease | `find` | `filter: { _id: <mv name> }`, first document | `StaticLeaderLeaseManager.java:803` |
| First commit of a generation (leader) | `update` | `{ q: { _id: <mv name> }, u: <lease>, upsert: true }` | `StaticLeaderLeaseManager.java:825` |
| Later commits and status updates (leader) | `update` | `{ q: { $and: [ { _id: <mv name> }, { $or: [ { leaseVersion: <current> }, { $and: [ { leaseVersion: <new> }, { commitInfo: <new commitInfo> } ] } ] } ] }, u: <lease> }`. Zero matches is a fencing rejection. | `StaticLeaderLeaseManager.java:856` |
| Drop a lease (leader) | `delete` | `{ q: { _id: <mv name> }, limit: 1 }` | `StaticLeaderLeaseManager.java:684` |
| Stale lease cleanup | `delete` | `q: { _id, cleanupState: "ELIGIBLE_FOR_CLEANUP", leaseVersion: <expected>, leaseExpiration: { $lt: <cutoff> } }` | `StaticLeaderLeaseManager.java:578` |
| Leases of a deleted index | `find` | `filter: { _id: { $regex: "^<indexId hex>" } }` | `StaticLeaderLeaseManager.java:613` |

`add()` only keeps the lease in memory; the first database write happens on the first commit or
replication status update.

The lease document (`embedding/mongodb/leasing/Lease.java:152`):

| Field | BSON type | Value |
|---|---|---|
| `_id` | string | MV collection name |
| `schemaVersion` | long | `1` |
| `collectionUuid` | string | source collection UUID |
| `collectionName` | string | source collection name |
| `leaseOwner` | string | `localhost` for the static leader |
| `leaseExpiration` | date | now plus 300000 ms at write time |
| `leaseVersion` | long | incremented by each checkpoint update |
| `commitInfo` | string | encoded replication checkpoint |
| `latestIndexDefinitionVersion` | string | |
| `indexDefinitionVersionStatusMap` | document | `{ "<version>": { isQueryable: <bool>, indexStatusCode: "<status>" } }` |
| `materializedViewCollectionMetadata` | document | `{ mvSchemaMetadata: { schemaFieldMapping: { <path>: "_autoEmbed.<path>" }, mvMetadataSchemaVersion: NumberLong(1) }, collectionUuid: <mv uuid string>, collectionName: <mv name> }` |
| `steadyAsOfOplogPosition` | timestamp | optional |
| `cleanupState` | string | `NOT_ELIGIBLE` by default |
| `epoch` | long | optional |

## Not traced in this file

The vector index that serves queries for an auto-embedding index is built from the MV collection
(`replication/mongodb/autoembedding/MaterializedViewManager.java`). The scans and change streams it
opens on the MV collection, and the change stream on the source collection that feeds the
embedding pipeline, are not listed here. The scenarios assert them only through their effects
(results and MV contents).

## Fake embedding provider

mongot talks to Voyage AI through `VoyageClient`
(`embedding/providers/clients/VoyageClient.java`). The fake provider has to accept the request
below and answer in the Voyage response shape.

### Request

- Method and URI: `POST` to `embedding.providerEndpoint`, used as the full URI
  (`VoyageClient.java:743`, `VoyageClient.java:776`). Without the setting, the URI is
  `https://api.voyageai.com/v1/embeddings`.
- Timeout: 30 s on the query tier, 310 s on indexing tiers.
- Headers (`VoyageClient.java:740`):

| Header | Value |
|---|---|
| `Authorization` | `Bearer <key>`: the content of `queryKeyFile` on the query tier, of `indexingKeyFile` otherwise |
| `User-Agent` | `mongot/UNKNOWN (UNKNOWN)` in community, because the client factory gets no mongot metadata |
| `X-Voyage-Model` | the model id, for example `voyage-4` |
| `X-Voyage-Tier` | `query` on the query tier, `document` on indexing tiers |

- Body: a JSON object (`BsonDocument.toJson()` of `VoyageApiSchema.EmbedRequest`), keys in this
  order (`embedding/providers/configs/VoyageApiSchema.java:106`):

| Key | Value |
|---|---|
| `input_type` | `"query"` on the query tier, `"document"` otherwise |
| `model` | model id; on the query tier this is the query `model` override when one is given |
| `input` | array of strings; empty strings are removed |
| `encoding_format` | `"base64"` |
| `truncation` | `false` on the query tier, `true` otherwise |
| `output_dimension` | the field's resolved `numDimensions` |
| `output_dtype` | `"float"` for `float` and `binary`, `"int8"` for `scalar`, `"binary"` for `binaryNoRescore` (`VoyageClient.java:939`) |

Community sends neither `service_tier` nor `metadata`.

Example, indexing three documents of the scenario dataset:

```json
{"input_type": "document", "model": "voyage-4", "input": ["a red bicycle", "a blue car", "a green boat"], "encoding_format": "base64", "truncation": true, "output_dimension": 256, "output_dtype": "float"}
```

### Response

```json
{
  "object": "list",
  "data": [ { "object": "embedding", "embedding": "<base64>", "index": 0 }, ... ],
  "usage": { "total_tokens": 12 }
}
```

- `object`, `data`, `usage.total_tokens` are required; `data[].object`, `data[].embedding` and
  `data[].index` are required (`VoyageApiSchema.java:125`). Unknown keys are allowed.
- `data` is mapped to `input` by position, not by `index`. The fake should return one entry per
  input, in order.
- `embedding` is base64 of the raw values, decoded according to the request's `output_dtype`:
  `float` as little-endian float32 (byte length a multiple of 4), `int8` as one signed byte per
  dimension, `binary` as packed bits where each byte is stored offset by 128
  (`VoyageApiSchema.java:381`).

### Status handling

| Status | Query tier | Indexing tiers | Source |
|---|---|---|---|
| 200 | parse as above | parse as above | |
| 400, body contains `Please lower the number of tokens in the batch` | `EmbeddingProviderBatchingException` | the batch is split once, using a fallback estimate of 0.33 characters per token (`embedding/providers/EmbeddingServiceManager.java:41`), and retried; a second hit is a non-transient batching error | `VoyageClient.java:819` |
| other 400 | each input gets the error `Got invalid request, fail fast and give up retries. Response body: <body>.`; the query fails with `Got error when embedding query: Optional[<that error>]` | transient `HTTP_INVALID_REQUEST`; the index blocks and retries at its checkpoint | `VoyageClient.java:828`, `server/command/search/VectorQueryEmbedder.java:357` |
| 408 | `HttpTimeoutException` | `HttpTimeoutException`, handled like a client-side timeout | `VoyageClient.java:871` |
| 429 | query fails with `Embedding provider rate limit exceeded, retry later` | retried with backoff | `VoyageClient.java:865` |
| other status above 400 | query fails with `Got non OK status from response, status code: <status>` | transient, retried with backoff | `VoyageClient.java:881` |

Indexing retries follow the model config: `maxRetries` 50, `initialRetryWaitMs` 200,
`maxRetryWaitMs` 10000, batches of at most `batchSize` 1000 inputs
(`src/main/resources/config/community/embedding-service-configs.yml`). Query-time embedding is not
retried: one failed request fails the query.

### Models in the community catalog

From `src/main/resources/config/community/embedding-service-configs.yml`:

| Model | outputDimensions | supportedDimensions | quantization | batchTokenLimit |
|---|---|---|---|---|
| `voyage-4-large` | 1024 | 256, 512, 1024, 2048 | float | 120000 |
| `voyage-4` | 1024 | 256, 512, 1024, 2048 | float | 320000 |
| `voyage-4-lite` | 1024 | 256, 512, 1024, 2048 | float | 1000000 |
| `voyage-code-3` | 1024 | 256, 512, 1024, 2048 | float | 120000 |

The three `voyage-4` models may serve as query models for each other's indexes. `voyage-code-3` is
compatible only with itself.
