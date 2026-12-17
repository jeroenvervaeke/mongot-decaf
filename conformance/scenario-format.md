# Scenario format

A scenario is a script with five actors: the mongot under test, a real `mongod` replica set that
mongot replicates from, a gRPC client that plays `mongod` calling mongot, an HTTP client for the
health and metrics ports, and a fake embedding provider.

mongot does not connect to the replica set directly. It connects through a wire-protocol proxy
that forwards every command unchanged, records it for `expectReceived`, and injects faults. The
replica set has 3 nodes. Real events come from real commands such as `replSetStepDown` and
`replSetResizeOplog`; no mongod failpoints are used.

The runner executes the script and checks every `expect`. The same file runs against the Java mongot (to record and check goldens) and against the
Rust mongot (to check conformance).

Scenarios are YAML. BSON values use canonical Extended JSON v2 inside YAML, so types are
explicit: `{$numberLong: "5"}`, `{$numberInt: "5"}`, `{$numberDouble: "1.5"}`,
`{$oid: "..."}`, `{$binary: {base64: "...", subType: "04"}}`. A bare YAML integer means
`int32` and a bare YAML float means `double`.

## File layout

```
conformance/
  scenario-format.md          this file
  base-config.yaml            mongot config every scenario starts from
  scenarios/NN-<area>.yaml    one file per area
  mongod-surface/<area>.md    the commands and shapes mongot sends to mongod in each area
  goldens/<scenario-id>.json  recorded from the Java mongot, never edited by hand
  fixtures/<name>.yaml         how to produce a fixture: a scenario with setup and steps, no expect
  fixtures/<name>.tar.zst      the data directory it produced, made by `runner fixture <name>`
```

## A scenario file

```yaml
area: cursors
description: One line on what this file covers.
scenarios:
  - id: cursors.getmore.unknown-cursor      # unique, dotted: <area>.<topic>.<case>
    title: getMore for a cursor id this stream never created fails in-band
    source:                                 # code that defines the expected behaviour
      - src/main/java/com/xgen/mongot/server/command/search/GetMoreCommand.java
    tags: [protocol, error]                 # free form; see "Tags"
    setup: { ... }                          # optional, see "Setup"
    steps: [ ... ]                          # required, run in order
```

Every expectation must be traceable to code. `source` lists the files that define the behaviour.
When one step depends on a specific line, add a YAML comment with `path:line` next to it.

## Setup

```yaml
setup:
  mongot:
    config: { ... }          # deep-merged over base-config.yaml
    flags: [ "--internalListAllIndexesForTesting" ]
  mongod:                    # initial state of the replica set
    topology: replicaSet     # the only value; router behaviour is simulated by faulting getCmdLineOpts
    collections:
      - ns: test.movies
        uuid: "c0ffee00-0000-4000-8000-000000000001"   # optional, generated if absent
        docs:
          - { _id: 1, title: "The Godfather", year: 1972 }
    views:
      - ns: test.recent_movies
        viewOn: movies
        pipeline: [ { $match: { year: { $gte: 2000 } } } ]
  indexes:                   # shortcut: create through manageSearchIndex, then wait for READY
    - ns: test.movies
      name: default
      type: search           # search | vectorSearch
      definition: { mappings: { dynamic: true } }
  embedding:                 # fake provider; omit when the scenario does not embed
    model: voyage-3-lite
    dimensions: 8
    vector: hash             # deterministic: vector derived from SHA-256 of the text, see below
    vectors:                 # optional explicit vectors for texts, so a scenario can control similarity
      "a red bicycle": [1, 0, 0, 0, 0, 0, 0, 0]
```

## Steps

Each step is a map with exactly one action key, and optionally `expect`, `capture` and `note`.

### `client`: mongod calling mongot over gRPC

