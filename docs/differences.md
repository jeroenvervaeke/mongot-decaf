# Differences from the Java mongot

This document lists what a user of the Rust mongot can notice compared with the Java mongot 1.80.0.

The conformance suite (`conformance/`) is 2363 test scenarios that were written against the Java mongot,
and the Rust mongot is tested with the same ones. The differences below are outside of what it checks,
and the result of a run is not part of this document. They were found by giving both the same random
input, or by reading the Java source. The mark (source) means that a difference was read in the source
and not tried.

## Do not use rc2 with `indexNamespace`

The images `rc1`, `rc2-pre`, `rc2-candidate` and `rc2` accept a vector index with `indexNamespace` and
then ignore it. That option divides an index by the value of a field, for example to keep the documents
of one tenant from another. In these images a query without `indexNamespace` finds the documents of
every tenant. Later versions refuse such an index, and an index that is stored already fails instead of
answering.

## Approximate vector search at one client in rc3.16 to rc3.24

In the images `rc3.16` to `rc3.24`, an approximate `$vectorSearch` that runs while no other query
runs can return different documents for the same query on the same index. Such a query walks the
graph on several threads, and the threads share which documents they have seen and how near a
document must be to be kept, so the result depends on which thread gets there first. The Java mongot
returns the same documents each time. Later versions walk the graph in fixed steps and merge the
steps in order, so the result is the same on any number of threads and on every run. Recall was the
same before and after.

## Indexes are kept in memory

This is the most important difference. The Java mongot reads an index from disk, and the operating
system caches the parts that are used. The Rust mongot keeps the terms, the values and the vectors of
every index in the memory of the process. On disk are only the source documents and the position in the
change stream from which it goes on.

- The memory that mongot needs grows with its indexes, by about 2.5 to 4 KB per document of 2.5 KB with
  five text fields, and about 4.3 KB per vector of 768 floats. When the process uses more than 85 % of
  the memory it may have, or comes within 256 MB of it, indexing pauses on every index until it uses
  10 % of the limit less. Searches go on over what is indexed, and `/health` stays `SERVING`, but
  changes in MongoDB are not seen meanwhile. Merges of segments go on, because they free memory, but
  one that would take the process within 128 MB of the limit waits. When indexing on every thread
  could reach the pause mark, it takes one thread and one batch at a time, in segments of 8,000
  documents. Memory that the index itself holds is not freed by waiting, so when the memory in use
  has not fallen by 1 % of the limit for 15 s, one batch is indexed anyway. While memory then stays within 5 % of the limit of where it
  was and 128 MB below the limit, or falls back there after a batch, the next batches follow
  without the wait; when it grows past that, the wait starts again. An index that needs more than the gate allows syncs slowly, but it never
  stops. The cache of pages
  of vectors gives up its memory first: it only takes what is left below the resume mark. The store of an index caches a 32nd of the limit, from 16 to 128 MB. The limit is that of
  the control group (`memory.max`), or else the memory of the host. On a small server Java indexes more. Of 200,000 documents of 2.5 KB,
  Java indexed all within 1 GB and within 600 MB. The Rust mongot indexed 110,000 within 1 GB (140,000
  after a restart) and 49,000 within 600 MB, and then paused.
- At start an index reads its segments and vectors back from the files of its last commit, as Lucene
  opens the segments of its last commit. The files are in a directory next to the store of the index,
  `<indexID>.<generation>.segments`, in a format of this implementation: Java's Lucene files are not
  read. When the files cannot be read, the index is built again from mongod, as Java does with an
  index directory it cannot read (`IndexDirectoryHelper.attemptToRecoverUnreadableIndex`). `/health` does not say `SERVING` until the
  indexes are loaded, and a search on an index that is not loaded yet gets "cannot query search index
  ... while in state UNKNOWN", as in Java (`LuceneSearchIndex.throwIfUnavailableForQuerying`). A commit writes the segments that are new since the last
  one. Of the vectors it writes the values of the new ones, and the graphs and deletions again when
  they changed. All values are written again when a third of the vectors are deleted and a copy
  without them takes their place, as a Lucene merge rewrites the vectors of the segments it merges.
