"""Linux AOT process pool experiment. Run from repository root."""
import hashlib
import os
from pathlib import Path
import random
import shutil
import subprocess as sp
import sys
import time
import csv
import resource
import re

repo = Path.cwd()
dart = shutil.which('dart')
prefix = 'BUILD_RUNNER_ACCELERATOR_'
base = Path(os.environ['BASELINE']).resolve()
candidate = repo / 'rust/target/release/build_runner_accelerator'
out = repo / 'docs/benchmarks/process-pool'
out.mkdir(parents=True, exist_ok=True)
cache = repo / '.dart_tool/process-pool-cache'
os.environ[prefix+'CACHE'] = str(cache)
cases = dict(json='json_serializable_10', light='arbitrary_builder',
             cpu='arbitrary_builder', freezed='freezed', riverpod='riverpod')


def setup(kind):
    global root, state, lib, worker
    if kind not in cases:
        raise ValueError(kind)
    root = repo / '.dart_tool' / ('process-pool-'+kind)
    lib = root / 'lib'
    state = root / '.dart_tool/build_runner_accelerator'
    worker = state / 'aot-sdk/bin/dynamic_worker'


def prepare(kind):
    setup(kind)
    src = repo / 'fixtures' / (cases[kind]+'_app')
    lib.mkdir(parents=True, exist_ok=True)
    for name in ('pubspec.yaml', 'pubspec.lock', 'build.yaml'):
        if (src/name).exists():
            shutil.copy(src/name, root/name)
    if kind in ('cpu', 'light'):
        name = 'arbitrary_builder.dart'
        code = (src/'lib'/name).read_text()
        if kind == 'cpu':
            code = code.replace('final generated =', '''
    var x = input.length;
    for (var i = 0; i < 8000000; i++) {
      x = (x * 1664525 + 1013904223) & 0xffffffff;
    }
    final generated =''').replace('length=${input.length}', 'length=$x')
        (lib/name).write_text(code)
    sp.run([dart, 'pub', 'get', '--offline'], cwd=root, check=True)
    sp.run([base, 'prewarm', '--root', root, '--dart', dart], check=True)
    assert worker.exists()


def sources(kind, n, edit):
    src = repo / 'fixtures' / (cases[kind]+'_app') / 'lib'
    for i in range(n):
        marker = 'new' if edit == 'broad' or (edit == 'one' and not i) else 'base'
        if kind == 'json':
            body = (src/'model_01.dart').read_text().replace('01', f'{i:04}')
            body = body.replace('final String value;', f"@JsonKey(name: '{marker}') final String value;")
        elif kind == 'freezed':
            body = (src/'model.dart').read_text().replace('model.', f'model_{i:04}.')
            body = body.replace('User', f'User{i}').replace('displayName', marker+'Value')
        elif kind == 'riverpod':
            body = (src/'secondary.dart').read_text().replace('secondary.', f'model_{i:04}.')
            body = body.replace('greeting', f'{marker}{i}')
        else:
            body = marker
        path = lib / (f'model_{i:04}.' + ('txt' if kind in ('cpu', 'light') else 'dart'))
        if not path.exists() or path.read_text() != body:
            path.write_text(body)


def generated():
    return sorted(p for p in lib.glob('model_*') if p.name.count('.') > 1)


def clean():
    for p in generated():
        p.unlink()
    (state/'graph-v3.bin').unlink(missing_ok=True)
    if (state/'cache').exists():
        shutil.rmtree(state/'cache')


def configure(lane):
    env = os.environ.copy()
    for option in ('RESOLVER_CAP', 'POOL_LAZY', 'POOL_GRAIN', 'POOL_PROBE',
                   'METRICS', 'WALL_TRACE'):
        env.pop(prefix+option, None)
    env[prefix+'WORKER_AOT_PATH'] = str(worker)
    if lane == 'adaptive':
        env[prefix+'POOL_PROBE'] = 'adaptive'
    if lane == 'all':
        env[prefix+'POOL_PROBE'] = 'all'
    if lane == 'probe':
        env[prefix+'POOL_PROBE'] = '1'
    if 'cap' in lane:
        env[prefix+'RESOLVER_CAP'] = '1'
    if 'lazy' in lane:
        env[prefix+'POOL_LAZY'] = '1'
    if 'g' in lane:
        env[prefix+'POOL_GRAIN'] = lane.split('g')[1]
    return env


def cpu():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def tree_memory(pid, existing):
    """Sum a Linux tree even on kernels without /proc/.../task/.../children."""
    children = {}
    for name in set(os.listdir('/proc')) - existing:
        if not name.isdecimal():
            continue
        try:
            # Command names can contain both spaces and closing parentheses.
            fields = (Path('/proc')/name/'stat').read_text().rsplit(')', 1)[1].split()
            children.setdefault(int(fields[1]), []).append(int(name))
        except (FileNotFoundError, ProcessLookupError):
            continue
    pending = [pid]
    rss = pss = live = 0
    while pending:
        current = pending.pop()
        pending.extend(children.get(current, []))
        try:
            lines = (Path('/proc')/str(current)/'smaps_rollup').read_text().splitlines()
        except (FileNotFoundError, ProcessLookupError):
            continue
        for line in lines:
            if line.startswith('Rss:'):
                rss += int(line.split()[1])
                live += 1
            elif line.startswith('Pss:'):
                pss += int(line.split()[1])
    return rss, pss, live


