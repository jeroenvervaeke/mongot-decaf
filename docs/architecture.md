# Architecture of the Rust mongot

The Rust mongot is one binary, `crates/mongot`. It replaces the Java mongot image and is checked
against it by the conformance suite in `conformance/` (`crates/runner`). This document lists the
parts, what each one owns and how they depend on each other.

## Goal

- Behave like the Java mongot at the commit pinned in `conformance/reference.yaml`: the same
  replies, error texts, commands to mongod, log lines the suite reads, and files in the data
  directory that the suite reads.
- Indexes are rebuilt from mongod. The Lucene files of a Java data directory are not read.
- The index a query reads lives in memory. Durable state is the config journal and, per index
  generation, the source documents with the replication position (`replication/durable.rs`) and the
  segments and vectors of the last commit (`engine/saved.rs`), which a start reads back. Without
  them the index is rebuilt from the source documents.

## Parts

| Part | Path | Owns |
| --- | --- | --- |
| Entry point | `main.rs` | Start order, shutdown, wiring of the parts |
| Config | `config/` | Command line (`cli.rs`, clap) and YAML file to `Config`: serde types read through `bsonx`, with the reference's error texts |
| Log | `log.rs` | JSON log lines in the reference's shape, the log level and file, `crash` |
| Metrics | `metrics.rs` | The global meter registry and its Prometheus text |
| TLS | `tls.rs` | TLS settings of a listener from a PEM certificate and key file |
| Disk monitor | `disk.rs` | Pauses replication and crashes on a full data volume |
| Memory monitor | `memory.rs` | Pauses indexing while the process is near its memory limit |
| Test overrides | `overrides.rs` | `--internalTestOverrides`: feature flag values, enables the health hook |
| JSON | `json.rs` | JSON text spaced as the Java driver writes it |
| mongod connections | `mongod.rs` | Driver clients by purpose, driver errors in the Java driver's words, the members replication may read from, server info, the handshake failure counter |
| Server state | `server_state.rs` | This server's `serverState` row: creation, heartbeat, shutdown flag, readiness |
| Journals | `journal.rs` | `configJournal.json` and `dynamicFeatureFlagsJournal.json` |
| FTDC | `ftdc.rs` | The files in `diagnostic.data` |
| BSON parser | `bsonx/` | A serde deserializer for BSON with the reference's parse error texts |
| Server | `server/` | gRPC services, OP_MSG and raw BSON framing, header checks, HTTP probes |
| Commands | `commands.rs` | Dispatch by first key, built-in commands, the reply of a command that fails or panics |
| App | `app.rs` | What the commands share: the parts of the server they can reach |
| Stream | `stream.rs` | What the headers of a stream say, and which cursors it owns |
| Errors | `errors.rs` | Why a command fails, the error codes and the error reply shapes |
| Load shedding | `bulkhead.rs` | How many queries run and wait at once; the rest are rejected |
| Search commands | `search/` | The envelopes of `search` (`mod.rs`), `getMore` and `killCursors` (`getmore.rs`) and `planShardedSearch` (`plan.rs`) |
| Vector commands | `vector_search.rs` | `vectorSearch` with its explain, and `materializeVectorSearch` |
| Cursors | `cursor.rs` | Open cursors, batch sizes, the reaper of idle ones |
| Query features | `features/` | What surrounds an operator: the query document, sort, pagination, count, facets and aggregation, rows, stored source, highlights, score details, explain |
| Java text | `java.rs` | Numbers and terms as Java prints them |
| Index management | `manage/` | `manageSearchIndex`: the request, create, list with status consolidation, update, drop |
| Store | `store.rs` | The collections in `__mdb_internal_search` on mongod |
| Model | `model.rs` | Shared values: index kind, status, the rows of the metadata collections |
| Stored definition | `stored.rs` | The internal definition in the catalog: identity fields around the definition fields |
| Definition | `definition/` | What a user may write in `definition`, its stored and its shown form |
| View | `view.rs` | The view of an index: stored form, resolution from `listCollections`, pipeline check |
| Topology | `topology.rs` | `getCmdLineOpts` monitor and the guard on catalog access |
| Indexes | `indexes/` | Live indexes with main and staged generation, the config monitor, the metadata updater with index stats and cleanup |
| Live index | `live.rs` | One index generation: its engine and its status |
| Replication | `replication/` | Per target (an index or a materialized view): the state machine, initial sync, steady state, synonym sync, raw commands to mongod, the durable store |
| Auto-embedding | `embedding/` | The embedding provider, the materialized views and their leases, resolving queries on autoEmbed fields |
| Query | `query/` | One module per operator: a serde type that builds an engine query. `query/classic` is the parser of `queryString`, and `query/regexp.rs` that of Lucene's regular expressions, which run on `engine/automaton.rs` |
| Engine | `engine/` | The inverted index, typed columns, vectors, queries scored as Lucene scores them |
| Analysis | `analysis/` | Analyzers: text in, tokens with position increments out |