```yaml
- client:
    stream: s1                    # named bidi stream; opened on first use
    method: search                # search | vectorSearch | command (OP_MSG) | manage (unary)
    headers: { mongodb-wireversion: "21" }   # optional, see "Default request headers"
    send: { search: movies, $db: test, collectionUUID: { $uuid: "..." }, query: { ... } }
  expect:
    reply: { ... }                # BSON reply, matched with the rules below
    grpcStatus: OK                # or UNAVAILABLE, RESOURCE_EXHAUSTED, FAILED_PRECONDITION, ...
    grpcMessage: { $$contains: "..." }
    headers: { mongodb-maxwireversion: "26" }
  capture: { cid: reply.cursor.id }    # save values for later steps
```

`method` names the gRPC method, and the command is the first key of `send`, as in mongot itself:

| `method` | gRPC method | Payload |
|---|---|---|
| `search` | `mongodb.BsonCommandService/search` (bidi) | raw BSON |
| `vectorSearch` | `mongodb.BsonCommandService/vectorSearch` (bidi) | raw BSON |
| `manage` | `mongodb.BsonCommandService/manageSearchIndex` (unary) | raw BSON |
| `command` | `mongodb.CommandService/UnauthenticatedCommandStream` (bidi) | OP_MSG |
| `commandAuthenticated` | `mongodb.CommandService/AuthenticatedCommandStream` (bidi) | OP_MSG |
| `health` | `grpc.health.v1.Health/Check` (unary) | protobuf |

`getMore` and `killCursors` go on the same stream and method as the `search` that created the
cursor, because cursors belong to their stream. A stream that has ended with a status takes no more messages, so
the next send on its name opens a new stream, as mongod would; that is what lets a `wait.until`
repeat a search that got `UNAVAILABLE`. For unary methods `stream` is ignored. Other stream
actions:

```yaml
- client: { stream: s1, halfClose: true }
- client: { stream: s1, cancel: true }
- client: { stream: s1, expectClosed: { grpcStatus: OK } }
```

### `mongod`: change the replica set's data or behaviour

Data steps run as real commands on the primary with `w: majority`, so mongot sees them through its
real change streams and scans.

```yaml
- mongod: { insert: { ns: test.movies, docs: [ { _id: 2, title: "Heat" } ] } }
- mongod: { update: { ns: test.movies, filter: { _id: 2 }, update: { $set: { year: 1995 } } } }
- mongod: { replace: { ns: test.movies, filter: { _id: 2 }, doc: { _id: 2, title: "Heat (1995)" } } }
- mongod: { delete: { ns: test.movies, filter: { _id: 2 } } }
- mongod: { dropCollection: { ns: test.movies } }
- mongod: { renameCollection: { from: test.movies, to: test.films } }
- mongod: { dropDatabase: { db: test } }
- mongod: { transaction: [ { insert: ... }, { update: ... } ] }   # one optime, several events
- mongod: { stepDown: {} }        # replSetStepDown on the primary; a new primary is elected
- mongod: { truncateOplogBefore: now }   # resize the oplog to its minimum and write filler until
                                         # older entries roll off, so old resume tokens fail with 286
```

Fault injection: the next matching command gets the scripted reply instead of a real one. The
proxy injects every fault, so the reply is exactly what the scenario writes, including `errmsg`
and `errorLabels`. mongod's own `failCommand` failpoint is not used for faults, because it cannot
set `errmsg` and it would also fire for the runner's own commands.

```yaml
- mongod:
    fault:
      match: { command: aggregate, pipeline0: $changeStream }   # see "Command matchers"
      times: 1                        # or "always"
      reply: { ok: 0, code: 286, codeName: ChangeStreamHistoryLost, errmsg: "..." }
      # or: delayMs: 5000   or: closeConnection: true
```

Assertions on what mongot sent to mongod, taken from the proxy's recording:

```yaml
- mongod:
    expectReceived:
      match: { command: aggregate, ns: test.movies, pipeline0: $changeStream }
      count: { $$gte: 1 }
      last: { pipeline: [ { $changeStream: { startAfter: { $$ref: token1 } } }, { $$rest: true } ] }
      # first, last and every recorded command body are matched partially: listed keys must
      # match, other keys are ignored. Replies to the client are strict.
```

