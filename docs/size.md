# Size of the Rust mongot

The production code of `crates/mongot` at 9cc7bcf117ef4b68 has 33,952 lines of Rust in 228 files. That is 5,684 more than rc2 (28,268 lines, 190 files) and 7,414 more than rc1 (26,538 lines, 180 files).

Counted: every `.rs` file under `crates/mongot/src`, without blank lines, comments (doc comments included) and test code. Test code is:

- every file named `tests.rs` or `*_tests.rs`, and every `tests/` directory;
- every file of a module that its parent declares under `#[cfg(test)]` (`#[cfg(test)] mod x;`), and every file below such a module, for example `engine/reference.rs`, `fake_mongod.rs`, `embedding/stand_in.rs`, `query/compare.rs` and `features/scratch.rs`;
- every item after `#[cfg(test)]` inside a counted file.

Not counted: the runner, the benchmarks, `tests/` of the crate (scenarios, sharded scripts), resources and docs. tokei is not installed; the count comes from a script that strips comments and strings itself and matches `#[cfg(test)]` items by their braces, without a Rust parser, so it can be off by a few lines.

rc2 is the tree kept in `target/agents/rc2` (its source hash matches f18e9c2134515b60 in STATE.md), rc1 the one in `target/agents/rc1`.

## By top-level module

| Module | rc1 | rc2 | 9cc7bcf1 | Change since rc2 |
|---|---:|---:|---:|---:|
| engine | 5,568 | 6,555 | 8,101 | +1,546 |
| features | 4,187 | 4,219 | 4,638 | +419 |
| analysis | 4,115 | 4,119 | 4,159 | +40 |
| query | 3,130 | 3,282 | 3,506 | +224 |
| replication | 1,845 | 1,958 | 2,394 | +436 |
| metrics | 76 | 113 | 2,054 | +1,941 |
| definition | 1,214 | 1,216 | 1,290 | +74 |
| embedding | 938 | 1,013 | 1,276 | +263 |
| manage | 630 | 630 | 635 | +5 |
| indexes | 494 | 509 | 593 | +84 |
| config | 581 | 581 | 587 | +6 |
| bsonx | 498 | 516 | 554 | +38 |
| main | 367 | 391 | 421 | +30 |
| search | 344 | 344 | 409 | +65 |
| server | 388 | 388 | 400 | +12 |
| vector_search | 261 | 261 | 349 | +88 |
| mongod | 216 | 239 | 253 | +14 |
| journal | 151 | 151 | 224 | +73 |
| cursor | 170 | 170 | 208 | +38 |
| commands | 212 | 217 | 120 | -97 |
| others (under 200 lines each) | 1,153 | 1,396 | 1,781 | +385 |
| **total** | **26,538** | **28,268** | **33,952** | **+5,684** |

## Largest files at 9cc7bcf1

| File | Lines | rc2 |
|---|---:|---:|
| `src/replication/mod.rs` | 458 | 360 |
| `src/engine/typed/tessellate.rs` | 448 | 436 |
| `src/engine/node.rs` | 424 | 365 |
| `src/main.rs` | 421 | 391 |
| `src/features/score_details.rs` | 400 | 361 |
| `src/query/vector.rs` | 394 | 380 |
| `src/query/classic/mod.rs` | 361 | 361 |
| `src/embedding/writer.rs` | 355 | 302 |
| `src/engine/typed/columns.rs` | 338 | 329 |
| `src/engine/field.rs` | 336 | 321 |
| `src/engine/automaton.rs` | 327 | 285 |
| `src/features/aggregate.rs` | 316 | 301 |
| `src/metrics/replication.rs` | 307 | new |
| `src/engine/typed.rs` | 304 | 300 |
| `src/engine/vector/column.rs` | 301 | new |
