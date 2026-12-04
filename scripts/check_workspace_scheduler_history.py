#!/usr/bin/env python3
"""Check actual builder intervals, independent of worker-count metrics."""
import json
from pathlib import Path
import sys

history, jobs, cross, same = sys.argv[1:5]
ready = int(sys.argv[5]) if len(sys.argv) > 5 else 0
dag = int(sys.argv[6]) if len(sys.argv) > 6 else 0
jobs, cross, same = int(jobs), int(cross), int(same)
records = [json.loads(path.read_text()) for path in Path(history).glob('*.json')]
pairs = {}
for record in records:
    key = (record['package'], record['stage'], record['input'])
    pairs.setdefault(key, {})[record['event']] = record
intervals = []
for key, events in pairs.items():
    assert set(events) == {'start', 'end'}, (key, events)
    start, end = events['start'], events['end']
    assert start['pid'] == end['pid'] and start['time'] < end['time'], key
    intervals.append((key, start['time'], end['time'], start['pid']))
assert len({interval[3] for interval in intervals}) <= jobs, intervals
points = sorted((time, delta) for _, start, end, _ in intervals for time, delta in [(start, 1), (end, -1)])
active = peak = 0
for _, delta in points:
    active += delta
    peak = max(peak, active)
assert active == 0 and peak <= jobs, (active, peak, jobs)
def overlap(a, b):
    return max(a[1], b[1]) < min(a[2], b[2]) and a[3] != b[3]
witnesses = [(a, b) for i, a in enumerate(intervals) for b in intervals[i+1:] if overlap(a, b)]
if cross:
    assert any({a[0][0], b[0][0]} == {'schedule_a', 'schedule_b'} for a, b in witnesses), intervals
if same:
    assert any(a[0][0] == b[0][0] == 'schedule_a' for a, b in witnesses), intervals
if not dag:
    # The dependent member follows a within each phase. All generated-library
    # consumers wait for every seed action, even on an otherwise independent member.
    for a in intervals:
        for b in intervals:
            if a[0][1] == b[0][1] and a[0][0] == 'schedule_a' and b[0][0] == 'schedule_c':
                assert a[2] <= b[1], (a, b)
            if a[0][1] == 'seed' and b[0][1] == 'summary':
                assert a[2] <= b[1], (a, b)
else:
    # Under the workspace normal-phase DAG, dependent schedule_c still waits
    # for schedule_a within each phase (and for schedule_a seeds before its
    # summary), and every package runs its own seed before its summary.
    for a in intervals:
        for b in intervals:
            if a[0][0] == 'schedule_a' and b[0][0] == 'schedule_c':
                if a[0][1] == b[0][1] or (a[0][1] == 'seed' and b[0][1] == 'summary'):
                    assert a[2] <= b[1], (
                        f'dependent schedule_c started before schedule_a finished: {(a, b)}'
                    )
            if a[0][0] == b[0][0] and a[0][1] == 'seed' and b[0][1] == 'summary':
                assert a[2] <= b[1], (
                    f'same-package summary started before seed finished: {(a, b)}'
                )
if ready:
    a = [row for row in intervals if row[0][0] == 'schedule_a' and row[0][1] == 'seed']
    b = next(row for row in intervals if row[0][0] == 'schedule_b' and row[0][1] == 'seed')
    c = next(row for row in intervals if row[0][0] == 'schedule_c' and row[0][1] == 'seed')
    assert max(row[2] for row in a) <= c[1] < b[2], (a, b, c)
if dag == 1:
    a_seeds = [row for row in intervals if row[0][0] == 'schedule_a' and row[0][1] == 'seed']
    a_summaries = [row for row in intervals if row[0][0] == 'schedule_a' and row[0][1] == 'summary']
    a_input_summary = next(
        (row for row in a_summaries if row[0][2] == 'lib/input.made.dart'),
        None,
    )
    b_default_seed = next(
        (
            row
            for row in intervals
            if row[0][0] == 'schedule_b'
            and row[0][1] == 'seed'
            and row[0][2] == 'lib/input.seed'
        ),
        None,
    )
    b_late_seed = next(
        (
            row
            for row in intervals
            if row[0][0] == 'schedule_b'
            and row[0][1] == 'seed'
            and row[0][2] == 'lib/late.seed'
        ),
        None,
    )
    c_seed = next(
        (row for row in intervals if row[0][0] == 'schedule_c' and row[0][1] == 'seed'),
        None,
    )
    assert a_seeds and a_input_summary and b_default_seed and b_late_seed and c_seed, (
        f'missing expected clean DAG intervals: {intervals}'
    )
    assert a_input_summary[1] < b_default_seed[2], (
        'DAG probe failed: schedule_a summary did not execute before slow '
        f'independent schedule_b default seed completed: a_summary={a_input_summary} '
        f'b_default_seed={b_default_seed}'
    )
    assert b_default_seed[2] <= b_late_seed[1], (
        'DAG probe failed: schedule_b late seed started before schedule_b '
        f'default seed finished: b_default_seed={b_default_seed} b_late_seed={b_late_seed}'
    )
    assert a_input_summary[2] <= b_late_seed[1], (
        'DAG visibility probe was not exercised: schedule_a lib/input.summary '
        'did not finish and stage before schedule_b late seed started: '
        f'a_summary={a_input_summary} b_late_seed={b_late_seed} '
        f'b_default_seed={b_default_seed}'
    )
    b_late_seed_end = pairs[b_late_seed[0]]['end']
    assert b_late_seed_end.get('later_phase_summary_readable') is False, (
        'DAG visibility probe did not record later_phase_summary_readable=False '
        f'in schedule_b late seed: {b_late_seed_end}'
    )
elif dag == 2:
    a_input_summary = next(
        (
            row
            for row in intervals
            if row[0][0] == 'schedule_a'
            and row[0][1] == 'summary'
            and row[0][2] == 'lib/input.made.dart'
        ),
        None,
    )
    b_seed = next(
        (row for row in intervals if row[0][0] == 'schedule_b' and row[0][1] == 'seed'),
        None,
    )
    assert a_input_summary and b_seed, (
        f'missing expected DAG rollback intervals: {intervals}'
    )
    assert a_input_summary[2] < b_seed[2], (
        'DAG rollback probe did not complete independent schedule_a summary '
        f'before schedule_b seed failed: a_summary={a_input_summary} b_seed={b_seed}'
    )
print(f'{Path(history).name}: actions={len(intervals)} peak={peak} jobs={jobs} witnesses={len(witnesses)}')
