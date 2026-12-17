"""Validation benchmark suite comparing eager (off) vs adaptive-v2
on the exact same release binary.

Writes v2_*.csv and v2_diagnostics.txt into POOL_VALIDATION_OUT
(default: docs/benchmarks/process-pool/local-v2).
"""
import csv
import hashlib
import os
import random
import resource
import shutil
import subprocess as sp
import sys
import tempfile
import time
from pathlib import Path

import process_pool as pool

ENV_DIR = Path(
    os.environ.get(
        'POOL_VALIDATION_OUT',
        str(pool.out / 'local-v2'),
    )
).resolve()
ENV_DIR.mkdir(parents=True, exist_ok=True)
STATS = Path('/sys/fs/cgroup/cpu.stat')
DEFAULT_JOBS = int(os.environ.get('POOL_VALIDATION_JOBS', '4'))
JOBS_SWEEP = tuple(
    int(x) for x in os.environ.get('POOL_VALIDATION_JOBS_SWEEP', '1,2,4,8').split(',') if x.strip()
)

LANES = ['off', 'adaptive-v2']


def digest(count):
    files = pool.generated()
    assert len(files) == count
    result = hashlib.sha256()
    for path in files:
        result.update(path.name.encode()+b'\0'+path.read_bytes())
    return result.hexdigest()


def reset(kind):
    pool.setup(kind)
    for path in pool.lib.glob('model_*'):
        path.unlink()
    pool.clean()


def prepare_skew():
    pool.cases['skew'] = 'arbitrary_builder'
    pool.setup('skew')
    src = pool.repo / 'fixtures/arbitrary_builder_app'
    pool.lib.mkdir(parents=True, exist_ok=True)
    for name in ('pubspec.yaml', 'pubspec.lock', 'build.yaml'):
        shutil.copy(src/name, pool.root/name)
    name = 'arbitrary_builder.dart'
    code = (src/'lib'/name).read_text().replace('final generated =', """
    var x = input.length;
    if (input == 'resolve') {
      final id = AssetId(buildStep.inputId.package, 'lib/arbitrary_builder.dart');
      if (await buildStep.resolver.isLibrary(id)) x++;
    }
    if (input == 'heavy') {
      for (var i = 0; i < 8000000; i++) {
        x = (x * 1664525 + 1013904223) & 0xffffffff;
      }
    }
    final generated =""").replace('length=${input.length}', 'length=$x')
    (pool.lib/name).write_text(code)
    sp.run([pool.dart, 'pub', 'get', '--offline'], cwd=pool.root, check=True)
    sp.run([pool.base, 'prewarm', '--root', pool.root, '--dart', pool.dart],
                check=True)
    assert pool.worker.exists()


LOADS = {
    'light-first': 'LHHHHHHHHHHHHHHH',
    'heavy-first': 'HLLLLLLLLLLLLLLL',
    'late-heavy': 'LLLLHHHHHHHHHHHH',
    'alternating': 'LHLHLHLHLHLHLHLH',
    'late-resolver': 'LLLLRRRRRRRRRRRR',
    'two-resolvers': 'RRHHHHHHHHHHHHHH',
    'resolver-first': 'RHHHHHHHHHHHHHHH',
    'uniform': 'HHHHHHHHHHHHHHHH',
}


def skew_sources(load):
    reset('skew')
    for i, kind in enumerate(load):
        path = pool.lib / f'model_{i:04}.txt'
        path.write_text(dict(L='light', H='heavy', R='resolve')[kind])


def check(lane='adaptive-v2'):
    pool.recovery(lane)
    for kind in ('json', 'light', 'cpu', 'freezed', 'riverpod'):
        pool.stock(kind, 10, lane)
    pool.cases['skew'] = 'arbitrary_builder'
    for case, load in LOADS.items():
        skew_sources(load)
        sp.run([pool.dart, 'run', 'build_runner', 'build'], cwd=pool.root, check=True)
        before = {p.name: p.read_bytes() for p in pool.generated()}
        assert len(before) == 2*len(load)
        pool.clean()
        pool.build(lane, 4, 'check')
        assert before == {p.name: p.read_bytes() for p in pool.generated()}
        print(case, 'identical', flush=True)



def counters():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    nr_throttled = throttled_usec = None
    if STATS.exists():
        stats = dict(
            line.split() for line in STATS.read_text().splitlines() if len(line.split()) == 2
        )
        nr_throttled = int(stats.get('nr_throttled', 0))
        throttled_usec = int(stats.get('throttled_usec', 0))
    return (
        usage.ru_nvcsw,
        usage.ru_nivcsw,
        usage.ru_minflt,
        usage.ru_majflt,
        nr_throttled,
        throttled_usec,
    )