Command matchers: `command` is the first key, `ns` is `$db` plus the command's collection,
`pipeline0` is the first stage name of an aggregate, and in `expectReceived` `member: primary` or
`member: secondary` keeps the commands that reached the member that is primary when the step runs,
or any other member. Anything else is matched against the command body with the matching rules
below.

### `mongot`: control the process

```yaml
- mongot: restart          # graceful stop (SIGTERM), start with the same data directory
- mongot: kill             # SIGKILL, then start with the same data directory
- mongot: stop
- mongot: start            # returns once the gRPC port completes an HTTP/2 handshake
- mongot: { start: { noWait: true } }   # returns once the container runs; extraArgs and noConfig also go here
- mongot: { startExpectFailure: { exitCode: { $$ne: 0 }, stderr: { $$contains: "..." } } }
- mongot: { replaceDataDir: upgrade/java-reference-default-on-test-movies }   # unpacks fixtures/<name>.tar.zst into the data volume, restores its catalog export and rolls the oplog over; a running mongot is restarted, a stopped one stays stopped
```

### `wait`: poll until a condition holds

```yaml
- wait: { index: { ns: test.movies, name: default, status: READY }, timeoutMs: 30000 }
- wait:
    until:                       # repeat a client step until its expect passes
      client: { stream: w, method: search, send: { ... } }
      expect: { reply: { $$partial: { cursor: { $$partial: { nextBatch: { $$len: 2 } } } } } }
    timeoutMs: 10000
- wait: { ms: 1500 }             # only to cross a configured interval, never to "let things settle"
```

The `index` form and the `setup.indexes` shortcut poll `$listSearchIndexes` through `manageSearchIndex` and compare the
user-visible status: `PENDING`, `BUILDING`, `READY`, `STALE`, `FAILED` or `DOES_NOT_EXIST`. In
community these statuses are cached and refreshed every 30 s, so scenarios that wait on a status
start mongot with `--internalListAllIndexesForTesting`, which refreshes them every 2 s
(`OnPremMongotBootstrapper.java`). The runner does not add the flag itself, because it also adds
`numDocs` to list replies. Without the flag, the shortcut waits up to 60 s.

### Default request headers

On `mongodb.CommandService` streams the client sends `mongodb-wireversion: "26"`, the highest value
mongot accepts. On `mongodb.BsonCommandService` it sends no `mongodb-*` headers. A scenario's
`headers` are merged over these defaults.

### `http`, `embedding` and `files`

```yaml
- http: { get: /health, port: healthCheck }
  expect: { status: 200, json: { status: SERVING } }
- http: { get: /metrics, port: metrics }
  expect: { status: 200, text: { $$contains: "mongot_" } }
- embedding: { fault: { times: 2, status: 429 } }
- embedding: { expectReceived: { count: 1, last: { input: [ "a red bicycle" ], input_type: query } } }
- files: { expectExists: "<dataDir>/configJournal.json" }
```

An `http` result names its response headers in lowercase, as HTTP/2 does and the client
reports them for HTTP/1.1 too.

## Matching rules

A plain value matches only an equal value of the same BSON type. Documents match key by key, in
any order, and extra keys in the actual document fail the match. That is strict on purpose,
because the target is full compliance. Arrays match element by element, in order.

Operators use a `$$` prefix so they cannot clash with mongot's own `$`-fields.