## Dependencies

```
main -> config, mongod, server, indexes, server_state, journal, ftdc, disk, memory, tls, overrides
server -> commands -> bulkhead, search, vector_search, manage, server_state, topology
search, vector_search -> cursor -> features -> query, engine
vector_search -> embedding
manage, indexes -> store -> stored -> definition, view
indexes -> embedding, replication -> live -> engine -> analysis
replication -> disk, memory
embedding -> replication, query, definition
query -> engine, analysis, definition
engine, analysis -> definition
```

`bsonx`, `errors`, `model`, `log`, `metrics` and `java` can be used everywhere. `engine` knows nothing
about commands or mongod. `query` is the only part that knows operator syntax. `app` holds the parts
of the server, so the parts that answer commands depend on it and it on the parts they use.

## Contracts

- `bsonx`: `from_document::<T>(context, document)` reads a serde type and returns `ParseError`,
  whose text is the reference's `"path" description`. `OneOrMore<T>` is a value or a non-empty
  array, `OneOrMany<T>` may be empty; an enum declared with `#[serde(rename = "$bsonx::OneKey")]`
  is selected by the one key of a document that names a variant (`$bsonx::Closed` also rejects the
  other keys), one with `$bsonx::ByType` by whether the value is a document; any other enum read from a document is tagged by its `type`
  field. A struct named `allowUnknownFields` ignores fields it does not know. `from_document_lenient` returns unknown-field errors instead of failing on them.
- `query::Operator`: `query(&Engine) -> Result<Query, String>`, the engine query that finds and
  scores what the operator matches; the error text is shown to the user. Optional methods say
  which paths the operator reads (`paths`), which operators are inside it (`children`) and
  whether those run on embedded documents, an ancestor or the root (`join`); the checks of
  `OperatorEmbeddedRootValidator` use them. A new operator is one module with a `Deserialize`
  type, put at its name in the `operators!` list of `query/mod.rs`. `query::Nested` is any
  operator inside another one. Option types that operators share (`Path`, `Score`, `Fuzzy`,
  `NonEmpty`, `Bounded`, `Valid` with `Rule`) are in `query::options`; Lucene's `QueryBuilder`
  is `query::builder`.
- `engine::Query`: a tree of `MatchAll`, `Terms`, `Phrase`, `Boolean` (with `Occur` `Should`,
  `Must`, `Filter`, `MustNot`), `AtLeast` (a boolean query with minimumShouldMatch), `DisMax`,
  `Boost`, `Constant`, `Function` (an `Expression` over the score and the numbers of the
  document; a path boost is one), `Typed` (a `Predicate` on the typed values of a path:
  `Range`, `In`, `Near`, `Within` a geo region, `Relates` to a geometry), `Exists` (the path is
  in the document and the index covers it), `Embedded` (children to parents, with an
  `Aggregate`) and `Descendants` (an ancestor or the root to its embedded documents).
  `Span` holds an `engine::Span`, the tree of Lucene's span queries (`engine/span.rs`); it is
  scored as a whole, so it only composes with other queries from the outside.
  `Matching` (the terms of a field that a `TermPattern` selects) is the form of wildcard, regex
  and prefix queries; its terms are only looked up when the query is planned. `Nearest` holds the
  hits of a vector search. `check_clauses(most)` applies `maxClauseLimit`.
  Operators compose by building a larger tree, so a boost reaches the clauses below it as it
  does in Lucene. A query has two ways to be evaluated:
  - `Query::top(&Engine, scope, after, limit) -> Top { hits, count }`: the `limit` best live root
    documents, or documents embedded at `scope`, best score first, equal scores in document order,
    and the exact number of all matches. With `after`, only hits behind that one are given.
  - `Query::run(&Engine) -> Matches`, and `run_in` for a scope: every match in document order with
    its score. It is for a
    feature that reads every match, such as sort or facets, and takes time for each of them.
- Embedded documents: every element of an `embeddedDocuments` array is a document with its own
  `DocId`, allocated after its parent's, in the same segment. Its fields keep their full dotted path, so a field
  belongs to the documents of one depth, and field statistics count embedded documents, as in
  Lucene's block join. A query below `Embedded` yields embedded documents; `run` drops them. Typed
  values are indexed under the `DocId` of the document they are in, like strings.
