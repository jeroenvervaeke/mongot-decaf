// The data both clusters get: g < 0 on shard sh1, g >= 0 on shard sh2.
const admin = db.getSiblingDB('admin');
admin.auth('root', 'rootpass');
sh.stopBalancer();
admin.runCommand({enableSharding: 'test', primaryShard: 'sh1'});
const t = db.getSiblingDB('test');
t.createCollection('c');
admin.runCommand({shardCollection: 'test.c', key: {g: 1}});
admin.runCommand({split: 'test.c', middle: {g: 0}});
admin.runCommand({moveChunk: 'test.c', find: {g: 0}, to: 'sh2'});
let seed = 7;
const rnd = () => (seed = (seed * 1103515245 + 12345) % 2147483648) / 2147483648;
const pick = (xs) => xs[Math.floor(rnd() * xs.length)];
const words = ['quick', 'brown', 'fox', 'dog', 'cat', 'bee', 'roam', 'foam', 'café', 'the'];
const docs = [];
for (let i = 0; i < 300; i++) {
  const doc = {_id: i, g: i - 150, s: Array.from({length: 2 + Math.floor(rnd() * 6)}, () => pick(words)).join(' '),
    t: pick(['red', 'green', 'blue', 'black']), n: Math.round(rnd() * 1000) / 10, d: new Date(1600000000000 + Math.floor(rnd() * 1e10)),
    k: [rnd() - 0.5, rnd() - 0.5, rnd() - 0.5, rnd() - 0.5]};
  if (i % 17 == 0) delete doc.n;
  docs.push(doc);
}
t.c.insertMany(docs);
// An unsharded synonym collection lives on the primary shard sh1 only.
t.syn.insertMany([{mappingType: 'equivalent', synonyms: ['fox', 'wolf']}, {mappingType: 'explicit', input: ['hound'], synonyms: ['dog']}]);
t.c.createSearchIndex('default', {mappings: {dynamic: false, fields: {
  s: {type: 'string'}, t: {type: 'token'}, n: {type: 'number'}, d: {type: 'date'}, g: {type: 'number'}, k: {type: 'vector', numDimensions: 4, similarity: 'cosine'}}},
  storedSource: {include: ['s', 'n', 't']}, synonyms: [{name: 'syn', analyzer: 'lucene.standard', source: {collection: 'syn'}}]});
t.c.createSearchIndex({name: 'vec', type: 'vectorSearch', definition: {fields: [
  {type: 'vector', path: 'k', numDimensions: 4, similarity: 'cosine'}, {type: 'filter', path: 't'}, {type: 'filter', path: 'g'}]}});
for (let i = 0; i < 300; i++) {
  const ready = t.c.aggregate([{$listSearchIndexes: {}}]).toArray();
  if (ready.length == 2 && ready.every((x) => x.queryable)) { print('ready ' + i); break; }
  sleep(1000);
}
sleep(15000);
printjson(t.c.aggregate([{$listSearchIndexes: {}}, {$project: {name: 1, status: 1, queryable: 1}}]).toArray());
printjson(admin.runCommand({count: 'c', query: {g: {$lt: 0}}, $db: 'test'}));