| Operator | Meaning |
|---|---|
| `$$any` | Any value, but the key must be present |
| `$$absent` | The key must not be present |
| `$$type: long` | Any value of this BSON type (`int`, `long`, `double`, `string`, `object`, `array`, `binData`, `bool`, `null`, `date`, `timestamp`, `objectId`) |
| `$$eq`, `$$ne`, `$$gt`, `$$gte`, `$$lt`, `$$lte` | Comparison, same numeric type required |
| `$$contains: "text"` | String contains text |
| `$$regex: "..."` | String matches |
| `$$len: n` | Array or string length |
| `$$unordered: [ ... ]` | Array with these elements in any order |
| `$$oneOf: [ ... ]` | Matches at least one of these templates. Only for values the reference really returns in more than one way, with a comment that says why |
| `$$partial: { ... }` | Document match that ignores extra keys. Use only for fields that are out of scope for the scenario |
| `$$rest: true` | Inside an array: the remaining elements are not checked |
| `$$ref: name` | The value captured earlier under `name` |
| `$$golden` | The value recorded from the Java mongot for this path, compared exactly |
| `$$golden: { tolerance: { ulps: 4 } }` | Golden, with a tolerance. Every use must have a comment that explains why exact matching is impossible |

### Hand-written values and goldens

Write the value by hand whenever the code determines it exactly: reply shapes, cursor ids being
0 or not, error codes and messages, which `_id`s match, result order under an explicit sort,
counts, facet buckets, index status, and what mongot sends to `mongod`.

Use `$$golden` only where a hand-written value would mean recomputing Lucene: `$searchScore`,
order among results that are ordered by score, highlight fragments and scores, `scoreDetails`,
explain timings and plan shapes. A golden is taken from the Java mongot by running the scenario in
record mode. The runner records every scenario twice, from a fresh data directory each time. A
golden value that differs between the two Java runs is reported as nondeterministic, and the
scenario author has to make it deterministic or match it with a narrower operator.

## Tags

| Tag | Meaning |
|---|---|
| `protocol` | Wire shape, headers, cursor rules |
| `error` | An error path |
| `replication` | Depends on change stream or scan behaviour |
| `fault` | Uses fault injection |
| `restart` | Restarts or kills mongot |
| `golden` | Contains `$$golden` |
| `slow` | Needs more than 10 s, for example to cross an idle timeout |
| `analysis` | Observes analyzer output through search results |
| `needs-hook` | Uses an extension from "Extensions" below that the first runner version may not have yet |
| `upgrade` | Starts on a data volume made by the reference Java image; part of the drop-in upgrade contract (chapter 17) |
| `quarantine` | Failed the stability gate on the Java mongot (see chapter 17); excluded from the pass count until fixed |

## Extensions

The scenario authors needed more than the core steps above. The steps and operators below are
part of the format. Scenarios that use them carry the `needs-hook` tag so a runner can be built in
stages, but a complete runner supports all of them.

### General rules

- **Operators without an argument** are written `{ $$any: true }`, `{ $$absent: true }` and
  `{ $$golden: true }`.
- **`$$ref` works everywhere**, including inside `send`, `mongod` data steps and fault replies.
- **`$$golden` inside `$$unordered`** is keyed by the element's `_id`, so a golden score follows
  its document whatever position the document has.
- **Driver envelope.** Before a recorded command is matched, the runner removes the fields the
  driver adds to every command: `lsid`, `txnNumber`, `$clusterTime`, `$readPreference`,
  `apiVersion`, `apiStrict`, `apiDeprecationErrors` and `signature`. `$db` is kept. A field the
  expectation (`first` or `last`) names at its top level is kept too, so a scenario can check, for
  example, that a command carries an explicit `lsid`. The rest of a
  recorded command is matched partially (see `expectReceived`), and nested documents inside it are
  strict unless wrapped in `$$partial`.
- **Runner-produced numbers.** Counts, lengths, exit codes and HTTP statuses are produced by the
  runner, not read from BSON. They compare by numeric value with any number in the scenario. The
  same-type rule applies only to values that mongot or mongod sent.
- **Handshake and auth are driver behaviour.** The Java driver sends `isMaster` or `hello` with
  `speculativeAuthenticate`, and another driver may send separate `saslStart` commands. Scenarios
  match the outcome of authentication, not its command sequence.