def load1():
    try:
        return round(os.getloadavg()[0], 2)
    except OSError:
        return 0.0


def measure(writer, pair, lane, case, count, expected, state, jobs=4):
    before = counters()
    wall, cpu, *_ = pool.build(lane, jobs, 'normal')
    changes = [b - a if a is not None and b is not None else '' for a, b in zip(before, counters())]
    value = digest(count)
    assert expected.setdefault(state, value) == value, (case, state, lane)
    writer.writerow([pair, lane, case, state, wall, cpu, *changes, load1(), value])


def run_csv(name, fn):
    out_path = ENV_DIR / f'{name}.csv'
    with out_path.open('w', buffering=1) as f:
        writer = csv.writer(f, lineterminator='\n')
        writer.writerow(
            'pair,lane,case,state,wall_ms,cpu_ms,voluntary,involuntary,minor,major,throttles,throttled_us,load1,sha256'.split(',')
        )
        fn(writer)
    print(f'[done] {out_path}', flush=True)


def exp_incremental(writer, repeats=2000, seed=71008):
    rng = random.Random(seed)
    reset('json')
    pool.sources('json', 10, 'base')
    pool.build('off', DEFAULT_JOBS, 'prime')
    expected = {'base': digest(10)}
    for pair in range(repeats):
        for lane in rng.sample(['off', 'adaptive-v2'], 2):
            # Both lanes receive the same transition. Restore outside timing.
            initial, final = ('base', 'one') if pair % 2 == 0 else ('one', 'base')
            pool.sources('json', 10, initial)
            pool.build('off', DEFAULT_JOBS, 'prime')
            measure(writer, pair, lane, 'noop', 10, expected, initial, DEFAULT_JOBS)
            pool.sources('json', 10, final)
            measure(writer, pair, lane, 'one', 10, expected, final, DEFAULT_JOBS)


def exp_json10_clean(writer, repeats=60, seed=71001):
    reset('json')
    pool.sources('json', 10, 'base')
    pool.build('off', 4, 'prime')
    expected = {'base': digest(10)}
    rng = random.Random(seed)
    for pair in range(repeats):
        for lane in rng.sample(LANES, len(LANES)):
            store = pool.cache / 'byte_store/v3'
            if store.exists():
                shutil.rmtree(store)
            for case in ('cold', 'warm'):
                pool.clean()
                measure(writer, pair, lane, case, 10, expected, 'base', jobs=DEFAULT_JOBS)
        if (pair + 1) % 20 == 0:
            print(f'v2_json10_clean: {pair + 1}/{repeats}', flush=True)


def exp_jobs_sweep(writer, repeats=15, seed=71002):
    rng = random.Random(seed)
    for jobs in JOBS_SWEEP:
        reset('json')
        pool.sources('json', 10, 'base')
        pool.build('off', jobs, 'prime')
        expected = {'base': digest(10)}
        for pair in range(repeats):
            for lane in rng.sample(LANES, len(LANES)):
                store = pool.cache / 'byte_store/v3'
                if store.exists():
                    shutil.rmtree(store)
                for kind in ('cold', 'warm'):
                    pool.clean()
                    measure(writer, pair, lane, f'j{jobs}-{kind}', 10, expected, 'base', jobs=jobs)
        print(f'v2_jobs_sweep: jobs={jobs} done', flush=True)


def exp_scale(writer, seed=71003):
    rng = random.Random(seed)
    # 16, 17, 64: cold, warm, broad (30 pairs each)
    for count in (16, 17, 64):
        reset('json')
        pool.sources('json', count, 'base')
        pool.build('off', 4, 'prime')
        expected = {'base': digest(count)}
        for pair in range(30):
            for lane in rng.sample(LANES, len(LANES)):
                store = pool.cache / 'byte_store/v3'
                if store.exists():
                    shutil.rmtree(store)
                pool.sources('json', count, 'base')
                pool.clean()
                measure(writer, pair, lane, f'{count}-cold', count, expected, 'base', jobs=DEFAULT_JOBS)
                pool.clean()
                measure(writer, pair, lane, f'{count}-warm', count, expected, 'base', jobs=DEFAULT_JOBS)
                pool.sources('json', count, 'broad')
                measure(writer, pair, lane, f'{count}-broad', count, expected, 'broad', jobs=DEFAULT_JOBS)
                pool.sources('json', count, 'base')
        print(f'v2_scale: {count} done', flush=True)
    # 500, 1000: warm (15 pairs each)
    for count in (500, 1000):
        reset('json')
        pool.sources('json', count, 'base')
        pool.build('off', 4, 'prime')
        expected = {'base': digest(count)}
        for pair in range(15):
            for lane in rng.sample(LANES, len(LANES)):
                pool.clean()
                measure(writer, pair, lane, f'{count}-warm', count, expected, 'base', jobs=DEFAULT_JOBS)
        print(f'v2_scale: {count} done', flush=True)


