"""Paired comparisons for process pool experiments. Resample entire randomized blocks."""
import csv
import math
from collections import defaultdict
from pathlib import Path

import numpy as np

OUT = Path(__file__).resolve().parents[1]/'docs/benchmarks/process-pool/validation'
COMPARISONS = [('main','main2'), ('off','off2'), ('all','all2'),
               ('main','off'), ('off','all'), ('main','all'),
               ('main','adaptive'), ('all','adaptive')]


def compare(a, b, indices, tail):
    def statistic(values):
        if tail:
            return np.quantile(values, .95, axis=-1, method='inverted_cdf')
        return np.median(values, axis=-1)

    left, right = statistic(a), statistic(b)
    lboot, rboot = statistic(a[indices]), statistic(b[indices])
    delta = rboot-lboot
    pct = (rboot/lboot-1)*100
    wins = int(np.sum(b < a))
    losses = int(np.sum(b > a))
    n = wins+losses
    p = min(1, 2*sum(math.comb(n, i) for i in range(min(wins, losses)+1))/2**n)
    return [len(a), left, right, right-left, '' if tail else np.median(b-a),
            np.quantile(delta, .95), (right/left-1)*100, np.quantile(pct, .95),
            *(['', '', ''] if tail else [wins, losses, f'{p:.5g}'])]


def summarize():
    rng = np.random.default_rng(53023)
    with (OUT/'summary.csv').open('w') as f:
        writer = csv.writer(f, lineterminator='\n')
        writer.writerow('run,case,baseline,variant,metric,stat,n,baseline_ms,variant_ms,diff_ms,paired_median_ms,upper95_ms,change_pct,upper95_pct,wins,losses,sign_p'.split(','))
        for path in sorted(OUT.glob('*.csv')):
            if path.stem == 'summary':
                continue
            groups = defaultdict(lambda: defaultdict(dict))
            hashes = {}
            with path.open() as source:
                for row in csv.DictReader(source):
                    sample = groups[row['case']][row['lane']]
                    assert row['pair'] not in sample
                    sample[row['pair']] = row
                    key = row['case'], row['state']
                    assert hashes.setdefault(key, row['sha256']) == row['sha256']
            for case, lanes in groups.items():
                pairs = sorted(lanes['main'])
                assert all(sorted(rows) == pairs for rows in lanes.values())
                indices = rng.integers(len(pairs), size=(10000, len(pairs)))
                for left, right in COMPARISONS:
                    if not {left, right} <= lanes.keys():
                        continue
                    for field in (['wall_ms'] if path.stem == 'watch' else ['wall_ms', 'cpu_ms']):
                        a, b = [np.array([float(lanes[lane][i][field]) for i in pairs])
                                for lane in (left, right)]
                        for tail in (False, True):
                            values = compare(a, b, indices, tail)
                            writer.writerow([path.stem, case, left, right, field,
                                             'p95' if tail else 'median',
                                             *(round(x, 4) if isinstance(x, float)
                                               else x for x in values)])


if __name__ == '__main__':
    summarize()