- The index files of a Java data directory are not read, so the first start after a switch builds every
  index from MongoDB. The Java files stay where they are and take space until you delete them. A Java
  mongot that is started again on the same data directory goes on from its own files and its own
  position in the change stream, and finds what was written in the meantime. That was tried with one
  index and 1.80.0. When the change stream no longer has that position, Java builds the index again.

## Deliberate

These are choices.

| Difference | What a user notices |
| --- | --- |
| The binary needs an x86-64-v2 CPU: SSE4.2 and POPCNT, which Intel CPUs have since Nehalem (2008) and AMD CPUs since Bulldozer (2011). | On an older CPU the process stops at once with an illegal instruction. Java runs on any x86-64 CPU. mongod 5.0 and later need AVX, which implies x86-64-v2. |
| A document can be found as soon as its change is applied. Java shows changes at its refresh interval. | A write shows up earlier (source). |
| Hits with the same score come in the order in which the documents were indexed, or in that of the index sort. | In Java the order depends on which indexing thread took a document. |
| A `lowerBound` count is the exact count, but never more than max(threshold, batch size) + 1, unless the sort uses the score: then it is the exact count. | The number can differ from Java's, which depends on how the index is divided and changes between builds of the same index ([java-mongot-bugs.md](java-mongot-bugs.md) fault 18). Both are lower bounds. Where Java gives the same number on every build, it is ours. |
| After an unexpected error inside a cursor, the cursor is gone. | The next `getMore` answers `cursorId: <id>`. Java goes on with the cursor. We do not, because rows of the failed batch could be missing. |
| There are fixed limits where Java goes on until its stack or memory is full: 3,000 levels in a command, 4,000 nested groups in `queryString`, and in regular expressions 12 million states and transitions, 200 nested groups and 500 digits in a bound. | An error for such a request. With its default heap of 1 GiB, Java still answers a regular expression of 11.3 million states and transitions (`a?` 4750 times) and runs out of memory at 12.5 million (5000 times), which ends its process. |
| One server per data directory. A second server on the same `dataPath` exits with code 1 and logs "Failed to acquire exclusive lock on <dataPath>/mongot.lock. Another process may be running." The first one goes on. | Java 1.80.0 has no such lock. Its second server moves the first one's index files to the trash and builds them again, and the first one crashes with exit code 1 on a missing `write.lock`. |
| An index with `indexNamespace` or with a vector field of `engine: custom` is accepted when it is created, with the same reply as Java, and then gets the status `FAILED` with "Invalid definition: Custom vector engine indexes are not supported in the community build". All other indexes go on serving. When an existing index is changed to such a definition, its last valid build keeps serving, and the staged build is `FAILED` with "You are still using your last valid index". | The Java mongot accepts it and then exits with code 1 ("failed to update config"), because the community build lacks that engine, and again at every start while the catalog keeps the definition (docs/java-mongot-bugs.md, fault 1). When the catalog row of an index that Java already serves gains `indexNamespace`, Java goes on serving its build as READY without a staged build. |
| The log says once a minute what replication has waited for longer than a minute. | Extra lines, "Replication is waiting". |
| `numIndexingThreads` of `autoEmbedding.materializedView`, `numChangeStreamDecodingThreads` and `numEmbeddingThreads` start no threads. They limit how many batches of materialized views are written, how many batches of change stream events are decoded and how many requests go to the embedding provider at the same time, with Java's defaults. `numIndexingThreads` of `replication.mongodb` is the number of threads that index. | Work beyond the limit waits for its turn, as it waits for a thread in Java. |
| `embeddingProviderRpsLimit` makes a request to the embedding provider wait for its turn. Java refuses the request at once with "Client side rate limit exceeded, retry it later" and counts it as one of the 50 retries of the batch. | Under the limit nothing differs. Above it, Java embeds fewer texts per second than the limit and can give up a batch and take it up again from the last checkpoint. Here the provider gets exactly the limit. |
| A second view writer (`isAutoEmbeddingViewWriter: true` on two mongots) whose lease is out of date retries its commit with backoff. Java fails the commit with "Fails to update lease for ..." and runs the initial sync of the view again, on every commit. | In both, the second writer makes no progress and the first one's documents stay in the view. Java reads the whole source collection again on each attempt. |
| Indexing pauses while the process uses more than 85 % of its memory limit or comes within 256 MB of it, and goes on 10 % of the limit lower, or after 15 s in which memory did not fall, one batch at a time. | Searches go on over an index that grows slowly. The log says "Memory usage exceeded pause threshold, pausing indexing" and later "Memory usage fell below resume threshold, resuming indexing". Java has no such gate, because its index is on disk: it slows down instead. |
| A vector index applies every update that sets or removes a path of its stored source (`storedSource.include`), a path above one, or a path below one. Java skips an update that changes none of the indexed fields of a vector index. | `returnStoredSource` shows the new value. In Java it keeps showing the old one until the document changes in an indexed field ([java-mongot-bugs.md](java-mongot-bugs.md) fault 20). |
| While a scan compares a materialized view with its source, the view is read between `_id` bounds written as `{"$literal": <id>}`. Java writes the bare `_id`. | Nothing for most collections. Java reads a string `_id` that starts with `$` as a field path and one that starts with `$$` as a variable. With such an `_id` in the source, its index never builds ([java-mongot-bugs.md](java-mongot-bugs.md) fault 19). Here it builds. |
| An index is reported `STEADY` and answers queries as soon as its initial sync has read everything, while the first commit after the initial sync is still written. Java reports `INITIAL_SYNC` until that commit is on disk. A shutdown waits for the commit in both, up to 1 minute (5 minutes for an auto-embedding index), and then crashes with "timed out waiting to shut down". | Queries work earlier after an initial sync, for as long as that commit takes. A SIGKILL in that time loses the build in both, so the next start syncs again, but here the index was already `STEADY` before. |
| The image has a Docker `HEALTHCHECK`: every 10 s it runs `mongot --internalHealthCheck` with the image's config file, which asks `/health` at that config's `healthCheck.address` and exits 0 only on HTTP 200. Java's image has none. The option is hidden from `--help`; Java answers it with "Unknown option". | `docker ps` shows the container as `healthy` once mongot serves, and `unhealthy` after three failed checks in a row, for example while it cannot reach mongod. A container started with another config file or command line needs its own `--health-cmd`. |
| After a start, the server turns healthy within 10 ms of the indexes of its last run being loaded. Java looks once a second. | gRPC health is `SERVING`, and the first query is answered, up to a second earlier after a restart. Before that, both refuse calls as unavailable. |

