# Sharded cluster test

This test runs 92 search queries through a real mongos, once with Java's mongot on both shards,
once with ours, and once with one of each. `compare.py` then compares each run with Java's run.
A run is good when no query is classed `different`. The conformance suite runs against a replica
set only, so this is the only test of mongot in a sharded cluster.

A sharded cluster exercises some parts of mongot that a replica set does not:

- mongot reads the index catalog and the synonym collections through mongos (`syncSource.router`).
  mongos sends the index commands to the primary shard's mongot only, so the catalog
  (`__mdb_internal_search.indexCatalog`) is on sh1, and sh2's mongot finds its indexes only
  through mongos. The same holds for a synonym collection on another shard.
- mongos plans the search (`planShardedSearch`), sends an `intermediate` search to each shard
  and merges the results and the `$$SEARCH_META` of both.
- Paging tokens (`$searchSequenceToken`, passed back as `searchAfter` or `searchBefore`) are made
  by the mongot of the shard that returned the row, and mongos sends them to the mongots of both
  shards. The run with one mongot of each kind checks that each side reads the other's tokens.

## What it starts

`run.sh <name> <image of shard 1> <image of shard 2>` starts these Docker containers on the
network `$PREFIX-net`. `PREFIX` defaults to `sharded`, and `OUT`, the directory for the results,
defaults to the current directory.

- `$PREFIX-<name>-cfg`: the config server.
- `-sh1` and `-sh2`: two shards, each a replica set of one member.
- `-mongos`: the router.
- `-mt1` and `-mt2`: one mongot per shard, with `syncSource.router` set.

mongod 9.0.9 community is pinned by digest. You can override it with `MONGOD_IMAGE`. Set `CPUS`
(for example `16-23`) to keep all containers on those cores.

`run.sh` then runs the two scripts next to it inside the mongos container:

- `data.js` loads 300 documents, sharded on `g`, with `g < 0` on sh1 and `g >= 0` on sh2. It
  creates the synonym collection `syn` on sh1 only, so sh2's mongot can only read it through
  mongos. It also creates a search index and a vector index, and waits until both are queryable.
- `queries.js` runs the queries and writes one JSON line per query to `$OUT/<name>.jsonl`. The
  queries cover `$search`, `$searchMeta` and `$vectorSearch`, with sorts, facets, metrics, count,
  highlight, stored source, paging, synonyms and errors. A query whose name ends in `half` filters
  on `g >= 0`, so only sh2 returns rows for it.

The mongot logs go to `$OUT/<name>-mt1.log` and `$OUT/<name>-mt2.log`. The containers are removed
at the end, also when the run fails.

The memory limits add up to 4.9 GB (3 x 700 MB for the mongods, 400 MB for mongos and
2 x 1200 MB for the mongots), so keep that much free. One run takes about 2 minutes. Two runs at the same time need different `PREFIX`
values, because the container names would clash.

## Running it

Run the commands from this directory.

```sh
J=mongot-conformance/test-overrides:<hash>   # the suite's reference image, see crates/runner/src/reference.rs
R=<the image of the release candidate>
PREFIX=sharded OUT=/tmp/sharded sh run.sh java $J $J
PREFIX=sharded OUT=/tmp/sharded sh run.sh ours $R $R
PREFIX=sharded OUT=/tmp/sharded sh run.sh mixed $J $R
python3 compare.py /tmp/sharded/java.jsonl /tmp/sharded/ours.jsonl /tmp/sharded/mixed.jsonl
```

## Reading the result

The first file given to `compare.py` is the reference. Every other file is compared with it, and
gets one line with the number of queries in each class, followed by the replies of every query
classed `different`. `compare.py` exits with 1 if any query is `different`.

| class | meaning |
|---|---|
| same | equal, with numbers rounded to 5 decimal places and tokens left out |
| same error | both replies are errors with the same text. Only the name of the shard that mongos puts in front of the text may differ |
| tied rows | only rows with equal sort keys or scores are in another order. Java's order of tied rows changes after every initial sync, so this order is not defined |
| paging in a tie | a paging query whose rows with a sort value are equal (one list may be longer), and only rows without a sort value differ. The token points into the group of rows without a value, and each shard looks up the token's document id in its own index, Java's mongot included, so the number of those rows before or after the token can differ |
| different | anything else |

A `different` query means one side has a bug. Java's mongot can be the wrong side: compare its
reply with what MongoDB documents for the query before you change ours. A query that is missing
from a file counts as `different`. `run.sh` exits with an error when a step fails, also when
`queries.js` fails halfway, and the last lines of its output and the two mongot logs say why.

The other counts change from run to run, because Java's order of tied rows does. For example,
one comparison of ours with Java in December 2026 gave this line: 92 queries, 74 of them with
rows in the reference (the other 18 return errors or no rows), 46 same, 3 same error, 40 tied
rows and 3 paging in a tie.
