"""Summarize randomized complete blocks with exact paired sign inference."""
from collections import defaultdict
import csv
import math
from pathlib import Path
from statistics import median

root = Path(__file__).resolve().parents[1]/'docs/benchmarks/process-pool'


def cdf(n, k):
    return sum(math.comb(n, i) for i in range(k+1))/2**n


def summary(a, b):
    assert a.keys() == b.keys()
    n = len(b)
    x = sorted(b.values())
    d = sorted(b[i]-a[i] for i in a)
    win = sum(v < 0 for v in d)
    loss = sum(v > 0 for v in d)
    p = min(1, 2*cdf(win+loss, min(win, loss)))
    k = sum(cdf(n, i) <= .025 for i in range(n//2))
    return [n, median(a.values()), median(x), x[math.ceil(.90*n)-1],
            x[math.ceil(.95*n)-1], median(d), d[k-1] if k else '',
            d[-k] if k else '', win, loss, n-win-loss, f'{p:.6g}']


with (root/'summary.csv').open('w') as out:
    writer = csv.writer(out, lineterminator='\n')
    writer.writerow('run,kind,n,jobs,stage,metric,lane,pairs,main_median,median,p90,p95,paired_delta,lo95,hi95,wins,losses,ties,p'.split(','))
    for path in sorted(root.glob('*.csv')):
        if path.stem == 'summary':
            continue
        fields = {'watch': ['wall_ms'], 'metrics': ['starts', 'resolvers', 'init_us'],
                  'memory': ['rss_kib', 'pss_kib']}.get(path.stem, ['wall_ms', 'cpu_ms'])
        groups = defaultdict(lambda: defaultdict(dict))
        with path.open() as f:
            for row in csv.DictReader(f):
                for field in fields:
                    key = row['kind'], row['n'], row['jobs'], row['stage'], field
                    group = groups[key][row['lane']]
                    assert row['pair'] not in group
                    group[row['pair']] = float(row[field])
        for key, lanes in groups.items():
            for name, times in sorted(lanes.items()):
                values = summary(lanes['main'], times)
                writer.writerow([path.stem, *key, name,
                                 *(round(x, 4) if isinstance(x, float) else x
                                   for x in values)])
