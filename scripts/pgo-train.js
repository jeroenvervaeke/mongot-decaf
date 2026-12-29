// The workload of scripts/pgo.sh, run by mongosh against a mongod whose search goes to the
// instrumented mongot. `phase` is "load" (documents and indexes) or "query" (one client's queries
// and writes). The documents and the queries come from fixed seeds, so every run trains the same.
let seed = typeof client === "number" ? 1000 + client : 12345;
// mulberry32: an LCG in float arithmetic repeats after about 10k draws, which is 14 vectors.
const rnd = () => {
  seed = (seed + 0x6d2b79f5) | 0;
  let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
  t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
  return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
};
const word = () => { const r = Math.floor(Math.pow(rnd(), 2.5) * 5000); return "w" + r.toString(36) + ["", "ing", "ed", "s"][r % 4]; };
const words = (n) => Array.from({length: n}, word).join(" ");
const vector = () => { const v = Array.from({length: 768}, () => rnd() * 2 - 1); const n = Math.hypot(...v); return v.map((x) => x / n); };
const d = db.getSiblingDB("pgo");
const TEXT = 200000, VECTORS = 20000;

if (phase === "load") {
  d.dropDatabase();
  for (let b = 0; b < TEXT; b += 10000) {
    d.text.insertMany(Array.from({length: 10000}, (_, i) => ({_id: b + i, title: words(3), body: words(12),
      category: "c" + String(1 + Math.floor(rnd() * 50)).padStart(2, "0"), year: 1950 + Math.floor(rnd() * 75),
      published: new Date(1e12 + Math.floor(rnd() * 7e11)), rating: rnd() * 10})), {ordered: false});
  }
  for (let b = 0; b < VECTORS; b += 1000) {
    d.vec.insertMany(Array.from({length: 1000}, (_, i) => ({_id: b + i, v: vector(), cat: Math.floor(rnd() * 10)})), {ordered: false});
  }
  d.text.createSearchIndex({name: "default", definition: {mappings: {dynamic: false, fields: {title: {type: "string"}, body: {type: "string"},
    category: [{type: "token"}, {type: "stringFacet"}], year: {type: "number"}, published: {type: "date"}, rating: {type: "number"}}}}});
  d.vec.createSearchIndex({name: "vec", type: "vectorSearch", definition: {fields: [
    {type: "vector", path: "v", numDimensions: 768, similarity: "cosine"}, {type: "filter", path: "cat"}]}});
  // The initial syncs are done when both indexes can be queried.
  const ready = (coll) => { const indexes = coll.getSearchIndexes(); return indexes.length > 0 && indexes.every((index) => index.queryable); };
  while (!ready(d.text) || !ready(d.vec)) sleep(500);
  print("loaded");
}

if (phase === "query") {
  const search = (stage) => d.text.aggregate([{$search: stage}, {$limit: 10}]).toArray();
  const queries = [
    () => search({text: {query: word(), path: "body"}}),
    () => search({phrase: {query: `${word()} ${word()}`, path: "body", slop: 1}}),
    () => search({compound: {must: [{text: {query: word(), path: "body"}}], filter: [{range: {path: "year", gte: 1980}}],
      should: [{equals: {path: "category", value: "c01"}}]}}),
    () => search({text: {query: word(), path: "body", fuzzy: {maxEdits: 1}}}),
    () => search({wildcard: {query: word().slice(0, 3) + "*", path: "title", allowAnalyzedField: true}}),
    () => d.text.aggregate([{$searchMeta: {facet: {operator: {text: {query: word(), path: "body"}}, facets: {c: {type: "string", path: "category"}}}}}]).toArray(),
    () => search({text: {query: word(), path: "body"}, sort: {rating: -1}}),
    () => search({text: {query: word(), path: "body"}, highlight: {path: "body"}}),
    () => d.vec.aggregate([{$vectorSearch: {index: "vec", path: "v", queryVector: vector(), numCandidates: 100, limit: 10}}]).toArray(),
    () => d.vec.aggregate([{$vectorSearch: {index: "vec", path: "v", queryVector: vector(), exact: true, limit: 10}}]).toArray(),
  ];
  for (let round = 0; round < rounds; round++) {
    queries.forEach((query) => query());
    // Replication: changes to documents that searches then see.
    d.text.updateOne({_id: Math.floor(rnd() * TEXT)}, {$set: {body: words(12), rating: rnd() * 10}});
  }
  print("queried");
}
