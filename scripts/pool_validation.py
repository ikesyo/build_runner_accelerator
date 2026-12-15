"""Linux follow-up. Uses the prepared process_pool.py packages."""
import csv
import hashlib
import os
import random
import resource
import shutil
import subprocess as sp
import sys
from pathlib import Path

import process_pool as pool

OUT = pool.out / 'validation'
STATS = Path('/sys/fs/cgroup/cpu.stat')


def counters():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    stats = dict(line.split() for line in STATS.read_text().splitlines())
    return (usage.ru_nvcsw, usage.ru_nivcsw, usage.ru_minflt, usage.ru_majflt,
            int(stats['nr_throttled']), int(stats['throttled_usec']))


def digest(count):
    files = pool.generated()
    assert len(files) == count
    result = hashlib.sha256()
    for path in files:
        result.update(path.name.encode()+b'\0'+path.read_bytes())
    return result.hexdigest()


def measure(writer, pair, label, case, count, expected, state):
    lane = label.rstrip('2')
    before = counters()
    wall, cpu, *_ = pool.build(lane, 4, 'normal')
    changes = [b-a for a, b in zip(before, counters())]
    value = digest(count)
    assert expected.setdefault(state, value) == value
    writer.writerow([pair, label, case, state, wall, cpu, *changes, value])


def reset(kind):
    pool.setup(kind)
    for path in pool.lib.glob('model_*'):
        path.unlink()
    pool.clean()


def json_cases(writer, incremental, adaptive=False, precision=False):
    reset('json')
    pool.sources('json', 10, 'base')
    pool.build('main', 4, 'prime')
    expected = {'base': digest(10)}
    rng = random.Random(53024 if precision else 53021)
    lanes = ['main', 'adaptive'] if adaptive else ['main', 'off', 'all']
    if incremental and not adaptive:
        lanes += [name+'2' for name in lanes]
    repeats = 500 if adaptive else 240
    if precision:
        repeats = 2000
    for pair in range(repeats if incremental else 60):
        for index, label in enumerate(rng.sample(lanes, len(lanes))):
            if incremental:
                previous, target = ('one', 'base') if index % 2 else ('base', 'one')
                measure(writer, pair, label, 'noop', 10, expected, previous)
                pool.sources('json', 10, target)
                measure(writer, pair, label, 'one', 10, expected, target)
                assert expected['base'] != expected['one']
            else:
                store = pool.cache / 'byte_store/v3'
                if store.exists():
                    shutil.rmtree(store)
                for case in ('cold', 'warm'):
                    pool.clean()
                    measure(writer, pair, label, case, 10, expected, 'base')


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
    'resolver-first': 'RHHHHHHHHHHHHHHH',
    'uniform': 'HHHHHHHHHHHHHHHH',
}


def skew_sources(load):
    reset('skew')
    for i, kind in enumerate(load):
        path = pool.lib / f'model_{i:04}.txt'
        path.write_text(dict(L='light', H='heavy', R='resolve')[kind])


def skew(writer, repeats, lanes, precision=False):
    pool.cases['skew'] = 'arbitrary_builder'
    rng = random.Random(53024 if precision else 53022)
    for case, load in LOADS.items():
        if precision and case not in ('alternating', 'resolver-first'):
            continue
        skew_sources(load)
        pool.build('main', 4, 'prime')
        expected = {load: digest(2*len(load))}
        for pair in range(repeats):
            for lane in rng.sample(lanes, len(lanes)):
                pool.clean()
                measure(writer, pair, lane, case, 2*len(load), expected, load)
        print(case, flush=True)


def scale(writer):
    rng = random.Random(53025)
    for count in (64, 500, 1000):
        reset('json')
        expected = {}
        pool.sources('json', count, 'base')
        pool.build('main', 4, 'prime')
        for pair in range(30):
            for lane in rng.sample(['main', 'adaptive'], 2):
                pool.sources('json', count, 'base')
                store = pool.cache / 'byte_store/v3'
                if store.exists():
                    shutil.rmtree(store)
                for stage in ('cold', 'warm', 'broad'):
                    if stage == 'broad':
                        pool.sources('json', count, stage)
                    else:
                        pool.clean()
                    measure(writer, pair, lane, f'{count}-{stage}', count,
                            expected, stage)
            print(count, pair, flush=True)


def diagnostics():
    pool.cases['skew'] = 'arbitrary_builder'
    with (OUT/'diagnostics.txt').open('w') as f:
        print('workload lane mode starts resolvers init_us RSS_KiB PSS_KiB', file=f)
        for case, load in [('json', '')]+list(LOADS.items()):
            if load:
                skew_sources(load)
            else:
                reset('json')
                pool.sources('json', 10, 'base')
            for lane in ('main', 'all', 'adaptive'):
                for mode in ('metrics', 'memory'):
                    for _ in range(3):
                        pool.clean()
                        _, _, rss, pss, *metrics = pool.build(lane, 4, mode)
                        print(case, lane, mode, *metrics, rss, pss, file=f)


def check():
    pool.recovery('adaptive')
    for kind in ('json', 'light', 'cpu', 'freezed', 'riverpod'):
        pool.stock(kind, 10, 'adaptive')
    pool.cases['skew'] = 'arbitrary_builder'
    for case, load in LOADS.items():
        skew_sources(load)
        sp.run([pool.dart, 'run', 'build_runner', 'build'], cwd=pool.root, check=True)
        before = {p.name: p.read_bytes() for p in pool.generated()}
        assert len(before) == 2*len(load)
        pool.clean()
        pool.build('adaptive', 4, 'check')
        assert before == {p.name: p.read_bytes() for p in pool.generated()}
        print(case, 'identical', flush=True)


def watch(writer):
    def record(pair, lane, stage, wall, digest):
        writer.writerow([pair, lane, stage, stage, wall, *(['']*7), digest])
    pool.watch(record, 'adaptive', 30)


def run(name, experiment):
    with (OUT / (name+'.csv')).open('w', buffering=1) as f:
        writer = csv.writer(f, lineterminator='\n')
        writer.writerow('pair,lane,case,state,wall_ms,cpu_ms,voluntary,involuntary,minor,major,throttles,throttled_us,sha256'.split(','))
        experiment(writer)


if __name__ == '__main__':
    release = pool.candidate
    first = Path(os.environ.get('FIRST_PROBE_BIN', release)).resolve()
    for mode in sys.argv[1:]:
        pool.candidate = first if mode in ('clean', 'incremental', 'screen') else release
        if mode in ('incremental', 'clean'):
            run(mode, lambda writer: json_cases(writer, mode == 'incremental'))
        elif mode in ('adaptive-clean', 'adaptive-incremental'):
            run(mode, lambda writer: json_cases(writer, mode.endswith('incremental'), True))
        elif mode == 'adaptive-skew':
            run(mode, lambda writer: skew(writer, 30, ['main', 'all', 'adaptive']))
        elif mode == 'diagnostics':
            diagnostics()
        elif mode == 'watch':
            run(mode, watch)
        elif mode == 'check':
            check()
        elif mode == 'tails':
            run(mode, lambda writer: json_cases(writer, True, True, True))
        elif mode == 'patterns':
            run(mode, lambda writer: skew(writer, 100, ['main', 'adaptive'], True))
        elif mode == 'scale':
            run(mode, scale)
        elif mode == 'prepare-skew':
            prepare_skew()
        elif mode == 'screen':
            run(mode, lambda writer: skew(writer, 5, ['main', 'all']))
        else:
            raise ValueError(mode)
