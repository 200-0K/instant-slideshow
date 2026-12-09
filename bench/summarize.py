"""Medians per scenario and app from run.sh output (several files may be given).

Usage: python3 summarize.py results.jsonl [more.jsonl ...]
"""
import collections
import json
import statistics
import sys

runs = collections.defaultdict(list)
for path in sys.argv[1:]:
    for line in open(path, encoding='utf-8'):
        o = json.loads(line)
        runs[(o['scenario'], o['app'])].append(o['r'])

for (scenario, app), rs in sorted(runs.items()):
    out = {}
    for k in sorted({k for r in rs for k in r}):
        vals = [r[k] for r in rs if k in r]
        if all(isinstance(v, (int, float)) and not isinstance(v, bool) for v in vals):
            out[k] = round(statistics.median(vals), 1)
        elif all(isinstance(v, list) for v in vals):
            flat = [x for v in vals for x in v]
            if flat and k.startswith('nav_latency'):
                out[k] = {'median': round(statistics.median(flat), 1), 'max': max(flat), 'n': len(flat)}
            else:
                out[k] = vals[0]
    print(f'{scenario:20} {app:3} x{len(rs)} {json.dumps(out)}')