## Unavoidable

| Difference | What a user notices |
| --- | --- |
| Paging tokens have another format. | A token from a Java mongot gets `"searchAfter" Invalid format for token value`. A client that pages during a switch has to start again. |
| Some settings tune Lucene: `refresh`, `mergePolicy` and `mergeScheduler` of `indexing.lucene`, and `vectorFloorSegmentMB` of `querying.lucene`. | They are accepted and checked, but change nothing. |
| `globalMemoryBudgetHeapPercent` and `perBatchMemoryBudgetHeapPercent` of `autoEmbedding.materializedView` are shares of the memory the process may use: the memory limit of its container (cgroup `memory.max`), or the memory of the host without one. Java takes them as shares of the JVM heap, which a Rust process does not have. | The same protection with another base. All batches of materialized views that are being embedded together hold at most the global share (default 100 %, no limit). A batch that does not fit fails with "Global auto-embedding memory budget exceeded; batch will be retried" and is retried. A batch above the per-batch share (default 50 %) is divided into parts, and each part is embedded and written before the next. The size of a batch is estimated as Java does: its documents plus their embeddings. |
| In an index definition `numPartitions`, and in a query `concurrent`, say how Lucene divides the work. | They change nothing here. |
| Explain and score details show numbers of documents and segments. | The numbers can differ, because the index is divided in another way. |
| Where Java follows the order of a hash map or a hash seed, we give one of the possible results. This concerns a fuzzy term next to the same plain term, two fuzzy terms that expand to the same word, the order of some clauses in score details, and which of several errors comes first. | A score or an order can differ for such a query. Java's own score for the fuzzy terms changes from start to start. |
| Java collects the texts of one request to the embedding provider in a hash set, so their order follows the set. We send them in the order of the documents and fields. | The requests hold the same texts. When the texts of one model, dimension count and quantization exceed one request (1000 texts, or 120,000 tokens estimated at 3 characters each), the split between the requests can differ. The number of requests is the same. |
| The last bits of a vector score depend on the vector width of the CPU, in Java too. | The last digits of a score can differ between machines. On arm64 CPUs with vectors of more than 128 bits they can also differ from Java (source). The lane order on arm64 is taken from the JDK source and not yet checked against a running arm64 JVM; architecture.md under "Testing" gives the check. |
| Java 21 knows Unicode 15, and we know Unicode 16. | The 5812 new characters count as letters or digits here, and as unassigned in Java. |
| The config monitor writes a changed view over the catalog row by `_id` alone, as Java does, because the conformance suite records exactly that filter. This is the same as Java, see [java-mongot-bugs.md](java-mongot-bugs.md) fault 3. | An `updateSearchIndex` at the moment the view of the index changes can answer ok and be lost. |
| There are no Java stack traces or thread names in the log. | A search in the log for a Java class in a stack trace finds nothing. |

