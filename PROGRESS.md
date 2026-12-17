# Progress

Phase 1: the conformance runner and the benchmark harness. Each milestone lists the command
that proves it, the decisive output lines and the scenarios changed. Every scenario change has a
row with its reason in `conformance/CHANGES.md`.

The reference images are pinned in `conformance/reference.yaml`: the official mongot image
(v1.80.0, commit `f3e432cb`), and mongod 9.0.9 and 8.0.40.

## Milestone 1: runner core

Target: `01-transport.yaml` and `02-cursors.yaml`, without `needs-hook` scenarios, on both
mongod versions.

```
runner check --file 01-transport --file 02-cursors --skip-tag needs-hook --jobs 8 --mongod-version 9.0.9
163 passed, 0 failed, 24 skipped in 564s

runner check --file 01-transport --file 02-cursors --skip-tag needs-hook --jobs 8 --mongod-version 8.0.40
162 passed, 1 failed, 24 skipped in 566s
  failed: transport.envoy.index-unavailable-retry-flag-off
```

The failure was a 30 s wait against a status that refreshes every 30 s. After the timeout was
raised to 60 s:

```
runner check --file 01-transport --id transport.envoy.index-unavailable-retry-flag-off --mongod-version 8.0.40
PASS transport.envoy.index-unavailable-retry-flag-off (33.3s)
```

Goldens for the four `golden` scenarios in 02 were recorded with
`runner record --file 02-cursors --skip-tag needs-hook --jobs 4`, which runs each scenario twice
and writes the goldens only when both runs agree. They are in `conformance/goldens/`.

Scenarios changed:

- `transport.*` metric regexes: the `mongot_` prefix (`PrometheusServer.java:310`).
- `transport.envoy.index-unavailable-retry-flag-off`: index wait timeout 60 s
  (`OnPremMongotBootstrapper.java:944-945`).
- Nine `wait.until` conditions in `02-cursors.yaml`: wrapped in `$$partial`, because a strict
  reply match could never hold; the step after each wait still checks the full reply.
- `cursors.explain.execution-stats-8-1`, `-before-8-1`, `-unknown-version`: the golden explain
  was nondeterministic (timings, per-segment scorer counts, page faults, CPU time); they now
  check the plan root, section names and index name.

Shared files changed: `conformance/base-config.yaml` binds mongot on `0.0.0.0`, because the
runner reaches it through published Docker ports. `conformance/scenario-format.md` states how
generated documents get their `_id`.

## Milestone 2: replica set, proxy and files 03-05

Target: `03-index-management.yaml`, `04-initial-sync.yaml` and `05-steady-state.yaml` on both
mongod versions. The runner starts a three-member replica set per scenario, puts a recording and
fault-injecting proxy between mongot and mongod, and runs each mongot in a fresh container.

```
runner check --jobs 1 --mongod-version 9.0.9 --file 03-index-management
122 passed, 0 failed, 0 skipped in 1113s
runner check --jobs 1 --mongod-version 9.0.9 --file 04-initial-sync
145 passed, 0 failed, 0 skipped in 4909s
runner check --jobs 1 --mongod-version 9.0.9 --file 05-steady-state
97 passed, 0 failed, 0 skipped in 3518s

runner check --jobs 1 --mongod-version 8.0.40 --file 03-index-management
122 passed, 0 failed, 0 skipped in 1086s
runner check --jobs 1 --mongod-version 8.0.40 --file 04-initial-sync
145 passed, 0 failed, 0 skipped in 4845s
runner check --jobs 1 --mongod-version 8.0.40 --file 05-steady-state
97 passed, 0 failed, 0 skipped in 3530s
```

Peak resident memory of one runner process over all of file 04 was 1.78 GiB (sampled every 10 s).

Scenarios changed: see `conformance/CHANGES.md`, the rows for `initial-sync.*`, `steady-state.*`
and `index-management.*`. The ones that changed what a scenario waits for, rather than what it
expects, are `initial-sync.real.rename-during-change-stream` (waits for the change stream on the
renamed collection) and `initial-sync.fault.initial-sync-id-mismatch-code` (arms the fault before
the kill).

## Milestone 3: goldens for 06-09

`runner record --file <file> --jobs 1` for every file with `golden` scenarios. Each scenario runs
twice and its golden is written only when both runs agree; a mismatch is reported as
NONDETERMINISTIC and was fixed in the scenario instead (`query.score.text-relevance-golden`,
`query.score-details.dismax`, `vector.autoembed.lease.write-commands`,
`vector.autoembed.mv.write-shape`).

```
scenarios with $$golden: 244, golden files: 244, missing: 0, orphaned: 0
```

## Milestone 4: image-check

