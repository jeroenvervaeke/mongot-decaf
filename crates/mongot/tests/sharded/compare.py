"""compare.py <reference.jsonl> <other.jsonl>...: compares the replies of run.sh per query.

Rows that tie on their sort keys may come in any order, so a reply counts as equal when only
tied rows moved. Paging inside a group of tied rows is not comparable across shards: each shard
resolves the token's document id in its own index, Java's mongot included. The exit code is 1
when a reply differs otherwise."""
import json
import sys

SORTS = [['n'], ['d'], ['t', 'n'], ['score', 'n']]


def load(path):
    return {(row := json.loads(line))['id']: row for line in open(path) if line.startswith('{')}


def norm(x):
    """Numbers as floats to 5 places, tokens left out: they hold document ids of an index."""
    if isinstance(x, dict):
        if '$numberDouble' in x:
            return round(float(x['$numberDouble']), 5)
        if '$numberInt' in x or '$numberLong' in x:
            return float(next(iter(x.values())))
        return {k: norm(v) for k, v in x.items() if k != 'token'}
    if isinstance(x, list):
        return [norm(v) for v in x]
    return x


def keys(query):
    """The fields that order the rows of a query, or None when the order is not by a key."""
    words = query.split()
    if words[0] == 'sort':
        return SORTS[int(words[2])]
    if words[0] in ('page', 'stored', 'facet') and words[1] != 'score':
        return ['n']
    if words[0] in ('score', 'page', 'highlight', 'count', 'before', 'synonyms', 'vector'):
        return ['score']
    return None


def kind(query, ref, other):
    a, b = norm(ref), norm(other)
    if a == b:
        return 'same'
    if 'error' in a and 'error' in b:
        # mongos names the shard that answered first.
        return 'same error' if a['error'].split('::')[-1] == b['error'].split('::')[-1] else 'different'
    if 'docs' not in a or 'docs' not in b:
        return 'different'
    k = keys(query)
    if k is not None:
        cells = lambda reply: [[row.get(f) for f in k] for row in reply['docs']]
        if cells(a) == cells(b):
            return 'tied rows'
        valued = lambda reply: [c for c in cells(reply) if None not in c]
        shorter, longer = sorted((valued(a), valued(b)), key=len)
        if query.startswith('page') and longer[:len(shorter)] == shorter:
            return 'paging in a tie'
    if query.startswith('facet in search') and [row['m'] for row in a['docs']] == [row['m'] for row in b['docs']]:
        return 'tied rows'
    if sorted(map(json.dumps, a['docs'])) == sorted(map(json.dumps, b['docs'])):
        return 'tied rows'
    return 'different'


def main():
    ref = load(sys.argv[1])
    bad = False
    for path in sys.argv[2:]:
        other = load(path)
        kinds = {query: kind(query, ref[query], other.get(query, {})) for query in ref}
        counts = {k: list(kinds.values()).count(k) for k in sorted(set(kinds.values()))}
        rows = sum(1 for reply in ref.values() if reply.get('docs'))
        print(f'{path}: {len(ref)} queries, {rows} with rows in the reference: {counts}')
        for query, k in kinds.items():
            if k == 'different':
                bad = True
                print(f'  different: {query}\n    reference {json.dumps(ref[query])[:300]}\n    other     {json.dumps(other.get(query))[:300]}')
    sys.exit(1 if bad else 0)


if __name__ == '__main__':
    main()