- **Fixed collection UUIDs.** When a scenario gives `uuid`, the runner creates the collection with
  that UUID through `applyOps` with a `create` entry and `ui`. If the server rejects that, the
  runner creates the collection normally and replaces the scenario's UUID everywhere in the
  scenario with the real one.
- **`wait.until`** accepts any single step (`client`, `http`, `mongod`, `embedding`, `logs`) with
  its `expect`.

### Generated values

```yaml
{ $$repeat: { string: "ab", times: 1000 } }        # "abab...", 2,000 characters
{ $$fill: { char: "x", bytes: 2048 } }             # a string of exactly 2,048 UTF-8 bytes
```

Both can be used in `send`, in documents and in expectations.

### More `client` options

```yaml
- client: { stream: s1, method: command, sendRaw: { hex: "..." } }   # exact bytes as one message
  expect: { opMsg: { header: { responseTo: 17 }, sections: [ ... ] } }
- client: { stream: s1, method: health, send: { service: "" } }     # grpc.health.v1.Health/Check
  expect: { reply: { status: SERVING } }
- client: { stream: s1, method: commandAuthenticated, send: { ... } } # AuthenticatedCommandStream
- client: { stream: s1, method: { fullName: "mongodb.CommandService/Nope" }, send: { ... } }
- client: { stream: s1, authority: "mongot-shadow:27028", ... }    # :authority of the stream
- client: { stream: s1, tls: { caFile: ..., certificateKeyFile: ... }, ... }
- client: { stream: s1, async: true, send: { ... } }   # do not wait for the reply
- client: { stream: s1, awaitReply: true }             # collect the reply of the last async send
  expect: { reply: { ... } }
```

A header set to `null` in `headers` removes that default header.

### Golden files

`goldens/<scenario-id>.json` maps a step to the values recorded for it:

```json
{ "steps": { "4": { "reply.cursor.nextBatch[_id=1].$searchScore": 2.3025851249694824 } } }
```

The key is the step's position in `steps`, counted from 0. Paths are dotted. Inside `$$unordered`
an element is addressed as `[_id=<value>]`, with the `_id` in relaxed Extended JSON written without
spaces, for example `[_id=1]` or `[_id={"$oid":"5f00..."}]`. For a
`wait.until` step, the values of the last iteration are recorded. Values are stored in canonical
Extended JSON, so BSON types survive.

### More `mongot` steps and setup

```yaml
setup:
  mongot:
    noStart: true                       # setup does not start mongot; a step does
    flags: [ "--internalListAllIndexesForTesting" ]
    featureFlags: { <staticFlagName>: true }                 # test-only override, see below
    dynamicFeatureFlags: { <dynamicFlagName>: true }         # test-only override, see below
  files:                                # written before mongot starts
    - path: "<secretsDir>/voyage-query-key"
      content: "test-key"
      mode: "0600"

steps:
  - mongot: { restartWithConfig: { <config merged over the current one> } }
  - mongot: { stopAsync: true }         # SIGTERM, continue without waiting for exit
  - mongot: { signal: SIGTERM }
  - mongot: { expectExit: { exitCode: 0, timeoutMs: 30000 } }
  - mongot: { run: { args: [ "--help" ] } }        # run once with raw argv, no generated config
    expect: { exitCode: 0, stdout: { $$contains: "Usage" } }
  - mongot: { startExpectFailure: { exitCode: 1, log: { $$partial: { msg: { $$contains: "..." } } } } }
  - hook: { health: unhealthy }         # test-only: force the health manager to NOT_SERVING
```

`start` and `restart` finish when mongot's gRPC port accepts a TCP connection, with a 60 s timeout.
Anything later, such as `/ready` or an index status, is an explicit `wait`. `stop` and `restart`
send SIGTERM and wait up to 30 s for the exit; if mongot is still running, the step fails and the
runner kills it. `kill` sends SIGKILL.