- `engine::Engine`: `new(name, definition)`, `upsert(&Document)`, `delete(&Bson)`, `id_of(DocId)`,
  and for building queries `search_field` (query analyzer and index options of a field),
  `fields`, `terms(field, from)`, `is_number`, `is_filterable`, `normalized`, `synonyms`, `vectors`. A changed document gets a new `DocId`;
  the old one stays in the statistics, as a deleted document does in a Lucene segment. The engine
  reads the index definition in `engine/mappings.rs` only. `snapshot()` is
  cheap and does not see later changes. A query takes one and holds no lock while it runs, and a
  cursor keeps one for its next batches. A `DocId` is only valid for the engine, or the snapshot,
  it came from, because merges renumber documents; what outlives that keeps the `_id`.
- `engine::vector`: the vectors of the documents. `Engine::nearest(&Search) -> Vec<Hit>` gives the
  documents nearest to a vector, best first, with Lucene's float scores; `Search::filter` is a
  `Query`. They belong to a snapshot like everything else, so a search holds no lock. Vectors know
  their document by its serial number (`Segment::serials`), which counts document versions and which
  merges do not change. `Schema::from(&IndexDefinition)` lists the vector fields.
- Writing to a shared index: `Engine::read(documents, encode)` analyzes documents on many threads and
  needs a snapshot only, `engine::add(&RwLock<Engine>, analyzed)` and `engine::delete(&RwLock<Engine>,
  ids)` change the index, and `engine::compact(&RwLock<Engine>)` merges segments until there are
  few and brings the graphs of the vectors up to date. They hold the lock for milliseconds.
  `LiveIndex::compact` runs after every change, on a thread of its own and once at a time; without it
  queries get slower with every change. `LiveIndex::finish_compaction` waits until nothing is left to
  do; initial sync calls it, so that an index is ready only with its graphs.
- Count: `Top::count` is exact for every query. A reply shows it as `Count::shown` says: `total` is
  exact, and `lowerBound` is at most one more than the threshold or the first batch, whichever is
  larger. That is where Lucene stops counting exactly; what it reports above it depends on its
  segments. With facets every match is read, so the count is exact.
- `features::SearchQuery::parse(query)` reads a query document. `features::Execution::new(query,
  &searcher, ..)` builds it on a snapshot of the index; only this step needs the index locked.
  `start(first, explain)` gives `SEARCH_META`, the meta rows and the explain, and `rows(count)` the
  next rows. Rows are made when they are asked for. Without a sort, facets or `searchBefore` the
  hits come from `Query::top`; otherwise every match is read, and only the hits that are asked for
  are put in order. Past its first batch an execution looks four times as far ahead as it has to, so
  a cursor that is read to its end costs a few times the first batch.
- `cursor::Cursors`: `open(cursor)`, `next_batch(id, limit, options, kind)`, `kill(id)`,
  `sweep(idle, live)`. Each cursor has its own lock. An open cursor keeps its snapshot, and with it
  segments that the index has merged since, until it is exhausted, killed or idle for
  `advancedConfigs.cursor.cursorIdleTimeMs` (two hours by default). `idleCursorHandlingRateMs` says
  how often that is checked; every `getMore` checks it too.
- `engine::Reader`: the values in one column of the whole index, per document. Sorts and facets get
  one per column and read from it without allocating per hit. Strings have ordinals per segment;
  facets count by those and join the segments at the end.
- `engine::Label`: what explain, highlights and score details have to know of a query that its terms
  do not show, such as the pattern behind `Matching`. Evaluation ignores labels.
  `features::lucene::Converter` turns a labeled query into the Lucene query that the reference builds.
- `engine::TermPattern` and `engine::Automaton`: Lucene's automata over characters. They have the
  states that Lucene's have, so a pattern that Lucene refuses as too complex is refused here too.
  `engine/numbers.rs` makes the automata of number ranges in regular expressions.
- `engine/sloppy.rs` and `engine/graph.rs` count phrases with words moved and synonym graphs as
  Lucene's `SloppyPhraseMatcher` and `TermAutomatonScorer` do, and `engine::Queue` is Lucene's
  `PriorityQueue`, for code whose result depends on the order of equal items.
- `engine/rewrite.rs`: every rule of Lucene's `Query.rewrite`, for evaluation and for explain.
- `engine/inspect.rs`: what the reply features read besides matches: the statistics behind a score,
  the frequency of a term in a document, embedded documents and their ancestors, and `element(doc)`,
  the source of a document.
- `engine/sources.rs`: the source documents of a segment. Beyond a megabyte they are in a file in the
  data directory that has no name any more, so they live in the page cache and go away with the
  segment or the process.
