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
