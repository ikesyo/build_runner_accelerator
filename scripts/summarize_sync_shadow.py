#!/usr/bin/env python3
"""Replay one reference build recorded with BUILD_RUNNER_ACCELERATOR_SYNC_SHADOW=1.
BUILD_RUNNER_ACCELERATOR_WALL_TRACE=1 is only needed as a fallback when reset
events do not carry elapsed_us.

The first baseline-dependent operation wins even when the diff was irrelevant.
Trigger classifications are an upper bound because they are recorded before
trigger evaluation. This estimates an upper bound on pull frequency. It does
not establish a lower bound on avoidable receipts. Each actual receipt can be
credited only once. A catch-up is priced at the last actual receipt's cost,
regardless of diff size. Homogeneous batches are attributed to their builder
instance. Mixed batches are attributed as a group so their receipt and catch-up
counts stay additive.
"""
import argparse
from collections import defaultdict
import json
import sys


def metrics():
    return dict(batches=0, avoidable_batches=0, avoided_receipts=0,
                avoided_us=0, catch_ups=0, catch_up_us=0, net_us=0)


def summarize(lines):
    events = defaultdict(list)
    costs = defaultdict(list)
    for line in lines:
        for prefix in ('BRA_SYNC_SHADOW ', 'BRA_RESET_TRACE '):
            if prefix not in line:
                continue
            event = json.loads(line.split(prefix, 1)[1])
            pid = event['pid']
            if prefix == 'BRA_SYNC_SHADOW ':
                events[pid].append(event)
            elif event.get('deferred'):
                stages = event['elapsed_us']
                # Preparation is a separate stopwatch. Subsequent marks are
                # cumulative on the receipt stopwatch ending at receipt_end.
                costs[pid].append(stages['receipt_end'] + stages.get('delta_prepare_us', 0))
            break

    groups = defaultdict(metrics)
    priced = True
    for pid in sorted(events.keys() | costs.keys()):
        worker = events[pid]
        unpriced = sum(
            e['event'] == 'reset' and e.get('elapsed_us') is None
            for e in worker
        )
        if unpriced and unpriced != len(costs[pid]):
            print(f'warning: pid {pid} has {unpriced} unpriced shadow resets and '
                  f'{len(costs[pid])} deferred traces; reporting counts only', file=sys.stderr)
            priced = False
        prices = iter(costs[pid])
        cursor = latest = last_cost = pending_count = pending_cost = 0
        credit_row = None
        epoch = None
        for event in worker:
            if event['event'] == 'reset':
                if epoch != event['epoch']:
                    epoch = event['epoch']
                    cursor = latest = pending_count = pending_cost = 0
                    credit_row = None
                if event['base'] != latest:
                    raise ValueError(f'pid {pid}: missing reset before {event}')
                latest = event['target']
                last_cost = (
                    event['elapsed_us']
                    if event.get('elapsed_us') is not None
                    else next(prices, 0)
                )
                pending_count += 1
                pending_cost += last_cost
                continue
            target = event['received_target']
            if target == 0:
                cursor = latest = pending_count = pending_cost = 0
                credit_row = None
            if target != latest:
                raise ValueError(f'pid {pid}: batch target {target} differs from latest {latest}')
            actions = event['actions']
            instances = frozenset((a['builder'], a['instance']) for a in actions)
            row = groups[instances]
            row['batches'] += 1
            if all(a['first_sync_op'] is None for a in actions):
                row['avoidable_batches'] += 1
                row['avoided_receipts'] += pending_count
                row['avoided_us'] += pending_cost
                if pending_count:
                    credit_row = instances
            elif cursor < target:
                if pending_count:
                    row['avoided_receipts'] += pending_count - 1
                    row['avoided_us'] += pending_cost
                elif credit_row is not None:
                    # The pull replaces the latest receipt that an earlier
                    # operation-free batch at this target already credited
                    # as avoided, so that credit must be given back.
                    groups[credit_row]['avoided_receipts'] -= 1
                row['catch_ups'] += 1
                row['catch_up_us'] += last_cost
                cursor = target
                credit_row = None
            pending_count = pending_cost = 0

    total = metrics()
    rows = []
    for instances, row in groups.items():
        row['net_us'] = row['avoided_us'] - row['catch_up_us']
        for key, value in row.items():
            total[key] += value
        rows.append(dict(instances=sorted(instances), **row))
    if not priced:
        for row in [total, *rows]:
            for field in ('net_us', 'catch_up_us', 'avoided_us'):
                row[field] = None
    return dict(totals=total, by_builder_instance=rows, threshold_us=5_000_000)


def self_test():
    scenarios = [
        # An unchanged target must not credit the same receipt twice.
        ([(1, None), (1, None)], (2, 1, 10, 0, 10)),
        ([(1, 'resolver'), (2, 'glob')], (0, 0, 30, 2, 0)),
        ([(1, None), (2, 'resolver')], (1, 1, 30, 1, 10)),
        # Two consecutive resets before one sync batch avoid 1 of 2 receipts.
        ([(2, 'resolver')], (0, 1, 30, 1, 10)),
        # A later catch-up at the same target takes back one earlier credit.
        ([(1, None), (1, 'resolver')], (1, 0, 10, 1, 0)),
        ([(1, None), (2, None), (2, 'dep_drain')], (2, 1, 30, 1, 10)),
    ]
    checked = 0
    for self_priced in (False, True):
        for batches, expected in scenarios:
            lines = []
            previous = 0
            for target, op in batches:
                while previous < target:
                    step = previous + 1
                    reset = dict(
                        event='reset', pid=42, base=previous, target=step, epoch=1)
                    if self_priced:
                        reset['elapsed_us'] = 10 * step
                    else:
                        lines.append('BRA_RESET_TRACE ' + json.dumps(dict(
                            pid=42, deferred=True,
                            elapsed_us=dict(delta_prepare_us=2, receipt_end=10 * step - 2))))
                    lines.append('BRA_SYNC_SHADOW ' + json.dumps(reset))
                    previous = step
                lines.append('BRA_SYNC_SHADOW ' + json.dumps(dict(
                    event='batch', pid=42, received_target=target,
                    actions=[dict(builder='sample', instance='a', first_sync_op=op)])))
            total = summarize(lines)['totals']
            got = tuple(total[k] for k in ('avoidable_batches', 'avoided_receipts',
                                           'avoided_us', 'catch_ups', 'net_us'))
            assert got == expected, (self_priced, batches, total)
            checked += 1
    print(f'{checked} replay scenarios passed')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('log', nargs='?')
    parser.add_argument('--self-test', action='store_true')
    args = parser.parse_args()
    if args.self_test:
        self_test()
        return
    if not args.log:
        parser.error('provide a build stderr log')
    with open(args.log, encoding='utf-8') as log:
        result = summarize(log)
    if not result['totals']['batches']:
        parser.error('no shadow batch events found')
    for row in [dict(instances='total', **result['totals']), *result['by_builder_instance']]:
        print('  '.join(f'{k}={v}' for k, v in row.items()))
    print('Reopen at >= 5 net worker-seconds per reference build after catch-up costs.')
    print(json.dumps(result, sort_keys=True))


if __name__ == '__main__':
    main()