## Open

The Rust mongot lacks these or does them differently without a good reason. Work on some of them is
under way, and none is promised.

| Difference | What a user notices |
| --- | --- |
| Logs and traces are not sent to an `otlp` endpoint, and the sampling settings of `tracing` are ignored. | The endpoint receives nothing. |
| Not all metrics of the Java mongot exist: the meters of Java threads and the JVM, and those of Lucene internals and of features this server does not have. [metrics.md](metrics.md) lists every one with the reason. | A dashboard made for the Java mongot has gaps where it uses them. |
| A request with several mistakes can report another one first. A missing field is reported after a wrong type in a later field. | The first error text differs. |
| `fieldLimit` limits the fields of one document. We count its indexed paths, and Java counts Lucene fields, of which a path can have several. | The limit is reached later here: a document that is over the limit in Java can be accepted (source). |
| Ranking: 3 of 18,000 random queries gave the hits another order. | Another order of hits for such a query. Java merges equal clauses in hash order (see "Unavoidable"), which explains the cases that were examined. Not every one of the three was. |
| Texts of `scoreDetails` and explain: 60 of 12,941 random cases differed. | Another text or number in the explanation. The ranking is not affected. |
| Highlighting: 4 of 4,000 random cases differed. | Another passage, or another score of it. |
| Explain of `vectorSearch` has no `collectors`. | That field is missing. |

Some analyzers cut or place words differently in rare cases, so that a search can miss or add a hit or a
highlight can start elsewhere. These are unusual sequences in `lucene.thai`, surrogate pairs on a buffer
border in `lucene.thai` and `lucene.smartcn`, sentence ends in random punctuation, and offsets after
`flattenGraph` or after a `mapping` character filter. On real text no difference showed up: 31 stock
analyzers were compared on Wikipedia text, and the rules that cut a text into sentences for highlights
on 165,924 texts in 35 languages. `flattenGraph` and `mapping` are not part of a stock analyzer, so this
says nothing about them. [architecture.md](architecture.md) describes the cases under "Analyzers and
Lucene", and those of queries under "Queries and Lucene".