Placeholders filled in by the runner are paths inside the mongot container, or container names
and ports on the test network (chapter 17, "Container manager"): `<dataDir>` is `/data/mongot`,
`<secretsDir>` is `/conformance/secrets`, `<passwordFile>` is `/conformance/pwfile`, and
`<grpcPort>`, `<healthPort>` and `<metricsPort>` are 27028, 8080 and 9946. The full list: `<dataDir>`, `<secretsDir>`, `<passwordFile>`,
`<configFile>` (`/conformance/config.yml`, the rendered config), `<fixtures>`
(`/conformance/fixtures`), `<mongotUserPassword>` (the content of `<passwordFile>`),
`<embeddingUrl>`, `<grpcPort>`, `<healthPort>`, `<metricsPort>` and `<proxySeedList>`. In a YAML
list position `<proxySeedList>` becomes a list of `host:port` strings; inside a string it becomes
the same entries joined with commas. In a mongot argument (`flags`, `extraArgs`) it repeats the argument once per entry,
because picocli takes a list option once per value. The embedding endpoint is set with `providerEndpoint` in the embedding service config or with
`--embeddingProviderEndpoint`. The fake provider serves plain HTTP, so `<embeddingUrl>` is an
`http://` URL; scenarios that embed set it, the base config does not.

`featureFlags`, `dynamicFeatureFlags` and `hook` need a test-only interface in the binary under
test. The community build hard-codes its static feature flags (`FeatureFlags.communityDefaults()` in
`MongotCommunity.java`) and has no config key for dynamic flags. So the Rust project's repository,
which holds this suite, will carry a patch, `conformance/patches/test-overrides.patch` (not written
yet), and the runner builds a second
Java image from the mongot commit pinned in [reference.yaml](reference.yaml) with it applied. The
patched image carries the label `conformance.test-overrides=1`. The official image is the reference
for every scenario; the patched image is the reference only for scenarios that use these keys, and
the runner refuses to run those against an image without the label. The patch may only read the
overrides and set flag values and the health state; its review checks that it changes no other code
path. The Rust image accepts the same interface:

- `--internalTestOverrides <file>` reads a YAML file `{ featureFlags: {...}, dynamicFeatureFlags: {...} }`
  at startup. The runner writes the file to `/conformance/overrides.yml` from the scenario's setup.
- With that option set, the health check server also serves `POST /internal/test/health` with body
  `{ "state": "unhealthy" | "healthy" }`. A `hook: { health: ... }` step calls it.

### More `mongod` steps and setup

```yaml
setup:
  mongod:
    users: [ { user: mongotUser, pwd: "<generated>", roles: [ searchCoordinator ] } ]
    tls: { mode: requireTLS }
    collections:
      - ns: test.big
        collation: { locale: fr }
        generate: { count: 600, doc: { pad: { $$fill: { char: "x", bytes: 1048576 } } } }

steps:
  - mongod: { insertGenerated: { ns: test.movies, count: 10000, doc: { title: "t" } } }
  - mongod: { renameCollection: { from: test.a, to: test.b, dropTarget: true } }
  - mongod: { find: { ns: __mdb_internal_search.indexCatalog, filter: {} } }
    expect: { docs: [ ... ] }
  - mongod: { adminCommand: { setParameter: 1, notablescan: true } }   # runs on every member; the reset restores it
  - mongod: { adminCommand: { setQuerySettings: { ... }, settings: { reject: true } } }   # any other command runs on the primary; the result is { reply }; the reset removes query settings
  - mongod: { stopMember: primary }     # primary | secondary | all; real process stop
  - mongod: { startMember: all }
  - mongod: { restartMember: primary }
  - mongod: { clearFaults: true }       # removes every armed fault, including times: always, and ends the delay of requests a fault holds
  - mongod: { mark: afterRestart }      # names a point in the proxy recording
  - mongod:
      expectReceived:
        since: afterRestart             # only commands after the mark
        match: { command: aggregate }
        first: { ... }                  # the first match, next to last
        count: { $$gte: 1 }
    capture: { token: last.pipeline.0.$changeStream.startAfter }   # capture sits at step level
  - mongod:
      fault:
        match: { command: getMore }
        times: 1
        delayMs: 5000                   # with reply: wait, then reply
        reply: { ... }
        transformReply: { set: { "cursor.postBatchResumeToken": null } }   # edit the real reply
```

