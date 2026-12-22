# Writes the entity table of Lucene's HTMLStripCharFilter: a name, a tab and the code point in hex.
import re, sys
src = open(sys.argv[1], encoding='utf-8').read()
body = src[src.index('String[] entities = {'):src.index('};', src.index('String[] entities = {'))]
items = re.findall(r'"((?:[^"\\]|\\.)*)"', body)
upper = dict(re.findall(r'upperCaseVariantsAccepted\.put\("(\w+)", "(\w+)"\)', src))
def char(s):
    s = re.sub(r'\\u([0-9A-Fa-f]{4})', lambda m: chr(int(m.group(1), 16)), s).replace('\\"', '"')
    assert len(s) == 1, s
    return '%04X' % ord(s)
out = ["# The character entities of Lucene's HTMLStripCharFilter: a name and its code point."]
for name, value in zip(items[::2], items[1::2]):
    out.append(f'{name}\t{char(value)}')
    if name in upper:
        out.append(f'{upper[name]}\t{char(value)}')
open(sys.argv[2], 'w').write('\n'.join(out) + '\n')