def exp_other_builders(writer, repeats=15, seed=71004):
    rng = random.Random(seed)
    for kind in ('light', 'cpu', 'freezed', 'riverpod'):
        output_count = 20 if kind in ('light', 'cpu') else 10
        reset(kind)
        pool.sources(kind, 10, 'base')
        pool.build('off', 4, 'prime')
        expected = {'base': digest(output_count)}
        for pair in range(repeats):
            for lane in rng.sample(LANES, len(LANES)):
                store = pool.cache / 'byte_store/v3'
                if store.exists():
                    shutil.rmtree(store)
                for phase in ('cold', 'warm'):
                    pool.clean()
                    measure(writer, pair, lane, f'{kind}-{phase}', output_count, expected, 'base', jobs=DEFAULT_JOBS)
        print(f'v2_other_builders: {kind} done', flush=True)


def exp_skew(writer, repeats=30, seed=71005, loads=LOADS):
    rng = random.Random(seed)
    pool.cases['skew'] = 'arbitrary_builder'
    for name, load in loads.items():
        skew_sources(load)
        pool.build('off', 4, 'prime')
        expected = {'base': digest(2 * len(load))}
        for pair in range(repeats):
            for lane in rng.sample(LANES, len(LANES)):
                pool.clean()
                measure(writer, pair, lane, name, 2 * len(load), expected, 'base', jobs=DEFAULT_JOBS)
        print(f'v2_skew: {name} done', flush=True)


def watch_cycle(lane, jobs, expected, edits):
    pool.sources('json', 10, 'base')
    pool.clean()
    env = pool.configure(lane)
    rows = []
    with tempfile.TemporaryFile() as log:
        start = time.perf_counter()
        proc = sp.Popen(
            [
                pool.candidate,
                'watch',
                '--root',
                pool.root,
                '--dart',
                pool.dart,
                '--jobs',
                str(jobs),
                '--interval-ms',
                '50',
            ],
            env=env,
            stdout=log,
            stderr=sp.STDOUT,
        )
        try:
            stages = [('base', 'base')] + list(edits)
            for idx, (tag, mode) in enumerate(stages):
                if idx:
                    start = time.perf_counter()
                    pool.sources('json', 10, mode)
                while True:
                    data = os.pread(log.fileno(), 2_000_000, 0)
                    # A source edit can produce an intermediate build; wait
                    # until the outputs represent the target state, not just
                    # for an assumed completion count.
                    done = (
                        b'Watching ' in data
                        and data.count(b'Build completed (Rust frontend)') > idx
                    )
                    if done and mode in expected:
                        try:
                            done = digest(10) == expected[mode]
                        except (OSError, AssertionError):
                            # Outputs can be transiently missing mid-build.
                            done = False
                    if done:
                        break
                    if proc.poll() is not None or time.perf_counter() - start > 30:
                        raise RuntimeError(data[-1500:])
                    time.sleep(0.002)
                wall = round((time.perf_counter() - start) * 1000, 3)
                val = digest(10)
                assert expected.setdefault(mode, val) == val
                rows.append((tag, mode, wall, val))
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except sp.TimeoutExpired:
                proc.kill()
                proc.wait()
    return rows


def expected_digests(modes):
    expected = {}
    for mode in modes:
        pool.sources('json', 10, mode)
        pool.clean()
        pool.build('off', 4, 'prime')
        expected[mode] = digest(10)
    return expected


def exp_watch_short(writer, repeats=30, seed=71006):
    reset('json')
    expected = expected_digests(['base', 'one', 'reverse'])
    rng = random.Random(seed)
    for pair in range(repeats):
        for lane in rng.sample(LANES, len(LANES)):
            rows = watch_cycle(lane, DEFAULT_JOBS, expected, [('one', 'one'), ('broad', 'reverse')])
            for case, state, wall, val in rows:
                writer.writerow([pair, lane, case, state, wall, 0.0, 0, 0, 0, 0, 0, 0, load1(), val])
        if (pair + 1) % 10 == 0:
            print(f'v2_watch_short: {pair + 1}/{repeats}', flush=True)


