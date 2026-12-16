# Benchmarks

The `bench` crate runs the workloads in `workloads/` against two mongot images and compares them
with the method in chapter 18 of the architecture docs. Each round runs on its own mongot container
and starts from the same snapshot, and the rounds alternate A B B A. The report is in
`<out>/report.md`.

## Files

| File | What it holds |
| --- | --- |
| `workload-format.md` | The workload format |
| `workloads/*.yaml` | The 21 workloads |
| `datasets.yaml` | The datasets, their sources pinned to a commit, and the fields the harness adds |
| `session.yaml` | The hosts, container limits, mongod version and the two images of one session |

## Running

```
cargo build --release -p bench
target/release/bench run --local --mongod-version 9.0.9 --b <candidate image>
```

- `--local` runs every container on the local docker daemon. Without it the harness exits, because
  the multi-host mode in `session.yaml` is not implemented.
- `--a` and `--b` default to `images.reference` and `images.candidate` in `session.yaml`.
- `--aa` runs the reference against itself and judges with the A/A rule: every interval must sit
  within half its limit.
- `--workload <id>` picks workloads, and `--pairs <n>` overrides their `rounds`.
- `--mongot-cpus` and `--mongot-memory` override the container limits in `session.yaml`.
- `--max-rows <n>` caps the rows loaded per Hugging Face config, for a smoke run on a small
  machine. A capped run is not a comparison on the agreed data.

Each round is written to `<out>/<workload>/pair-<i>-<A|B>.json` as it finishes. A rerun reuses the
rounds that exist, so a session that stopped can carry on. `bench report --out <out>` writes the
report again from the round files.

## State and snapshots

Prepared data lives in docker volumes labelled `mongot-bench.snapshot`, one per replica set member
and one for mongot's data directory when the workload starts from an index fixture. Their
manifests, query generator pools and recall ground truth are JSON files in `--state`
(`target/bench-state`). Hugging Face parquet files are downloaded once into `<state>/hf`.

A snapshot key hashes everything that shapes its contents: the dataset, the source commit, the
generator version and the mongod image, plus the mongot image and index for a fixture. A change to
any of them makes a new snapshot.

`bench clean` removes every snapshot volume and the state directory.

## Datasets

A source `revision` that is not a commit is resolved on first use and written back to
`datasets.yaml`, so the next session loads the same files. Commit that change.

The datasets with `heldOut` keep that many sampled rows out of the snapshot. Vector datasets use
them as query vectors. Text datasets put them in the `bench_heldout` database, and the inserts and
updates of write load take their text from there.

Recall is measured against the exact top k of each query vector. The harness computes it once per
snapshot with an unquantized index on the reference image and keeps it in the state directory.