- `engine/saved.rs`: the index in files, for a start. `Files::save(engine)` writes the segments that
  have no file yet, one file each, and the vectors when their version changed; it gives the `Saved`
  list that a commit stores. The vectors file holds the graphs and deletions only (`skeleton`, with a
  copy of each graph taken under all its locks); the values of the rows go to chunk files
  (`vector/saved.rs`, `engine/saved/chunks.rs`). A commit writes a chunk of the rows that are new;
  a chunk takes the place of the chunks before it that are no larger, so there are few, and a copy
  of the rows without the deleted ones starts a new chain. The rows in chunks are read through `engine/pages.rs`, a cache
  of checked pages that every index shares. The memory monitor sizes it every second to what is
  left below the resume mark of the memory gate, less 32 MB, from 16 MB up to 60 % of the limit, so
  that the rows stay in memory when there is room for them and give it up when indexing needs it. An exact search reads them with `Vectors::scan`, in runs of 64 pages: from
  the cache when all the rows of the field take at most nine tenths of it. Else a run with few accepted rows is read
  through the cache, page by page, and any other only for its pages with accepted rows and past the
  cache, so that a scan of more rows than the cache holds does not push out what other searches
  read. `Files::restore(saved, empty)` reads them back and `Files::sweep(kept)`
  deletes the files the last commit does not name. A file has a magic number, a format version, a
  postcard payload, for a segment its source documents, and a CRC32 of all that; it is written under
  a temporary name, synced and renamed before a commit names it.
- `engine/order.rs`: the `sort` of an index definition. A segment keeps its documents in that order,
  and a merge restores it, so hits with equal scores come in the order of the index sort, as from a
  sorted Lucene index.
- Sequence tokens have the fields of the reference's token, but hold values as BSON. A token that a
  Java mongot made is answered with `"searchAfter" Invalid format for token value` (or
  `"searchBefore"`).
- `analysis::Autocomplete`: the mapping of an `autocomplete` field, read by serde from the index
  definition. `analyze(text)` gives the grams to index, `words(text)` and `normalize(text)` the
  grams to search for; `normalize` gives `None` when the analyzer drops the text. The engine indexes
  them under `FieldName::autocomplete(path)`, a field next to the string field of the path;
  `Engine::autocomplete(path)` gives the mapping.
- `analysis::Analyzer`: a pipeline of character filters, a tokenizer and steps. `stock(name)` gives a
  stock analyzer, a row of `resources/stock_analyzers.txt`, and `custom(definition)` one that an
  index defines. `analyze(text) -> Vec<Token>` gives terms with position increments and the bytes they
  come from, `analyze_value(text)` also how many positions of removed words follow the last one, which
  keeps the next value of an array away, and `normalize(term)` does what Lucene does to a term that is not tokenized. Data files are
  in `resources/`, with their origin and licence in `resources/THIRD-PARTY.md`.
- `analysis::sentences::breaks(text)`: where sentences start, for highlights, after UAX #29.
- `engine/mappings.rs` resolves the names of analyzers once, when an engine is made.
  `Engine::problem` says why a definition cannot be built, such as an analyzer that does not exist;
  such an index fails and is not replicated.
- `engine::SynonymMapping`: `new(analyzer, documents)` fails with the status message of an invalid
  mapping, `analyze(text)` gives the text as stretches with alternative readings. `query::builder`
  makes queries of those; `Query::Graph` is the one for several words in a reading.
- `live::LiveIndex`: `engine`, `empty_engine()` and `replace(engine)` to fill an index aside and
  swap it in at once, `compact()`, `searcher()` (a snapshot for a query),
  `status()`, `detail()`, `set_status()`, `set_recovering(optime)`. `number` counts the builds of
  the index.
- Rebuilds: replication ends with `RecoveringNonTransient` when an index can only be rebuilt. The
  config monitor then stages another build of the same definition and swaps it in when it can
  serve queries, exactly as it does for a changed definition. Every generation has its own store
  file, `indexes/<index id>.<number>.redb`, and a number is never used twice while the process
  runs, because the store of a dropped generation may still be open.
- `journal::Journal`: `record(builds)` replaces `configJournal.json` when the live or staged builds
  changed, before the stores of dropped builds are deleted. A restart reads them back and goes on
  with each one, with the definition it was made from, so an index answers queries while a changed
  definition is built. The entries have the shape of the reference, plus `builds` with the exact
  catalog rows, which the reference ignores.
- `replication::Replicator`: `run(index, view)` replicates one index until it ends for good,
  `run_in_id_order(source, target)` does the same for any other target. `Settings` is its config.
