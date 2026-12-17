# Workload format

A workload says which data to load, which index to build, which load to apply and what to measure.
The harness runs it on two binaries in alternating rounds and compares them with the pass rules in
[18-performance-benchmarks.md](../18-performance-benchmarks.md). Workloads are YAML. BSON values use
canonical Extended JSON, as in the conformance scenarios.

```yaml
id: text-latency-mix
title: Latency of a realistic text query mix at fixed arrival rates
dataset: text-wikipedia                 # see the dataset table in chapter 18
mongot:
  config: { ... }                     # merged over conformance/base-config.yaml
index:
  ns: bench.passages
  name: default
  type: search                        # search | vectorSearch
  definition: { ... }
  from: build                         # build: create and wait for READY before warm-up
                                      # fixture: start on a prepared data directory (fixtures/<name>)
rounds: 5                             # pairs of rounds, one per binary each; at least 5 to be gated
warmup: { durationSec: 300, rate: 200 }
phases:
  - name: rate-200
    durationSec: 600
    load:
      queries: { mix: textMix, rate: 200 }      # queries per second, open loop
  - name: rate-800
    durationSec: 600
    load:
      queries: { mix: textMix, rate: 800 }
      writes: { kind: update, rate: 100 }        # optional concurrent writes to the same collection
mixes:
  textMix:
    - weight: 40
      class: text-single-term
      query: { text: { query: { $gen: term }, path: body } }
    - weight: 20
      class: phrase
      query: { phrase: { query: { $gen: { phrase: { words: 2 } } }, path: body } }
measure: [ latency, throughput, resources, shedding ]
correctnessSample: 0.01               # fraction of replies compared between the two binaries
```

## Query templates and generators

A query in a mix is the body of `$search` or `$vectorSearch` (the `query` field of the `search`
command, or the inline fields of `vectorSearch`). The harness wraps it in the command envelope and
sends it over gRPC; in end-to-end mode it sends `[{ $search: <query> }, { $limit: <limit> }]`
through `mongod`.

`$gen` values are filled per request from a generator seeded with the workload id and the pair
index, so both rounds of a pair get the same stream. Arrivals follow a Poisson process at the
phase's rate, drawn from the same seed, so both rounds also send at the same offsets from the
phase start.

| Generator | Produces |
|---|---|
| `term` | One term from the dataset's term pool (`vocabulary` in [datasets.yaml](datasets.yaml)), weighted by document frequency |
| `{ term: { rare: true } }` | A term from the lowest 10% of the pool by document frequency |
| `{ term: { hits: [lo, hi] } }` | A pool term whose hit count is between `lo` and `hi` |
| `{ phrase: { words: n } }` | n consecutive words taken from a random document |
| `{ prefix: { len: n } }` | The first n characters of a sampled term |
| `{ number: { field, quantile: [lo, hi] } }` | A value between the given quantiles of a numeric field |
| `{ date: { field, quantile: [lo, hi] } }` | The same for dates |
| `{ vector: { set: queries } }` | The next vector from the dataset's held-out query set (1,000 vectors, see chapter 18) |
| `{ choice: [ ... ] }` | One of the listed values |
| `{ searchAfter: { page: n } }` | A token for page n of a stored pagination walk, see below |

`{ $dataset: <key> }` inserts a property of the dataset, such as `dimensions`, `vectorField` or
`similarity`, so one workload can run on several vector datasets.

### Pagination walks

Tokens differ between binaries, so they are fetched per binary in an untimed setup step before
warm-up. For each of the first 100 terms of the pool, in seeded order, that have more than
`limit` times the deepest page hits, the harness runs the mix
entry's query without `searchAfter`, pages through it with `limit` documents per page, and stores
the token at every page it needs. A request with `{ searchAfter: { page: n } }` picks one of those
terms and uses both that term and its page-n token, so `$gen: term` in the same entry is bound to
the walk's term.

### Draining cursors