def build(lane, jobs, mode):
    env = configure(lane)
    if mode == 'metrics':
        env[prefix+'METRICS'] = '1'
    cmd = [base if lane == 'main' else candidate, 'build', '--root', root,
           '--dart', dart, '--jobs', str(jobs)]
    rss = pss = peak_live = 0
    if mode == 'memory':
        existing = set(os.listdir('/proc'))
    before = cpu()
    start = time.perf_counter()
    proc = sp.Popen(cmd, stdout=sp.PIPE, stderr=sp.STDOUT, env=env)
    if mode == 'memory':
        while proc.poll() is None:
            current_rss, current_pss, live = tree_memory(proc.pid, existing)
            peak_live = max(peak_live, live)
            rss = max(rss, current_rss)
            pss = max(pss, current_pss)
            time.sleep(.002)
        assert rss >= pss > 0, (rss, pss)
    log = proc.communicate(timeout=120)[0].decode()
    wall = time.perf_counter()-start
    used = cpu()-before
    if mode == 'memory' and 'No work to do' not in log and not proc.returncode:
        assert peak_live >= 2, 'missed the worker process'
    if proc.returncode:
        raise RuntimeError(log[-3000:])
    def metric(name):
        return sum(map(int, re.findall(name+r'=(\d+)', log)))
    return [round(wall*1000, 3), round(used*1000, 3), rss, pss,
            metric('worker_starts_total'), log.count('Dart resolver metrics:'),
            metric('worker_initialize_us')]


def run(kind, n, jobs, lanes, repeats, mode):
    setup(kind)
    for p in lib.glob('model_*'):
        p.unlink()
    sources(kind, n, 'base')
    clean()
    build('main', jobs, 'warmup')
    expected = {}
    rng = random.Random(5300+n+jobs)
    for pair in range(repeats):
        for lane in rng.sample(lanes, len(lanes)):
            for stage in ('cold', 'warm', 'noop', 'one', 'broad'):
                if stage == 'cold':
                    store = cache/'byte_store/v3'
                    if store.exists():
                        shutil.rmtree(store)
                    sources(kind, n, 'base')
                if stage in ('cold', 'warm'):
                    clean()
                if stage in ('one', 'broad'):
                    sources(kind, n, stage)
                result = build(lane, jobs, mode)
                files = generated()
                assert len(files) >= n, (kind, n, len(files))
                digest = hashlib.sha256()
                for p in files:
                    digest.update(p.name.encode()+b'\0'+p.read_bytes())
                value = digest.hexdigest()
                assert expected.setdefault(stage, value) == value
                writer.writerow([kind, n, jobs, pair, lane, stage, *result, value])
                stream.flush()
        print(kind, n, jobs, pair, flush=True)


def recovery(lane='all'):
    """A later action fails after the probe. Verify the previous commit survives."""
    setup('json')
    clean()
    for path in lib.glob('model_*'):
        path.unlink()
    sources('json', 10, 'base')
    build(lane, 4, 'check')
    graph = state/'graph-v3.bin'
    def committed():
        return graph.read_bytes(), {p.name: p.read_bytes() for p in generated()}
    previous = committed()
    sources('json', 10, 'broad')
    broken = lib/'model_0009.dart'
    broken.write_text(broken.read_text().replace('String value;', 'UnknownType value;'))
    try:
        build(lane, 4, 'check')
    except RuntimeError as error:
        assert 'model_0009' in str(error) or 'UnknownType' in str(error), error
    else:
        raise AssertionError('expected failure')
    assert committed() == previous
    sources('json', 10, 'broad')
    build(lane, 4, 'check')
    recovered = committed()[1]
    assert recovered != previous[1]
    clean()
    build('main', 4, 'check')
    assert recovered == committed()[1]
    print('probe failure, rollback and recovery passed')


def stock(kind, n, lane='all'):
    setup(kind)
    clean()
    for p in lib.glob('model_*'):
        p.unlink()
    sources(kind, n, 'base')
    for stage in ('base', 'one', 'broad'):
        sources(kind, n, stage)
        sp.run([dart, 'run', 'build_runner', 'build'], cwd=root, check=True)
        expected = {p.name: p.read_bytes() for p in generated()}
        assert len(expected) >= n
        clean()
        build(lane, 4, 'check')
        assert expected == {p.name: p.read_bytes() for p in generated()}, (kind, stage)
        print(kind, stage, len(expected), 'identical', flush=True)