```
runner image-check
PASS linux/amd64 config: entrypoint, cmd, user, working directory, volumes and ports match
PASS linux/arm64 config: entrypoint, cmd, user, working directory, volumes and ports match
PASS linux/amd64 start: /health answered 200 after 2.4s with the image's own entrypoint
image-check passed: mongodb/mongodb-community-search@sha256:4eab2db5e2516124ca1a0d7cd28cc7061ac331e05f352a9e99f943c0baba8812 is a drop-in replacement
```

## Milestone 5: patched image

```
runner build-reference
Successfully built 2d7a824d2c9e
built mongot-conformance/test-overrides:f3e432cbea95 (linux/amd64)
{"conformance.test-overrides":"1"} ["sh","-c","/mongot-on-prem/mongot --config /mongot-on-prem/config.default.yml"]
```

The image is the pinned commit with `conformance/patches/test-overrides.patch`, which adds
`--internalTestOverrides` (static and dynamic feature flags, the test health hook) and nothing
else. `needs-hook` scenarios run against it; every other scenario runs against the official image.

## Milestone 6: every scenario runs

Every scenario file, no tag skipped, one runner process per file (`--jobs 1`, several processes
in parallel). Totals are per file; `runner list` counts 2363 scenarios.

| mongod | Passed | Failed | Skipped by `minVersion` |
| --- | ---: | ---: | ---: |
| 9.0.9 | 2362 | 1 | 0 |
| 8.0.40 | 2346 | 7 | 10 |

With the fixes below, 8.0.40 comes to 2347 passed and 16 skipped: six of the seven now skip on
8.0.40 and the seventh passes.

The one 9.0.9 failure, `query.score.text-relevance-golden`, was a tie between equal scores in
the expected order; it now uses `$$unordered` and passes. The seven 8.0.40 failures were fixed
and rerun singly on both versions:

- `process.surface.server-state-upsert-and-heartbeat`: waited for the first serverState upsert.
- Five explain scenarios and `vector.stored-source.not-configured`: gated with `minVersion` 8.1
  and 8.2, the versions mongot checks (`Explain.java:43-44`, `VectorSearchCommand.java:190-196`).

```
runner check --jobs 1 --mongod-version 8.0.40 --id <the six gated scenarios>
0 passed, 0 failed, 6 skipped in 0s
runner check --jobs 1 --mongod-version 9.0.9 --id <the six gated scenarios>
6 passed, 0 failed, 0 skipped in 225s
```

No scenario is quarantined. Runner changes this milestone needed: `$$oneOf` (mongot exits with 143
or 1 after SIGTERM, because its shutdown hook never stops the config monitor,
`OnPremMongotBootstrapper.java:447-461`, `DefaultConfigManager.java:617`, `Crash.java:28`), NaN
equality in the matcher, GOAWAY reported as UNAVAILABLE as gRPC core does, and goldens inside
`expectReceived`.

## Milestone 7: coverage

`runner check --coverage cfcv-jacoco` over every scenario file on the coverage image, then
`runner coverage report --volume cfcv-jacoco`. 154 scenarios were added for reachable branches
the first report showed as missed (`05b-`, `07e-`, `07f-`, `10b-*.yaml`).

| Package | Missed branches, first report | Missed branches, final |
| --- | ---: | ---: |
| config | 576 | 551 |
| cursor | 35 | 31 |
| index.lucene.query | 1163 | 829 |
| index.query | 1260 | 698 |
| replication | 2018 | 1885 |
| server | 388 | 353 |

Every missed branch is listed under its source file in COVERAGE.md, "Branch coverage", with its
reason; the categories add up to the report's 4347.

```
runner inventory --source <mongot checkout>
error messages: 39 not in a scenario, 0 of them not in COVERAGE.md
error codes: 3 not in a scenario, 0 of them not in COVERAGE.md
parser fields: 219 not in a scenario, 0 of them not in COVERAGE.md
```

## Milestone 8: stability gate

Not done, and not planned: the gate needs about 1,160 runner-hours per mongod version (60 full
runs of about 19 runner-hours each), on CI with two machine types. The suite has no
`reference-v1` tag.

## Milestone 9: benchmark harness

The harness runs end to end. A local A/A smoke run, the official image against itself:

```
bench run --local --workloads smoke.yaml --mongod-version 9.0.9 --a <official digest> --aa --pairs 2 --mongot-memory 2g --mongot-cpus 2
| ramp/max rate | 400.0 | 400.0 | 1.0000 | [1.0000, 1.0000] | 0.05 | pass |
| graceful/time to READY | 32.8 | 32.7 | 0.9988 | [0.9836, 1.0142] | 0.05 | pass |
| rate-50/page-3 p50 | 3364.9 | 3390.7 | 1.0077 | [0.7805, 1.3010] | 0.05 | FAIL |
```

The A/A verdict is FAIL because two pairs on a shared laptop give 95% intervals far wider than
the limits; the estimates themselves are within 1 to 12% of 1.0. The real A/A test and the Java
baseline are not planned for now: they need dedicated benchmark hosts, and the host names and
instance type in `benchmarks/session.yaml` stay FILL until there are hosts.