- `replication::limits::Slots`: how many initial syncs, change streams and synonym syncs run at the
  same time, first come first served (`numConcurrent*`). Change streams have a client of their own
  (`mongod::Member::streams`), because a `getMore` keeps a connection busy for about a second.
  As in the reference, it is a client of the whole replica set; a cursor stays on the member that
  the read preference picked when it was opened. The optime of the indexes is read with
  `Member::optime`, and everything else uses `Member::sync`. Every client is made with the pool size
  of the reference.
  `limits::Wait` marks a wait for mongod, a slot or a store; waits of over a minute are logged.
- `mongod::SyncHosts` and `replication::SyncSource`: which member of the replica set replication
  reads from. The initial syncs connect to that member only. `mongod::MetadataClients` follow the
  same member, for the collection infos (from the router when there is one) and the server info. The member is replaced after five seconds in which the read preference did not allow
  it, and every target then goes on from its committed position.
- `replication::durable::Store`: the saved index and the position of one index generation, with
  the position in a redb file. `open(path, identity, empty)`, `apply(position, index)`,
  `commit(reason)`, `clear(position)`, `committed_position()`. `apply` takes the index after the
  changes, and the next commit saves it in files (`engine::Files`) and stores the list of those files
  in the same transaction as the position, so a start reads the index that belongs to the position.
  The source documents are not kept, as in Java. Commits run in order on the store's own thread; a
  failed one ends the process with exit code 1. A file that is damaged, half created, of another
  index or definition (`identity`), or of another layout, and a saved index that is missing or
  cannot be read, do not open, and `IndexTarget::open` then replaces the store and the index is
  built from mongod.
- `replication::Target`: what replication writes to: `position()` (the committed one),
  `apply(changes, position)`, `scan_opened(sync, read_after)`, `scan_exhausted()`, `scan_finished(scan)`, `commit(position)`, `clear(position)`,
  `rebuild(reason)`, `set_status`. An index is one target, `embedding::writer::ViewWriter` is the
  other, so a materialized view is followed by the same state machine as an index.
- `embedding::views::Views`: one writer per materialized view; `write(entry, embedding)` starts or
  replaces it and returns its status, `retain(live)` stops writers and drops the views of deleted
  indexes. `definition::AutoEmbedding` says what a view embeds and copies, for both index kinds.
- `indexes::Indexes`: `find(uuid, name)` gives the generation that answers queries,
  `generations()` every index with its main and staged generation, `unreadable()` the catalog
  rows that do not parse, `replication_initialized()`.
- `store::Store`: the three collections (`w: majority`, primary reads), `catalog_of`,
  `readable_catalog`, `active_servers`, and `rows::<T>` which leaves out rows that do not parse.
- `stored::StoredDefinition::parse(document, UnknownFields)`: the strict parse the config
  monitor uses and the lenient one of the list; `Lineage::read` reads type, view and version of
  any stored definition and `Lineage::next` writes the definition of the next generation.
- `definition::parse(kind, user_definition, context)`, `definition::field_names(kind)`,
  `IndexDefinition::{kind, to_internal, to_external}`, and `PartialEq` as the equivalence of
  `IndexMapper.areEquivalent`.
