"""Paired block bootstrap summarizer for v2_*.csv (off vs adaptive-v2)."""
import csv
import math
import os
from collections import defaultdict
from pathlib import Path
import numpy as np

ENV_DIR = Path(
    os.environ.get(
        'POOL_VALIDATION_OUT',
        'docs/benchmarks/process-pool/local-v2',
    )
).resolve()

BOOT_DRAWS = 5000


def sign_test_two_sided(wins, losses):
    n = wins + losses
    if n == 0:
        return 1.0
    k = min(wins, losses)
    if n <= 1000:
        prob = sum(math.comb(n, i) for i in range(k + 1)) * (0.5 ** n)
        return min(1.0, 2.0 * prob)
    z = (abs(wins - losses) - 1) / math.sqrt(n)
    return min(1.0, math.erfc(z / math.sqrt(2)))


def paired_bootstrap(a, b, blocks, seed=20261215):
    # Keep all edits within a watch process together.
    a, b = (x.reshape(blocks, -1) for x in (a, b))
    rng = np.random.default_rng(seed)
    draws = []
    for offset in range(0, BOOT_DRAWS, 250):
        n = min(250, BOOT_DRAWS - offset)
        idx = rng.integers(0, blocks, size=(n, blocks))
        x, y = (v[idx].reshape(n, -1) for v in (a, b))
        mx, my = (np.median(v, axis=1) for v in (x, y))
        px, py = (np.percentile(v, 95, axis=1, method='inverted_cdf') for v in (x, y))
        draws.append(((my / mx - 1) * 100, my - mx, (py / px - 1) * 100))
    rel, absolute, tail = np.concatenate(draws, axis=1)
    return (*np.percentile(rel, [2.5, 97.5, 95]), np.percentile(absolute, 95),
            np.percentile(tail, 95))


def summarize_file(csv_path, comparisons):
    rows = defaultdict(lambda: defaultdict(list))
    with csv_path.open() as f:
        for r in csv.DictReader(f):
            rows[(r['case'], r['lane'])][int(r['pair'])].append(
                (float(r['wall_ms']), float(r['cpu_ms']))
            )
    cases = sorted({k[0] for k in rows})
    out = []
    for case in cases:
        for base_lane, cand_lane in comparisons:
            if (case, base_lane) not in rows or (case, cand_lane) not in rows:
                continue
            assert rows[case, base_lane].keys() == rows[case, cand_lane].keys()
            pairs = sorted(rows[case, base_lane])
            width = len(rows[case, base_lane][pairs[0]])
            a_wall, b_wall, a_cpu, b_cpu = [], [], [], []
            for p in pairs:
                la = rows[(case, base_lane)][p]
                lb = rows[(case, cand_lane)][p]
                assert len(la) == len(lb) == width
                for (wa, ca), (wb, cb) in zip(la, lb):
                    a_wall.append(wa)
                    b_wall.append(wb)
                    a_cpu.append(ca)
                    b_cpu.append(cb)
            if not a_wall:
                continue
            a_arr = np.array(a_wall)
            b_arr = np.array(b_wall)
            med_a, med_b = float(np.median(a_arr)), float(np.median(b_arr))
            p90_a, p90_b = float(np.percentile(a_arr, 90)), float(np.percentile(b_arr, 90))
            p95_a, p95_b = float(np.percentile(a_arr, 95, method='inverted_cdf')), float(np.percentile(b_arr, 95, method='inverted_cdf'))
            diff_med = float(np.median(b_arr - a_arr))
            rel_pct = (med_b - med_a) / med_a * 100.0
            ci_lo, ci_hi, u95, abs95, tail95 = paired_bootstrap(a_arr, b_arr, len(pairs))
            paired = np.median((b_arr - a_arr).reshape(len(pairs), -1), axis=1)
            wins = int(np.sum(paired < 0))
            losses = int(np.sum(paired > 0))
            pval = sign_test_two_sided(wins, losses)
            cpu_a = float(np.median(a_cpu))
            cpu_b = float(np.median(b_cpu))
            cpu_pct = ((cpu_b - cpu_a) / cpu_a * 100.0) if cpu_a > 0 else 0.0
            out.append({
                'experiment': csv_path.stem,
                'case': case,
                'comparison': f'{base_lane}->{cand_lane}',
                'n': len(a_arr),
                'blocks': len(pairs),
                'upper95_ms': round(abs95, 3),
                'p95_upper95_pct': round(tail95, 2),
                'base_med_ms': round(med_a, 2),
                'cand_med_ms': round(med_b, 2),
                'diff_med_ms': round(diff_med, 2),
                'rel_pct': round(rel_pct, 2),
                'ci95_lo': round(ci_lo, 2),
                'ci95_hi': round(ci_hi, 2),
                'upper95': round(u95, 2),
                'base_p90_ms': round(p90_a, 2),
                'cand_p90_ms': round(p90_b, 2),
                'base_p95_ms': round(p95_a, 2),
                'cand_p95_ms': round(p95_b, 2),
                'wins': wins,
                'losses': losses,
                'sign_p': f'{pval:.4g}',
                'base_cpu_ms': round(cpu_a, 2),
                'cand_cpu_ms': round(cpu_b, 2),
                'cpu_rel_pct': round(cpu_pct, 2),
            })
    return out


def main():
    files = sorted(ENV_DIR.glob('v2_*.csv'))
    files = [f for f in files if f.name != 'v2_summary.csv']
    comps = [('off', 'adaptive-v2')]
    all_rows = []
    for f in files:
        all_rows.extend(summarize_file(f, comps))
    out_csv = ENV_DIR / 'v2_summary.csv'
    if not all_rows:
        print('No v2_*.csv files found')
        return
    with out_csv.open('w', newline='') as f:
        w = csv.DictWriter(f, fieldnames=list(all_rows[0].keys()), lineterminator='\n')
        w.writeheader()
        w.writerows(all_rows)
    print(f'Wrote {len(all_rows)} rows to {out_csv}')
    for r in all_rows:
        if r['comparison'] == 'off->adaptive-v2':
            print(
                f"{r['experiment']:18s} {r['case']:15s} {r['comparison']:21s} "
                f"n={r['n']:3d} {r['base_med_ms']:7.2f}->{r['cand_med_ms']:7.2f}ms "
                f"({r['rel_pct']:+6.2f}%, u95={r['upper95']:+6.2f}%) "
                f"W/L={r['wins']}/{r['losses']} cpu={r['cpu_rel_pct']:+6.2f}%"
            )


if __name__ == '__main__':
    main()