With `drainCursor: true`, each query is followed by `getMore` until the cursor is exhausted. Use it
with `{ term: { hits: [...] } }` so the work per query is bounded. At most 50 drains are in
flight; an arrival beyond that is counted as dropped. The first batch goes into the entry's class
histogram, and every `getMore` batch into a separate `<class>.getMore` histogram.

## Measures

| Measure | What the harness records |
|---|---|
| `latency` | HDR histogram per query class from scheduled send time to last byte of the reply, direct and end to end |
| `throughput` | Completed queries per second; for ramp phases, the highest rate where p99 is under `budgetMs` |
| `shedding` | Replies with code 489 or gRPC `RESOURCE_EXHAUSTED`, and the rate at which they start |
| `recall` | recall@k against the dataset's exact ground truth |
| `syncTime` | Time from `createSearchIndexes` to `READY`, and documents per second during the scan |
| `visibility` | Time from a write's `w: majority` acknowledgement to the first query that returns it. The probe inserts a document with a unique token in the `probe` field and queries the workload's index with `{ text: { query: <token>, path: probe } }` every 10 ms, so the index must map `probe` as a string. After 60 s it gives up and counts an error |
| `resources` | Resident memory sampled every second, CPU seconds, index size on disk, open file descriptors |
| `startup` | Time from process start to gRPC port open, and to `READY` for every index |

## Ramp phases

```yaml
  - name: ramp
    ramp: { from: 100, to: 5000, step: 100, stepSec: 60, budgetMs: 50 }
    load: { queries: { mix: textMix } }
```

The harness raises the arrival rate step by step until p99 passes `budgetMs` (or errors pass 1%),
then bisects between the last passing and the first failing rate, holding each rate for `stepSec`,
until the two are within 1% of each other. The result is the last passing rate. Only the first
crossing counts; a later step that passes again is ignored.

## More keys

| Key | Where | Meaning |
|---|---|---|
| `dataset: { id, count, collections }` | workload | A generated dataset with parameters; a plain string names a prepared dataset |
| `vectorQuery` | mix entry | Like `query`, but the body of a `vectorSearch` command |
| `load.writes: { kind, rate }` | phase | Concurrent writes. `kind` is `insert`, `update`, `delete` or `mixed` (50% inserts, 40% updates, 10% deletes). The shape of inserted documents and the updated field come from the dataset's `writes` entry in [datasets.yaml](datasets.yaml) |
| `load.probe: { rate }` | phase | Inserts a document with a unique token at this rate and measures the time until a query finds it (`visibility`) |
| `load.queries.drainCursor: true` | phase | Each query is followed by `getMore` until the cursor is exhausted, and each batch is timed |
| `load.createIndex: { name, definition }` | phase | Creates a second index on the same collection when the phase starts |
| `action: restart` or `action: kill` | phase | Restarts mongot with SIGTERM or SIGKILL, then measures `startup` |
| `embedding: { latencyMs, rateLimitPerSec, dimensions }` | workload | Settings of the fake embedding provider; the harness also writes the key files and sets `providerEndpoint` |
| `index.from: fixture` | workload | Start on a prepared data directory built once per binary, so query workloads do not rebuild the index every round |
| `x-<name>` | file | Top-level keys starting with `x-` hold YAML anchors and are ignored |
| `limit` | mix entry | Documents per query, sent as `cursorOptions.docsRequested` in direct mode and as `$limit` end to end. Default 10 |
| `report: true` | workload | Measured and reported, never gated, for workloads with too few rounds |
| `warmup` | workload | Takes `durationSec` plus any `load` keys of a phase; `rate` is short for `load.queries.rate` with the first mix |
| `ns` with `*` | index | With a dataset that has `collections: n`, one index per collection: `bench.crud_*` stands for `bench.crud_1` to `bench.crud_n` |
| `until: { indexReady: <name>, maxSec }` | phase | The phase lasts at least `durationSec` and until the named index is `READY`, at most `maxSec`; reaching `maxSec` fails the workload |
| `embedding.rateLimitPerSec` | workload | Requests per second the fake provider accepts; it answers 429 beyond that. Batch size is mongot's choice, so throughput under the cap is mongot behaviour and is gated |