- `topology::Topology::require_match()` comes before every catalog access.
- `server_state::ServerState`: `tick()` runs first in every metadata updater run (topology
  check, the `indexStats` indexes and this server's row on the first run, then the heartbeat)
  and returns whether the run may go on; `is_ready(indexes, allow)` answers `/ready`;
  `mark_shutdown()` runs at shutdown.
- `metrics`: `count(name, labels)`, `set_gauge(name, labels, value)` and
  `record(name, labels, Some(elapsed))` with Micrometer names (`command.totalRequests`); the
  registry is global, so any part records without wiring.
- `log::crash(reason, cause)` and `Result::or_crash(reason)`: one ERROR line, exit code 1.
- `disk::replication_paused()`, `disk::initial_sync_paused()`: replication, or the start of an
  initial sync, waits while it is true.
- `memory::wait_until_open(index_id)`: an index target waits before it indexes a batch while the
  process uses more than 85 % of its memory limit or is within 256 MB of it, until it uses 10 % of
  the limit less.
- `memory::has_room(share)`: whether a merge that rewrites that share of an index stays 128 MB below
  the limit; `engine::compact_within` starts only such merges.
- `memory::is_short()`: when indexing on every thread could reach the pause mark, an initial sync
  fetches the next batch only after it indexed the last, and `engine::load::set_narrow` makes
  indexing use one thread and segments of 8,000 documents.
- `memory::store_cache_bytes()`: the redb cache of an index store, a 32nd of the limit.
- `overrides::get()`: the feature flag overrides of the conformance suite, if any.

## Inside the engine

The index is a list of immutable segments in document order (`engine/segment.rs`), each with a bit
set of the documents deleted from it since. `engine/merge.rs` merges a segment with all newer ones
once those have more documents together, so there are few segments. Only neighbours are merged, so
document order, which breaks ties, does not depend on how the documents were split over threads or
on when merges ran. Statistics are summed over all segments. Deleted documents leave their segment,
and the statistics, in a merge whose sources have at least 1024 of them. A segment of which more
than a third is deleted is merged alone.

A segment whose documents are all deleted is dropped at once, and with it its part in the statistics, as
Lucene does when it applies deletes. `Engine::install` therefore looks for the sources of a merge by
identity, and a source that is gone counts as deleted.

A string field of a segment (`engine/field.rs`) is a sorted dictionary and flat columns. Per term
they hold the documents, the frequencies, and the positions as LEB128 distances
(`engine/positions.rs`). Norms are one byte per document, or a list for a field in few documents
(`engine/norms.rs`). The documents of a term are kept per window of 4096: as bits when there are
more than 256, else as 16-bit places. A term with fewer than 8 documents per window has a plain
list. Typed values (`engine/typed/columns.rs`) are one column per path and type in document order,
with an index that orders the entries by value, so a range or an equality is a slice of that index.

Evaluation goes in three steps:

1. `engine/rewrite.rs` rewrites the tree as Lucene's `rewrite` does.
2. `engine/plan.rs` makes a `Node` per segment: it looks up the terms, sums the statistics and
   folds boosts and weights into a `Scorer`.
3. `engine/search.rs` walks the windows of each segment. A node (`engine/node.rs`) answers for
   one window, with bit masks of 4096 documents (`engine/window.rs`):
   - `docs(window, accept)`: the matches among the documents `accept` has. No scores.
   - `bound(window)`: no score in the window is higher.
   - `hits(window, accept, floor, &mut Hits)`: the matches, and the score of each one that may
     score above `floor`.
   - `count()`: the number of matches, if it is known without looking.

`Query::top` keeps a heap of the best hits; its lowest score is the floor. In a window whose
bound does not reach the floor only the matches are counted, and not even that when `count` is
known and the segment has no deleted or embedded documents. The bound of a term comes from its
peaks: per window, the pairs of frequency and norm that no other pair beats in both. A boolean
node leaves out the documents that cannot reach the floor, given the bounds of its other clauses.
Bounds are widened by a millionth, so that rounding never drops a hit. Scores are always summed
in the order of the clauses.

A boolean node collects the matches of optional terms with few documents once, per window, instead of
looking them up in every window. A phrase of common terms is looked for on several threads when few
queries run (`engine/load.rs` gives a query its share).

To add a kind of query, add a variant to `Query`, plan it in `plan.rs`, and if none of the nodes
fits, add a `Node` with the four functions. `Node::Scored` takes any list of documents and scores,
so a query that is rarely used needs no node of its own; spans and the joins of embedded documents
work that way.

### Vectors

A field has rows of vectors per element type (`engine/vector/rows.rs`), in blocks of 512 that a
clone shares (`blocks.rs`). Deleted documents leave a bit per row, and the rows are copied without
them, with a new graph, once they are a third of all. Float vectors are kept a second time as int8
(the coarse form), because most of the time of a search goes into reading vectors from memory.
Candidates are found with the coarse form; every score that decides about the result or is shown
comes from the original vector, or from the codes of a quantized field, in the reference's stages
(`column.rs`).

From 5,000 vectors on, a field has one HNSW graph (`graph.rs`) with the field's `hnswOptions`, unless
its `indexingMethod` is `flat`. Links are atomic numbers, so rows join the graph while searches walk
it, and nothing is rebuilt when the index grows. That is why the graph is not part of the immutable
segments: merging those would build graphs again and again. Rows that have not joined yet, fewer
than 500 once the index is quiet, are scanned by every search. A filter becomes a bit per row, kept
for the next query with the same filter until the index changes. A filter that accepts few rows is
answered by a scan of those; a walk looks through rejected rows at the rows behind them.
A field with binary quantization goes through the reference's stages only where no graph is used: the
graph finds the nearest vectors themselves, so the stages would only choose from them less well.

Two things keep groups of vectors that are near each other from getting lost. The rows of the highest
layers join first and are linked once more after the rest, and an upper layer with up to 1,000 rows is
scanned instead of walked. Then the graph searches for its own upper rows, and where such a search does
not come near to the row, the rows where it ended get a bridge: a link that later changes leave alone
(`Graph::mend`). The int8 form cannot tell vectors apart that are nearly the same. When the differences
among the rows of a search are no larger than its errors, the last step runs again on the originals
(`Graph::settle`).

Lucene scores the candidates of an approximate search four at a time with kernels that add up in another
order than those for one vector, so the two kinds of search give scores that differ in the last bits.
`column.rs` follows that. The entry points of Lucene's own graphs are scored one at a time even there;
which rows those are depends on its graph, so 4 % of the scores of 100,000 vectors differ by up to 3 in
10 million. Scores of scalar quantization depend on which documents were flushed together, in the
reference too: there is a range of values per flush, and a flush per indexing thread.

Rows join in parallel, so two builds of the same documents give slightly different graphs, as in the
reference. The graph of a quiet index does not change, and a query on it always gives the same
result.

## Analyzers and Lucene

Every analyzer gives the output of Lucene 10.4 because it runs on Lucene's own data, and each was
compared with Lucene by running both on the same text. The Lucene side is a small Java program on
the jars of the reference build, run on the local JDK and on the JDK of the reference image.

- The standard and the URL and e-mail tokenizers run the state machines that JFlex generated from
  Lucene's grammars (`analysis/scanner.rs`, tables in `resources/tokenizer/`), so they follow
  Unicode 9 word breaks as Lucene does.
- `icuFolding` and `icuNormalize` run the Unicode normalization algorithm on ICU's NFKC_Casefold
  data and Lucene's `utr30` data (`analysis/normalize.rs`, `resources/normalization/`).
- A stock analyzer is a row of `resources/stock_analyzers.txt`. Light stemmers and normalizers are
  rule tables (`resources/stemmers.txt`, `greek_stemmer.txt`, `brazilian_stemmer.txt`,
  `indic_normalization.txt`, `kstem/endings.txt`); stemmers whose result depends on the order of
  their steps are code (`indonesian`, `german`, `dutch`, `indic::bengali_normalize`, `stempel`).
  Snowball stemmers are the generated ones of the `tantivy-stemmers` crate, and `nltk-porter` is
  Lucene's `PorterStemmer`.
- The dictionary analyzers use the data of the reference build. Their words are automata of the
  `fst` crate that are read in place (`analysis/dictionary.rs`); the connection costs and word
  records of kuromoji and nori are Lucene's own files (`lattice/dictionary.rs`). Nothing of a
  dictionary is read before a text is analyzed with it.
- `analysis::sentences::breaks(text)` gives the sentence boundaries of Java's
  `BreakIterator.getSentenceInstance(Locale.ROOT)` as byte offsets. `lucene.thai` and
  `lucene.smartcn` read a text sentence by sentence through it. These rules and the word rules of
  `lucene.thai` are our own: UAX #29 as regular expressions, adapted until the output was the same.
- `resources/THIRD-PARTY.md` lists where every embedded file comes from and its licence.

Known differences:

- Java 21 knows Unicode 15. The 5812 characters that Unicode 16 added are letters, digits or case
  pairs here where the reference sees unassigned characters. This shows in the analyzers that ask
  Java about a character: lowercasing, the letter tokenizer of `lucene.simple`, `lucene.thai`.
- `lucene.smartcn` and `lucene.thai`: when a surrogate pair lies across the 1024-unit buffer of
  Lucene's tokenizer, Lucene gives two tokens of half a character each, and we one whole.
- `lucene.thai`: a consonant or a vowel mark that stands alone with the sign `ฯ` behind it, or two of
  that sign in a row, can be cut in another place than in the reference.
- Sentences: some marks beyond the basic plane count as a comma in Java, and 0.1 % of long random
  mixes of punctuation are cut in another place. No difference was found on real text.
- A `mapping` character filter that replaces a character beyond the basic plane: an offset inside
  the replacement is the start of that character, where the reference has the middle of its
  surrogate pair.
- `flattenGraph` leaves the offsets of the tokens as they are. The reference gives every token of a
  position the tightest offsets among them: after `wordDelimiterGraph` with `preserveOriginal`,
  `foo-` ends where `foo` does.

## Queries and Lucene

The operators are compared with the real classes of the reference on random definitions, documents and
queries: ids, the bits of the scores and the error texts. The ignored test `query::compare::run_queries`
is our side of that comparison.

A `vectorSearch` in `$search` with `exact: true` and `score.boost.value` scores as if there were no boost.
The reference does the same. It is probably a bug there,
and we copy it on purpose. With `boost.path`, and in an approximate search, the boost counts.

Known differences:

- A query with two mistakes can show the other one of the two errors: `fuzzy` together with `synonyms`
  and an empty `query`, a wildcard path over fields that fail for different reasons (the reference goes
  over them in the order of a hash set), and a synonym query on a field without positions next to a path
  that cannot be searched at all.
- Two fuzzy terms that expand to the same word, or a fuzzy term next to that word: the reference keeps the
  document frequency of either one, and which one changes from start to start.
- Regular expressions: a pattern that needs more than about 4 million states, groups nested deeper than
  200 and bounds of more than 500 digits are refused, where Lucene goes on until it has no memory or stack.
- `scoreDetails`: the values are the same, but the order of clauses can differ where the reference takes it
  from a hash map (a wildcard path, or a word that is twice in a query). An exact `vectorSearch` with a
  filter does not show the filter, and a fuzzy `autocomplete` does not show Java's object number.

## Testing

- `engine/reference.rs` is a second, naive engine that exists only in tests. Random documents, in
  random segments with changes and merges between, and random query trees must give the same
  documents, bit-equal scores and counts in both, for `run` and for `top`. A new kind of query
  belongs in its generator.

- `features/scratch.rs` runs the searches of a scenario file in this process, without mongod:
  `SCENARIOS=07a-query-features cargo test -p mongot scratch_features -- --ignored --nocapture`.
  `features/scratch/limits.txt` lists the scenarios it cannot run, with the reason.
- Unit tests sit next to the code they test.
- `scripts/check.sh <tag> <runner arguments>` builds the image `mongot-decaf:<tag>` and runs the
  conformance runner against it.

Float vector scores depend on the CPU, as in Java: the JVM sums in registers of 4, 8 or 16 lanes,
whichever the CPU has, and adds the lanes of a NEON register in pairs. The lane order on arm64 is taken
from the source of JDK 21 and has not been checked against a running arm64 JVM. That check is a
follow-up. It needs two arm64 hosts, one with NEON only (128 bits, for example AWS Graviton2) and one
with SVE of 256 bits (Graviton3). On each host, Docker pulls the arm64 variant of the reference image.
Record the goldens there from Java on a copy of the conformance directory, then check our arm64 image
against them. A golden without a tolerance compares scores bit for bit:

```
cp -r conformance /tmp/arm-conformance
runner record --conformance /tmp/arm-conformance --id 'vector.query.*' --id 'operators.vectorSearch.*'
runner check --conformance /tmp/arm-conformance --id 'vector.query.*' --id 'operators.vectorSearch.*' --image <our arm64 image>
```

A failing score in the check shows a different lane order.

## Building

`scripts/image.sh [tag] [amd64|arm64]` builds the image from this checkout, for example
`scripts/image.sh mongot-decaf:dev`. It needs only docker: it compiles in `rust:1.95-bookworm`,
the distribution of the image, so the binary links against the image's glibc. `arm64` cross-compiles
the image for arm64, and `scripts/push.sh` publishes an amd64 and an arm64 image under one name. Set
`CARGO_BUILD_JOBS` to use fewer cores.

`.cargo/config.toml` turns transparent huge pages off for jemalloc, which takes the idle memory from
about 120 MB to 7 MB. It also makes the amd64 binary need an x86-64-v2 CPU (SSE4.2 and POPCNT). The
vector kernels pick AVX2 and FMA, or AVX-512, at run time. The release profile builds with fat LTO
and one codegen unit.

The image has the licences in `/mongot-on-prem/licenses`: our own, those of the embedded data
(`resources/THIRD-PARTY.md`), of the Rust standard library, and of every crate. `scripts/licences.py`
writes the last from the sources of the crates, and names the ones that need a look.

`scripts/image.sh` compiles the amd64 binary with the profile in `pgo/mongot.profdata` when there is
one, and without one otherwise. `scripts/pgo.sh` makes it again in one command: it builds an
instrumented binary exactly as `image.sh` builds, runs it under the searches and writes of
`scripts/pgo-train.js` against a mongod in docker, and merges the profiles with the `llvm-profdata`
of the pinned toolchain `nightly-2026-04-02`, whose LLVM 22.1.2 is the one of rustc 1.95 (install
its `llvm-tools` component once). The profile names functions by the hashes of the crates, which
change with the workspace layout and the `--target` flag. So a profile only fits a binary that is
built from the same layout with the same command, which is why both scripts build the same way. Run
`pgo.sh` after changes to the code. An older profile still builds: LLVM leaves out the functions that
changed, and `image.sh` lists them as warnings ("no profile data available for function"). A
profile changes no result, only how fast the binary is.

The MongoDB driver is patched, see `patches/README.md`. Run `scripts/driver.sh` once after a
checkout and after `cargo clean`, before the first cargo command. `scripts/image.sh` and
`scripts/pgo.sh` run it by themselves.