def exp_watch_long(writer, sessions=15, seed=71007):
    reset('json')
    expected = expected_digests(['base', 'one', 'broad', 'reverse'])
    rng = random.Random(seed)
    edits = []
    for step in range(20):
        if step % 5 == 4:
            edits.append((f'edit-{step:02d}-broad', 'broad' if (step // 5) % 2 == 0 else 'base'))
        else:
            modes = ('reverse', 'broad') if (step // 5) % 2 else ('one', 'base')
            edits.append((f'edit-{step:02d}-one', modes[(step % 5) % 2]))
    for sess in range(sessions):
        for lane in rng.sample(LANES, len(LANES)):
            rows = watch_cycle(lane, DEFAULT_JOBS, expected, edits)
            for case, state, wall, val in rows:
                cls = 'initial' if case == 'base' else ('edit-broad' if 'broad' in case else 'edit-inc')
                writer.writerow([sess, lane, cls, state, wall, 0.0, 0, 0, 0, 0, 0, 0, load1(), val])
        print(f'v2_watch_long: session {sess + 1}/{sessions}', flush=True)


def run_diagnostics():
    out_path = ENV_DIR / 'v2_diagnostics.txt'
    lines = []
    for kind, count, jobs in [
        ('json', 10, 4),
        ('json', 16, 4),
        ('json', 64, 4),
        ('json', 64, 8),
        ('json', 500, 4),
        ('light', 10, 4),
        ('cpu', 10, 4),
        ('freezed', 10, 4),
        ('riverpod', 10, 4),
    ]:
        reset(kind)
        pool.sources(kind, count, 'base')
        pool.build('off', jobs, 'prime')
        for lane in LANES:
            pool.clean()
            memory = 'rss=n/a pss=n/a'
            if Path('/proc/self/smaps_rollup').exists():
                _, _, rss, pss, *_ = pool.build(lane, jobs, 'memory')
                if rss is not None:
                    memory = f'rss={rss/1024:5.1f}MiB pss={pss/1024:5.1f}MiB'
            pool.clean()
            wall, cpu, _, _, starts, resolvers, _ = pool.build(lane, jobs, 'metrics')
            # Also grab IPC frame counts from METRICS=1
            pool.clean()
            env = pool.configure(lane)
            env[pool.prefix + 'METRICS'] = '1'
            proc = sp.run(
                [pool.candidate, 'build', '--root', pool.root, '--dart', pool.dart, '--jobs', str(jobs)],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            combined = proc.stdout + '\n' + proc.stderr
            mlines = [l.strip() for l in combined.splitlines() if 'workers_active=' in l]
            m = mlines[-1] if mlines else ''
            extra = {
                tok.split('=')[0]: tok.split('=')[1]
                for tok in m.split()
                if '=' in tok and tok.split('=')[0] in (
                    'worker_initialize_us', 'build_result_frames', 'ipc_frames_sent', 'resolver_resets_total'
                )
            }
            lines.append(
                f'{kind}-{count}-j{jobs} {lane:11s}: wall={wall:6.2f}ms cpu={cpu:6.2f}ms '
                f'{memory} starts={starts} resolvers={resolvers} '
                f'resets={extra.get("resolver_resets_total", "?")} '
                f'init_us={extra.get("worker_initialize_us", "?")} '
                f'frames={extra.get("build_result_frames", "?")}/{extra.get("ipc_frames_sent", "?")}'
            )
    out_path.write_text('\n'.join(lines) + '\n')
    print('\n'.join(lines), flush=True)


def main():
    wanted = set(sys.argv[1:]) if len(sys.argv) > 1 else {
        'json10', 'incremental', 'jobs', 'scale', 'other', 'skew', 'watch_short', 'watch_long', 'diag'
    }
    if 'prepare-skew' in wanted:
        prepare_skew()
    if 'check' in wanted:
        check()
    if 'prefix_screen' in wanted:
        prefix = {'two-resolvers': LOADS['two-resolvers']}
        run_csv('screen', lambda writer: exp_skew(writer, 5, loads=prefix))
    if 'diag' in wanted:
        run_diagnostics()
    if 'json10' in wanted:
        run_csv('v2_json10_clean', exp_json10_clean)
    if 'incremental' in wanted:
        run_csv('v2_incremental', exp_incremental)
    if 'jobs' in wanted:
        run_csv('v2_jobs_sweep', exp_jobs_sweep)
    if 'scale' in wanted:
        run_csv('v2_scale', exp_scale)
    if 'other' in wanted:
        run_csv('v2_other_builders', exp_other_builders)
    if 'skew' in wanted:
        run_csv('v2_skew', exp_skew)
    if 'watch_short' in wanted:
        run_csv('v2_watch_short', exp_watch_short)
    if 'watch_long' in wanted:
        run_csv('v2_watch_long', exp_watch_long)


if __name__ == '__main__':
    main()