def watch(emit, variant='all', repeats=5):
    import tempfile
    setup('json')
    rng = random.Random(531)
    expected = {}
    for pair in range(repeats):
        for lane in rng.sample(['main', variant], 2):
            for p in lib.glob('model_*'):
                p.unlink()
            clean()
            sources('json', 10, 'base')
            build('main', 4, 'warmup')
            clean()
            with tempfile.TemporaryFile() as log:
                start = time.perf_counter()
                proc = sp.Popen([base if lane == 'main' else candidate, 'watch',
                                 '--root', root, '--dart', dart, '--jobs', '4',
                                 '--interval-ms', '50'], stdout=log, stderr=sp.STDOUT,
                                env=configure(lane))
                try:
                    for idx, stage in enumerate(('base', 'one', 'broad')):
                        if idx:
                            start = time.perf_counter()
                            sources('json', 10, stage)
                        while True:
                            data = os.pread(log.fileno(), 1000000, 0)
                            if (b'Watching ' in data and
                                    data.count(b'Build completed (Rust frontend)') > idx):
                                break
                            if proc.poll() is not None or time.perf_counter()-start > 20:
                                raise RuntimeError(data[-1500:])
                            time.sleep(.002)
                        elapsed = (time.perf_counter()-start)*1000
                        files = generated()
                        assert len(files) == 10
                        digest = hashlib.sha256(b''.join(p.read_bytes() for p in files)).hexdigest()
                        assert expected.setdefault(stage, digest) == digest
                        emit(pair, lane, stage, round(elapsed, 3), digest)
                finally:
                    proc.terminate()
                    proc.wait(timeout=10)


if __name__ == '__main__':
    mode = sys.argv[1]
    if mode == 'prepare':
        for kind in sys.argv[2:] or cases:
            prepare(kind)
        sys.exit()
    if mode == 'stock':
        for kind in sys.argv[2:] or cases:
            stock(kind, 10)
        sys.exit()
    if mode == 'recovery':
        recovery()
        sys.exit()
    if not re.fullmatch('[a-z0-9_-]+', mode) or mode == 'summary':
        raise ValueError(mode)
    with (out/(mode+'.csv')).open('w') as stream:
        writer = csv.writer(stream, lineterminator='\n')
        writer.writerow('kind,n,jobs,pair,lane,stage,wall_ms,cpu_ms,rss_kib,pss_kib,starts,resolvers,init_us,sha256'.split(','))
        variants = ['main', 'cap', 'lazy', 'g4', 'g8', 'g16', 'g32',
                    'lazy-g16', 'cap-lazy-g16']
        if mode == 'watch':
            def record(pair, lane, stage, wall, digest):
                writer.writerow(['json', 10, 4, pair, lane, stage, wall, *(['']*6), digest])
                stream.flush()
            watch(record)
        elif mode == 'screen':
            for n in (10, 1, 5, 16, 20, 32, 50, 64, 100):
                run('json', n, 4, variants, 3, mode)
        elif mode in ('metrics', 'memory'):
            run('json', 10, 4, variants+['probe', 'all'], 3, mode)
            run('cpu', 10, 4, ['main', 'g16', 'probe', 'all'], 3, mode)
        elif mode == 'scale':
            for n in (500, 1000):
                run('json', n, 4, ['main', 'cap', 'lazy', 'g16', 'lazy-g16'], 3, mode)
        elif mode == 'other':
            for kind in ('light', 'cpu', 'freezed', 'riverpod'):
                run(kind, 10, 4, ['main', 'lazy', 'g16', 'lazy-g16', 'probe'], 3, mode)
        elif mode == 'final':
            run('json', 10, 4, ['main', 'g16', 'probe'], 32, mode)
            run('cpu', 10, 4, ['main', 'probe'], 30, mode)
        elif mode == 'boundary':
            for n in (5, 16, 17, 32, 100):
                run('json', n, 4, ['main', 'probe'], 3, mode)
        elif mode == 'confirm':
            run('json', 10, 4, ['main', 'all'], 32, mode)
            for kind in ('cpu', 'light', 'freezed', 'riverpod'):
                run(kind, 10, 4, ['main', 'all'], 5, mode)
        elif mode == 'validation':
            run('cpu', 10, 4, ['main', 'all'], 30, mode)
            for jobs in (1, 2, 4, 8):
                run('json', 10, jobs, ['main', 'all'], 3, mode)
            for n in (1, 5, 16, 17, 20, 32, 50, 64, 100, 500, 1000):
                run('json', n, 4, ['main', 'all'], 3, mode)
        elif mode == 'jobs':
            for jobs in (1, 2, 4, 8):
                run('json', 10, jobs, ['main', 'lazy-g16'], 3, mode)
        else:
            run(sys.argv[2], int(sys.argv[3]), int(sys.argv[4]),
                sys.argv[5].split(','), int(sys.argv[6]), mode)