Several mongot components send the same admin commands (`buildInfo`,
`replSetGetStatus`, `listCollections`). A `times: 1` fault on those can be consumed by the wrong
component, so use `times: always` followed by `clearFaults`.

### `embedding`, `logs` and `files`

```yaml
- embedding: { fault: { times: 2, status: 400, body: { detail: "Please lower the number of tokens in the batch." }, delayMs: 0 } }
- embedding: { expectReceived: { count: 1, last: { ... }, lastHeaders: { $$partial: { authorization: "Bearer test-key" } } } }
- logs: { expectLine: { $$partial: { msg: { $$contains: "..." } } }, timeoutMs: 30000 }
- logs: { expectNoLine: { $$partial: { level: ERROR } } }
- files: { write: { path: "<dataDir>/configJournal.json", content: "..." } }
- files: { patchJson: { path: "<dataDir>/configJournal.json", set: { "version": 99 } } }
- files: { expectAbsent: "<dataDir>/x" }
- files: { expectJson: { path: "...", json: { ... } } }
- files: { expectMatch: { path: "...", regex: "..." } }
```

`lastHeaders` names are lowercase, as the fake provider stores them.

`logs` reads mongot's stdout, where it writes JSON log lines, unless `source` names a log file.
Every `start` and `restart` runs mongot in a new container, so `logs` covers only the current
process; lines from before a restart are gone.

### `http`

```yaml
- http: { method: POST, path: /health, port: healthCheck, tls: { caFile: ... } }
  expect: { status: { $$type: int } }   # the transport scenarios pin the exact codes
```

### Versions, views, capture paths and more types

```yaml
setup:
  mongod:
    minVersion: "8.1"          # skip the scenario on older servers in the CI version matrix
  indexes:
    - ns: test.recent_movies   # an index on a view: ns is the view, view names its pipeline
      view: { name: recent_movies, effectivePipeline: [ { $match: { year: { $gte: 2000 } } } ] }
      name: default
      type: search
      definition: { mappings: { dynamic: true } }
```

Capture and `$$golden` paths are dotted, with array positions as numbers:
`reply.cursor.nextBatch.2.$searchSequenceToken`.

`$$type` also accepts `minKey`, `maxKey`, `decimal` and `regex`.

Scenarios may share setup through YAML anchors and merge keys (`<<: *movies_setup`) inside one
file. The `golden` tag is required on every scenario that uses `$$golden`.

### The hash vector

For a text `t` and `dimensions` `d`, element `i` (from 0) of the fake provider's vector is
`(b - 127.5) / 127.5`, where `b` is byte `i mod 32` of `SHA-256(t + "#" + floor(i / 32))` and `t`
is UTF-8. The vector is then scaled to unit length. Scenarios that check exact scores give their
vectors in `vectors` instead, so they don't depend on this algorithm.

### Smaller extensions

Scenarios use these; a complete runner supports them.

- Several comparison operators can share one mapping, and all of them must hold:
  `{ $$gte: { $numberLong: "2" }, $$lte: { $numberLong: "8" } }`.
- `$$regex` uses Java regular expression syntax, including look-around.
- A scenario can have a `note`, like a step.
- `update` takes `multi: true` to update every matching document.
- `fault.transformReply` takes `unset: [ "<dotted path>", ... ]` next to `set`.
- `find` takes `db` and `collection` instead of `ns`, and `collection` may be a `$$ref`.
- In an expectation, `{{name}}` inside a string key or a string value is replaced with the
  captured string, or the hex of a captured ObjectId, before matching.
- `generate` and `insertGenerated` give each document an int32 `_id`: its position, counted
  from 1. The rest of the document is `doc`.
