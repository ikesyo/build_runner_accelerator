"""Fixture and build helpers for process pool validation.

Run from the repository root; BASELINE must point at the baseline binary.
"""
import hashlib
import os
from pathlib import Path
import shutil
import subprocess as sp
import sys
import time
import resource
import random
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
        marker = 'new' if edit == 'broad' or (edit == 'one' and not i) or (edit == 'reverse' and i) else 'base'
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
    for option in ('RESOLVER_CAP', 'POOL_PROBE', 'METRICS', 'WALL_TRACE'):
        env.pop(prefix+option, None)
    env[prefix+'WORKER_AOT_PATH'] = str(worker)
    if lane == 'adaptive-v2':
        env[prefix+'POOL_PROBE'] = 'adaptive-v2'
    elif lane != 'default':
        # 'off' and 'main' (baseline binary) both run eager expansion.
        env[prefix+'POOL_PROBE'] = '0'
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
    log = proc.communicate(timeout=120)[0].decode()
    wall = time.perf_counter()-start
    used = cpu()-before
    if proc.returncode:
        raise RuntimeError(log[-3000:])
    if mode == 'memory':
        if rss == 0:
            # The sampler saw nothing (for example, the child exited before
            # the first poll). Report unavailable instead of failing a
            # successful build or recording a misleading zero.
            rss = pss = None
        else:
            assert rss >= pss > 0, (rss, pss)
            if 'No work to do' not in log:
                assert peak_live >= 2, 'missed the worker process'
    def metric(name):
        return sum(map(int, re.findall(name+r'=(\d+)', log)))
    return [round(wall*1000, 3), round(used*1000, 3), rss, pss,
            metric('worker_starts_total'), log.count('Dart resolver metrics:'),
            metric('worker_initialize_us')]


def recovery(lane='adaptive-v2'):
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


def stock(kind, n, lane='adaptive-v2'):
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


def watch(emit, variant='adaptive-v2', repeats=5):
    import tempfile
    setup('json')
    rng = random.Random(531)
    # Precompute target digests so an intermediate build cannot poison the
    # expected value for a stage.
    expected = {}
    for stage in ('base', 'one', 'broad'):
        for p in lib.glob('model_*'):
            p.unlink()
        clean()
        sources('json', 10, stage)
        build('main', 4, 'check')
        files = generated()
        assert len(files) == 10
        expected[stage] = hashlib.sha256(
            b''.join(p.read_bytes() for p in files)).hexdigest()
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
                            # A source edit can produce an intermediate build;
                            # when the target digest is known, wait for the
                            # outputs to represent this stage, not just for a
                            # completion count.
                            done = (b'Watching ' in data and
                                    data.count(b'Build completed (Rust frontend)') > idx)
                            if done and stage in expected:
                                try:
                                    files = generated()
                                    done = len(files) == 10 and hashlib.sha256(
                                        b''.join(p.read_bytes() for p in files)
                                    ).hexdigest() == expected[stage]
                                except OSError:
                                    done = False
                            if done:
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
    elif mode == 'stock':
        for kind in sys.argv[2:] or cases:
            stock(kind, 10)
    elif mode == 'recovery':
        recovery()
    else:
        raise ValueError(mode)
