// Every query through mongos; one JSON line per query.
db.getSiblingDB('admin').auth('root', 'rootpass');
const c = db.getSiblingDB('test').c;
const run = (id, pipeline) => {
  let out;
  try { out = {id, docs: c.aggregate(pipeline).toArray()}; } catch (e) { out = {id, error: e.code + ' ' + e.message}; }
  print(EJSON.stringify(out, {relaxed: false}));
  return out;
};
const meta = {$project: {_id: 1, score: {$meta: 'searchScore'}}};
const sorts = [{n: 1}, {d: -1}, {t: 1, n: -1}, {score: {$meta: 'searchScore'}, n: 1}];
const ops = {text: {text: {path: 's', query: 'fox dog'}}, all: {exists: {path: 's'}}, half: {range: {path: 'g', gte: 0}}, none: {range: {path: 'g', gte: 1000}}};
for (const [o, op] of Object.entries(ops)) {
  run(`score ${o}`, [{$search: {...op}}, {$limit: 7}, meta]);
  run(`count ${o}`, [{$search: {...op, count: {type: 'total'}}}, {$limit: 3}, {$project: {_id: 1, m: '$$SEARCH_META'}}]);
  sorts.forEach((sort, i) => run(`sort ${o} ${i}`, [{$search: {...op, sort}}, {$skip: 2}, {$limit: 9}, {$project: {_id: 1, n: 1, t: 1, d: 1}}]));
  run(`facet ${o}`, [{$searchMeta: {facet: {operator: op, facets: {t: {type: 'string', path: 't'}, n: {type: 'number', path: 'n', boundaries: [0, 25, 50, 75], default: 'other'}, d: {type: 'date', path: 'd', boundaries: [new Date(1600000000000), new Date(1605000000000), new Date(1611000000000)]}}}}}]);
  const metrics = {c: {type: 'count'}, s: {type: 'sum', path: 'n'}, a: {type: 'avg', path: 'n'}, lo: {type: 'min', path: 'n'}, hi: {type: 'max', path: 'n'}, f: {type: 'first', path: 'n'}, l: {type: 'last', path: 'd'}};
  run(`metrics sorted ${o}`, [{$searchMeta: {facet: {operator: op, facets: {t: {type: 'string', path: 't', aggregations: metrics}, n: {type: 'number', path: 'n', boundaries: [0, 50, 100], aggregations: {f: {type: 'first', path: 't'}, s: {type: 'sum', path: 'n'}}}}}, sort: {d: 1}}}]);
  run(`metrics nested ${o}`, [{$searchMeta: {facet: {operator: op, facets: {t: {type: 'string', path: 't', facets: {n: {type: 'number', path: 'n', boundaries: [0, 50, 100], aggregations: {a: {type: 'avg', path: 'n'}, f: {type: 'first', path: 'n'}}}}}}}, sort: {n: -1}}}]);
  run(`facet in search ${o}`, [{$search: {facet: {operator: op, facets: {t: {type: 'string', path: 't'}}}, sort: {n: 1}}}, {$limit: 4}, {$project: {_id: 1, m: '$$SEARCH_META'}}]);
  run(`highlight ${o}`, [{$search: {...op, highlight: {path: 's'}}}, {$limit: 5}, {$project: {_id: 1, h: {$meta: 'searchHighlights'}}}]);
  run(`stored ${o}`, [{$search: {...op, returnStoredSource: true, sort: {n: -1}}}, {$limit: 6}]);
  // Paging: a token from the first page leads to the next one, or back.
  const first = run(`page first ${o}`, [{$search: {...op, sort: {n: 1}}}, {$limit: 10}, {$project: {_id: 1, n: 1, token: {$meta: 'searchSequenceToken'}}}]);
  const rows = first.docs || [];
  for (const at of [4, 9]) {
    if (!rows[at]) continue;
    run(`page after ${o} ${at}`, [{$search: {...op, sort: {n: 1}, searchAfter: rows[at].token}}, {$limit: 6}, {$project: {_id: 1, n: 1}}]);
    run(`page before ${o} ${at}`, [{$search: {...op, sort: {n: 1}, searchBefore: rows[at].token}}, {$limit: 3}, {$project: {_id: 1, n: 1}}]);
  }
  const unsorted = run(`page score ${o}`, [{$search: {...op}}, {$limit: 8}, {$project: {_id: 1, token: {$meta: 'searchSequenceToken'}}}]);
  if ((unsorted.docs || [])[5]) run(`page score after ${o}`, [{$search: {...op, searchAfter: unsorted.docs[5].token}}, {$limit: 5}, meta]);
}
const v = [0.1, -0.2, 0.3, 0.05];
run('vector', [{$vectorSearch: {index: 'vec', path: 'k', queryVector: v, numCandidates: 60, limit: 7}}, {$project: {_id: 1, score: {$meta: 'vectorSearchScore'}}}]);
run('vector exact', [{$vectorSearch: {index: 'vec', path: 'k', queryVector: v, exact: true, limit: 9}}, {$project: {_id: 1, score: {$meta: 'vectorSearchScore'}}}]);
run('vector filter half', [{$vectorSearch: {index: 'vec', path: 'k', queryVector: v, numCandidates: 60, limit: 5, filter: {g: {$gte: 0}}}}, {$project: {_id: 1, score: {$meta: 'vectorSearchScore'}}}]);
run('vector filter t', [{$vectorSearch: {index: 'vec', path: 'k', queryVector: v, exact: true, limit: 12, filter: {t: 'red'}}}, {$project: {_id: 1, score: {$meta: 'vectorSearchScore'}}}]);
run('vector in search', [{$search: {vectorSearch: {path: 'k', queryVector: v, limit: 5, exact: true}}}, meta]);
run('vector in search boost', [{$search: {vectorSearch: {path: 'k', queryVector: v, limit: 5, exact: true, score: {boost: {value: 3}}}}}, meta]);
run('vector in search boost approx', [{$search: {vectorSearch: {path: 'k', queryVector: v, limit: 5, numCandidates: 50, score: {boost: {value: 3}}}}}, meta]);
run('vector in search approx', [{$search: {vectorSearch: {path: 'k', queryVector: v, limit: 5, numCandidates: 50}}}, meta]);
// searchBefore with a first metric and no sort, from a token of the same query.
const tok = run('before token', [{$search: {exists: {path: 's'}}}, {$limit: 3}, {$project: {_id: 1, token: {$meta: 'searchSequenceToken'}}}]);
if ((tok.docs || [])[2]) run('before first metric', [{$searchMeta: {facet: {facets: {t: {type: 'string', path: 't', aggregations: {f: {type: 'first', path: 'n'}}}}}, searchBefore: tok.docs[2].token}}]);
if ((tok.docs || [])[2]) run('before first metric search', [{$search: {facet: {facets: {t: {type: 'string', path: 't', aggregations: {f: {type: 'first', path: 'n'}}}}}, searchBefore: tok.docs[2].token}}, {$limit: 2}, {$project: {_id: 1, m: '$$SEARCH_META'}}]);
for (const [w, word] of [['wolf', 'wolf'], ['hound', 'hound']]) {
  run(`synonyms ${w}`, [{$search: {text: {path: 's', query: word, synonyms: 'syn'}, count: {type: 'total'}}}, {$limit: 4}, {$project: {_id: 1, score: {$meta: 'searchScore'}, m: '$$SEARCH_META'}}]);
  run(`synonyms ${w} half`, [{$search: {compound: {must: [{text: {path: 's', query: word, synonyms: 'syn'}}], filter: [{range: {path: 'g', gte: 0}}]}, count: {type: 'total'}}}, {$limit: 3}, {$project: {_id: 1, m: '$$SEARCH_META'}}]);
}
// Errors.
run('error sort path', [{$search: {exists: {path: 's'}, sort: {s: 1}}}]);
run('error facet path', [{$searchMeta: {facet: {facets: {x: {type: 'string', path: 's'}}}}}]);
run('error metric without sort', [{$searchMeta: {facet: {facets: {t: {type: 'string', path: 't', aggregations: {f: {type: 'first', path: 'n'}}}}}, sort: {score: {$meta: 'searchScore'}}}}]);
run('error operator', [{$search: {text: {path: 's'}}}]);
run('error return scope', [{$search: {exists: {path: 's'}, returnScope: {path: 'e'}}}]);
run('error vector index', [{$vectorSearch: {index: 'vec', path: 'nope', queryVector: v, numCandidates: 10, limit: 3}}]);
