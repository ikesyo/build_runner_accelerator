#!/usr/bin/env python3
"""Generate a synthetic benchmark project that mirrors a large Pub workspace.

Reproduced characteristics (defaults matched to the structural statistics
of the reference workspace):
  - about 80 workspace members (about 58 packages using builders) and
    about 8,000 Dart files
  - a huge hub package with about 3,100 lib and 2,600 test files
  - an import graph with power-law in-degree (mean out-degree 4.7 for lib,
    5.8 for test)
  - builder mix: a custom builder that redefines freezed (adding
    runs_before), a json_serializable wrapper with build_to: cache and
    applies_builders, riverpod_generator (limited by generate_for),
    freezed, json_serializable, source_gen:combining_builder, mockito,
    build_test's test_bootstrap, and a custom expansion builder that uses
    the resolver (3 packages)
  - a large non-build_runner package mimicking protoc output (some files
    are even named *.g.dart)
  - one freezed model imported by about 113 files, as the incremental
    build target

--mock-shared-parts:
  on  : as in the reference workspace, the dependency closure of the mock
        tests includes libraries with a .g.dart shared part assembled by
        combining_builder.
  off : the hub tests, and every library reachable from them, have no
        .g.dart part (only freezed's .freezed.dart), so the two-stage
        API cutoff can apply. For verifying that configuration.

All names are generated mechanically; no name or code from the reference
project is included.
"""
import argparse
import json
import math
import os
import random
import shutil
import sys

VERSIONS = {
    'build': '4.0.11',
    'build_runner': '2.16.1',
    'build_test': '3.5.20',
    'freezed': '4.0.1',
    'freezed_annotation': '3.1.0',
    'glob': '2.1.3',
    'json_annotation': '4.12.0',
    'json_serializable': '6.14.1',
    'mockito': '5.7.0',
    'riverpod': '3.5.0',
    'riverpod_annotation': '4.0.8',
    'riverpod_generator': '4.0.10',
    'source_gen': '4.2.4',
    'test': '1.33.0',
}
SDK = '^3.12.2'
OVERRIDES = {'source_helper': '1.3.13'}

# Satellite package profiles (file counts only, taken from each package of the reference workspace).
# (lib, test, freezed_files, freezed_kind, json_files, json_kind, riverpod_files, mock_tests, mockspecs)
# freezed_kind: 'std' (freezed as-is) / 'custom' (redefined custom freezed) / ''
# json_kind: 'std' (json_serializable) / 'custom' (wrapper) / ''
SATELLITES = [
    (131, 117, 0, '', 5, 'custom', 32, 32, 48),
    (120, 105, 0, '', 0, '', 29, 28, 29),
    (71, 44, 1, 'std', 0, '', 12, 1, 1),
    (70, 22, 0, '', 1, 'std', 0, 1, 11),
    (38, 40, 0, '', 0, '', 0, 0, 0),
    (65, 9, 0, '', 0, '', 0, 0, 0),
    (47, 21, 0, '', 0, '', 0, 1, 1),
    (45, 22, 0, '', 1, 'std', 0, 1, 7),
    (41, 23, 0, '', 0, '', 0, 1, 11),
    (57, 1, 0, '', 47, 'std', 0, 1, 1),
    (48, 9, 0, '', 1, 'std', 0, 0, 0),
    (41, 11, 0, '', 22, 'std', 0, 1, 4),
    (24, 24, 0, '', 0, '', 0, 0, 0),
    (33, 11, 0, '', 0, '', 1, 0, 0),
    (28, 14, 0, '', 1, 'custom', 0, 0, 0),
    (22, 20, 0, '', 2, 'custom', 0, 1, 11),
    (20, 18, 0, '', 6, 'std', 0, 0, 0),
    (20, 16, 0, '', 0, '', 0, 1, 1),
    (28, 8, 0, '', 2, 'std', 0, 0, 0),
    (22, 13, 0, '', 0, '', 5, 5, 5),
    (17, 17, 0, '', 0, '', 0, 0, 0),
    (18, 13, 0, '', 10, 'custom', 0, 0, 0),
    (16, 14, 13, 'std', 0, '', 0, 0, 0),
    (16, 13, 0, '', 0, '', 0, 0, 0),
    (23, 4, 0, '', 11, 'std', 0, 1, 1),
    (14, 10, 0, '', 2, 'custom', 0, 4, 8),
    (17, 6, 0, '', 2, 'std', 0, 1, 1),
    (9, 14, 0, '', 0, '', 0, 0, 0),
    (10, 10, 0, '', 0, '', 0, 0, 0),
    (14, 4, 0, '', 0, '', 0, 0, 0),
    (11, 7, 4, 'custom', 3, 'custom', 0, 0, 0),
    (11, 6, 0, '', 0, '', 0, 1, 2),
    (13, 4, 0, '', 0, '', 0, 0, 0),
    (14, 2, 0, '', 0, '', 0, 0, 0),
    (9, 6, 0, '', 7, 'std', 0, 1, 1),
    (10, 5, 0, '', 0, '', 0, 0, 0),
    (9, 5, 0, '', 0, '', 0, 1, 3),
    (9, 4, 0, '', 0, '', 0, 0, 0),
    (7, 6, 0, '', 1, 'std', 0, 0, 0),
    (3, 9, 0, '', 0, '', 0, 0, 0),
    (6, 6, 0, '', 0, '', 0, 0, 0),
    (6, 4, 0, '', 0, '', 0, 0, 0),
] + [(7, 2, 0, '', 0, '', 0, 0, 0)] * 5 + [
    (5, 4, 0, '', 1, 'std', 0, 1, 1),
] + [(6, 2, 0, '', 0, '', 0, 0, 0)] * 3 + [
    (4, 4, 0, '', 0, '', 0, 0, 0),
    (6, 2, 0, '', 0, '', 0, 1, 1),
    (5, 3, 0, '', 0, '', 0, 1, 3),
    (7, 1, 0, '', 2, 'std', 0, 0, 0),
    (6, 2, 0, '', 0, '', 0, 0, 0),
    (4, 3, 0, '', 0, '', 0, 0, 0),
    (5, 2, 0, '', 0, '', 0, 0, 0),
    (5, 2, 1, 'std', 1, 'std', 0, 0, 0),
    (5, 2, 0, '', 0, '', 0, 2, 2),
    (4, 2, 0, '', 0, '', 0, 1, 2),
    (4, 2, 0, '', 0, '', 0, 0, 0),
    (3, 2, 0, '', 0, '', 0, 0, 0),
    (4, 1, 0, '', 0, '', 0, 1, 1),
    (4, 1, 0, '', 0, '', 0, 0, 0),
    (3, 2, 0, '', 1, 'std', 0, 0, 0),
    (3, 1, 0, '', 0, '', 0, 0, 0),
    (2, 1, 0, '', 0, '', 0, 1, 1),
    (2, 1, 0, '', 0, '', 0, 0, 0),
    (2, 1, 0, '', 0, '', 0, 0, 0),
]
# Number of satellite packages with test_bootstrap (build_test) enabled
BUILD_TEST_PACKAGES = 29

HUB = dict(lib=3101, test=2607, dirs=22, freezed_files=113, freezed_classes=170,
           freezed_json=100, json_plain=229, riverpod=74, interfaces=420,
           mock_tests=318, mockspecs=1306, lib_kb=4.6, test_kb=9.7,
           lib_outdeg=4.7, test_outdeg=5.8, target_fanin=113)
PROTO = dict(files=1050, g_named=0.18, kb=22.0, hub_imports_per_lib=0.75,
             hub_imports_per_test=0.55)


class Rng(random.Random):
    def outdeg(self, mean, cap=40):
        # Geometric distribution (mean `mean`)
        p = 1.0 / (mean + 1.0)
        k = int(math.log(1.0 - self.random()) / math.log(1.0 - p))
        return min(k, cap)


def scaled(n, s, lo=0):
    return max(lo, int(round(n * s)))


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    if path.endswith('.dart') and '/tools/' not in path:
        # Imports that reference no type still matter for the dependency graph, so keep them
        text = '// ignore_for_file: unused_import\n' + text
    with open(path, 'w') as f:
        f.write(text)


def pubspec(name, deps=(), dev=(), path_deps=(), extra=''):
    lines = [f'name: {name}', 'publish_to: none', 'environment:', f'  sdk: {SDK}',
             'resolution: workspace', '']
    if deps or path_deps:
        lines.append('dependencies:')
        for d in sorted(set(deps)):
            lines.append(f'  {d}: {VERSIONS[d]}')
        for d in sorted(set(path_deps)):
            lines.append(f'  {d}: any')
        lines.append('')
    if dev:
        lines.append('dev_dependencies:')
        for d in sorted(set(dev)):
            lines.append(f'  {d}: {VERSIONS[d]}')
        lines.append('')
    return '\n'.join(lines) + extra


# ---------------------------------------------------------------- snippets

FIELD_TYPES = ['String', 'int', 'double', 'bool', 'DateTime', 'List<String>', 'Map<String, int>']


def filler(rng, name, kb):
    """Filler methods that bring the analyzed volume close to the reference mean file size."""
    out = []
    size = 0
    i = 0
    target = int(kb * 1024)
    while size < target:
        body = []
        body.append(f'  int {name}Calc{i}(int x, List<int> ys) {{')
        body.append(f'    var acc = x * {rng.randint(2, 97)};')
        body.append('    for (final y in ys) {')
        body.append(f'      if (y % {rng.randint(2, 9)} == 0) {{')
        body.append(f'        acc += y ~/ {rng.randint(1, 7)};')
        body.append('      } else {')
        body.append(f"        acc -= y.toString().length + {rng.randint(0, 50)};")
        body.append('      }')
        body.append('    }')
        body.append(f"    final label = 'v$acc-{name}-{i}';")
        body.append('    return label.length + acc;')
        body.append('  }')
        s = '\n'.join(body) + '\n'
        out.append(s)
        size += len(s)
        i += 1
    return ''.join(out)


class Unit:
    """One Dart library."""

    __slots__ = ('pkg', 'rel', 'kind', 'type', 'types', 'parted', 'json', 'imports',
                 'proto_imports', 'ext_imports', 'idx', 'riverpod', 'mockspecs', 'is_test',
                 'fz_kind', 'reach')

    def __init__(self, pkg, rel, kind, type_name, is_test=False):
        self.pkg = pkg
        self.rel = rel
        self.kind = kind          # freezed / json / riverpod / iface / plain / test / mocktest
        self.type = type_name
        self.types = [type_name]
        self.parted = False       # whether it has a .g.dart part
        self.json = False
        self.imports = []         # Unit
        self.proto_imports = []
        self.ext_imports = []     # Units of other packages
        self.riverpod = False
        self.mockspecs = []
        self.is_test = is_test
        self.fz_kind = ''

    @property
    def uri(self):
        assert self.rel.startswith('lib/')
        return f'package:{self.pkg}/{self.rel[4:]}'

    def import_from(self, other):
        if other.pkg == self.pkg and not self.is_test:
            return os.path.relpath(other.rel, os.path.dirname(self.rel)).replace(os.sep, '/')
        return other.uri

    @property
    def stem(self):
        return os.path.basename(self.rel)[:-5]


def render(u, rng, kb):
    imps = []
    for o in u.imports + u.ext_imports:
        imps.append(f"import '{u.import_from(o)}';")
    for p in u.proto_imports:
        imps.append(f"import '{p.uri}';")
    deps = [o for o in u.imports + u.ext_imports]
    head = []
    parts = []
    body = []
    t = u.type
    if u.kind == 'freezed':
        head.append("import 'package:freezed_annotation/freezed_annotation.dart';")
        parts.append(f"part '{u.stem}.freezed.dart';")
        if u.json:
            parts.append(f"part '{u.stem}.g.dart';")
        for ci, cn in enumerate(u.types):
            fields = []
            fields.append('    required String id')
            for fi in range(rng.randint(2, 7)):
                ft = rng.choice(FIELD_TYPES)
                fields.append(f'    {ft}? f{fi}')
            fields.append(f'    @Default({rng.randint(0, 9)}) int version')
            body.append('@freezed')
            body.append(f'abstract class {cn} with _${cn} {{')
            body.append(f'  const {cn}._();')
            body.append(f'  const factory {cn}({{')
            body.append(',\n'.join(fields) + ',')
            body.append(f'  }}) = _{cn};')
            if u.json:
                body.append(f'  factory {cn}.fromJson(Map<String, dynamic> json) => _${cn}FromJson(json);')
            body.append(f"  String get label{ci} => '$id-$version';")
            body.append('}')
            body.append('')
    elif u.kind == 'json':
        head.append("import 'package:json_annotation/json_annotation.dart';")
        parts.append(f"part '{u.stem}.g.dart';")
        fields = [(f'f{i}', rng.choice(FIELD_TYPES)) for i in range(rng.randint(3, 9))]
        body.append('@JsonSerializable()')
        body.append(f'class {t} {{')
        body.append(f'  {t}({{required this.id, ' + ', '.join(f'this.{n}' for n, _ in fields) + '});')
        body.append(f'  factory {t}.fromJson(Map<String, dynamic> json) => _${t}FromJson(json);')
        body.append('  final String id;')
        for n, ft in fields:
            body.append(f'  final {ft}? {n};')
        body.append(f'  Map<String, dynamic> toJson() => _${t}ToJson(this);')
        body.append('}')
        body.append('')
    elif u.kind == 'iface':
        body.append(f'abstract class {t} {{')
        for mi in range(rng.randint(2, 6)):
            if deps and rng.random() < 0.7:
                d = rng.choice(deps).type
                if rng.random() < 0.5:
                    body.append(f'  Future<{d}?> find{mi}(String id);')
                else:
                    body.append(f'  Future<void> save{mi}({d} value);')
            else:
                body.append(f'  int count{mi}(String key);')
        body.append('}')
        body.append('')
    else:  # plain / riverpod
        if u.kind == 'riverpod':
            head.append("import 'package:riverpod_annotation/riverpod_annotation.dart';")
            parts.append(f"part '{u.stem}.g.dart';")
        flds = deps[:6]
        body.append(f'class {t} {{')
        if flds:
            body.append(f'  {t}({{' + ', '.join(f'this.d{i}' for i in range(len(flds))) + '});')
            for i, d in enumerate(flds):
                body.append(f'  final {d.type}? d{i};')
        else:
            body.append(f'  {t}();')
        body.append(filler(rng, 'm', kb))
        body.append('}')
        body.append('')
        if u.kind == 'riverpod':
            low = t[0].lower() + t[1:]
            watched = [d for d in deps if d.riverpod]
            body.append('@riverpod')
            if watched:
                w = watched[0].type
                wl = w[0].lower() + w[1:]
                body.append(f'{t} {low}(Ref ref) {{')
                body.append(f'  ref.watch({wl}Provider);')
                body.append(f'  return {t}();')
                body.append('}')
            else:
                body.append(f'{t} {low}(Ref ref) => {t}();')
            body.append('')
    if u.kind in ('freezed', 'json', 'iface'):
        # Reference imported types from extension methods outside the generated set
        if deps:
            body.append(f'extension {t}Links on {t} {{')
            for i, d in enumerate(deps[:6]):
                body.append(f'  {d.type}? link{i}() => null;')
            body.append('}')
            body.append('')
        body.append(f'class {t}Helper {{')
        body.append(filler(rng, 'h', kb * 0.6))
        body.append('}')
    lines = ['// Synthesized source', ''] + head + sorted(set(imps)) + ['']
    if parts:
        lines += parts + ['']
    lines += body
    return '\n'.join(lines) + '\n'


def render_test(u, rng, kb):
    imps = ["import 'package:test/test.dart';"]
    if u.kind == 'mocktest':
        imps.append("import 'package:mockito/annotations.dart';")
    for o in u.imports + u.ext_imports:
        imps.append(f"import '{o.uri}';")
    for p in u.proto_imports:
        imps.append(f"import '{p.uri}';")
    lines = ['// Synthesized source', ''] + sorted(set(imps))
    if u.kind == 'mocktest':
        lines.append(f"import '{u.stem}.mocks.dart';")
        lines.append('')
        lines.append('@GenerateNiceMocks([' + ', '.join(f'MockSpec<{m.type}>()' for m in u.mockspecs) + '])')
    lines.append('')
    lines.append('void main() {')
    for i, o in enumerate((u.imports + u.ext_imports)[:8]):
        lines.append(f"  test('ref {i}', () {{")
        lines.append(f'    expect({o.type}, isNotNull);')
        lines.append('  });')
    for i, m in enumerate(u.mockspecs):
        lines.append(f"  test('mock {i}', () {{")
        lines.append(f'    final m = Mock{m.type}();')
        lines.append('    expect(m, isNotNull);')
        lines.append('  });')
    n = 0
    while len('\n'.join(lines)) < kb * 1024 and n < 400:
        lines.append(f"  test('case {n}', () {{")
        lines.append(f'    final xs = List<int>.generate({rng.randint(3, 40)}, (i) => i * {rng.randint(1, 9)});')
        lines.append(f'    expect(xs.fold<int>(0, (a, b) => a + b) >= 0, isTrue);')
        lines.append('  });')
        n += 1
    lines.append('}')
    return '\n'.join(lines) + '\n'


def render_proto(p, rng, kb):
    lines = ['// Synthetic benchmark: a non-build_runner file mimicking protoc output', '']
    for o in p.imports:
        lines.append(f"import '{os.path.relpath(o.rel, os.path.dirname(p.rel))}';")
    lines.append('')
    size = 0
    ci = 0
    target = int(kb * 1024)
    while size < target or ci == 0:
        cn = p.type if ci == 0 else f'{p.type}N{ci}'
        nf = rng.randint(4, 14)
        cl = [f'class {cn} {{', f'  {cn}();']
        for fi in range(nf):
            ft = rng.choice(['String', 'int', 'double', 'bool', 'List<int>'])
            cl.append(f'  {ft}? _f{fi};')
            cl.append(f'  {ft}? get f{fi} => _f{fi};')
            cl.append(f'  set f{fi}({ft}? v) => _f{fi} = v;')
            cl.append(f'  bool hasF{fi}() => _f{fi} != null;')
            cl.append(f'  void clearF{fi}() => _f{fi} = null;')
        if p.imports and ci == 0:
            for i, o in enumerate(p.imports):
                cl.append(f'  {o.type}? ref{i};')
        cl.append(f'  {cn} clone() => {cn}()' + ''.join(f'..f{fi} = f{fi}' for fi in range(nf)) + ';')
        cl.append('  Map<String, Object?> toMap() => {' + ', '.join(f"'f{fi}': _f{fi}" for fi in range(nf)) + '};')
        cl.append('}')
        cl.append('')
        s = '\n'.join(cl)
        lines.append(s)
        size += len(s)
        ci += 1
    return '\n'.join(lines) + '\n'


# ---------------------------------------------------------------- graph

def pick_weighted(rng, cands, weights, k):
    if not cands or k <= 0:
        return []
    k = min(k, len(cands))
    picked = rng.choices(range(len(cands)), weights=weights, k=k * 3)
    seen = []
    for i in picked:
        if i not in seen:
            seen.append(i)
            if len(seen) == k:
                break
    return [cands[i] for i in seen]


def build_hub(args, rng, s, proto):
    H = HUB
    n_lib = scaled(H['lib'], s, 30)
    n_test = scaled(H['test'], s, 20)
    n_fz = scaled(H['freezed_files'], s, 3)
    n_fzc = max(n_fz, scaled(H['freezed_classes'], s, 3))
    n_fzj = min(n_fz - 1, scaled(H['freezed_json'], s, 1))
    n_json = scaled(H['json_plain'], s, 2)
    n_rp = scaled(H['riverpod'], s, 2)
    n_if = scaled(H['interfaces'], s, 5)
    n_mock = scaled(H['mock_tests'], s, 3)
    n_spec = max(n_mock, scaled(H['mockspecs'], s, 3))
    dirs = H['dirs']
    name = 'app_hub'
    # Kind assignment (position = topological order: models early, use-case-like plain late)
    kinds = ['plain'] * n_lib
    pos = list(range(n_lib))

    def place(kind, n, lo, hi):
        cands = [i for i in pos[int(lo * n_lib):int(hi * n_lib)] if kinds[i] == 'plain']
        for i in rng.sample(cands, min(n, len(cands))):
            kinds[i] = kind
    place('freezed', n_fz, 0.0, 0.45)
    place('json', n_json, 0.05, 0.6)
    place('iface', n_if, 0.1, 0.8)
    place('riverpod', n_rp, 0.5, 1.0)
    # riverpod goes only in directories included by generate_for
    rp_dirs = list(range(0, 6))
    units = []
    fz_idx = [i for i in range(n_lib) if kinds[i] == 'freezed']
    fz_json = set(rng.sample(fz_idx, n_fzj))
    extra_classes = n_fzc - n_fz
    for i in range(n_lib):
        k = kinds[i]
        d = rng.choice(rp_dirs) if k == 'riverpod' else rng.randrange(dirs)
        if k in ('freezed', 'json') and d >= dirs - 3:
            d = rng.randrange(dirs - 3)   # avoid the directories excluded from json/freezed generate_for
        u = Unit(name, f'lib/src/d{d:02d}/h{i:04d}.dart', k, f'H{i:04d}')
        u.idx = i
        if k == 'freezed':
            u.json = i in fz_json
            u.parted = u.json
            if extra_classes > 0 and rng.random() < 0.5:
                add = min(extra_classes, rng.randint(1, 2))
                u.types += [f'H{i:04d}V{j}' for j in range(add)]
                extra_classes -= add
        elif k == 'json':
            u.json = True
            u.parted = True
        elif k == 'riverpod':
            u.riverpod = True
            u.parted = True
        units.append(u)
    off = args.mock_shared_parts == 'off'
    # Incremental target: with off, a freezed model without a .g.dart part
    # Import graph (preferential attachment)
    indeg = [0] * n_lib
    alpha = args.pa_alpha
    plain_ok = [not u.parted for u in units]
    for i in range(1, n_lib):
        u = units[i]
        k = rng.outdeg(H['lib_outdeg'])
        lo = max(0, i - args.window) if args.window else 0
        cands = list(range(lo, i))
        if off and not u.parted:
            cands = [j for j in cands if plain_ok[j]]
        w = [(indeg[j] + 1) ** alpha for j in cands]
        for j in pick_weighted(rng, cands, w, k):
            u.imports.append(units[j])
            indeg[j] += 1
    # proto import
    pw = [1.0 / (r + 1) ** 0.6 for r in range(len(proto))]
    for u in units:
        k = int(rng.expovariate(1.0 / PROTO['hub_imports_per_lib'])) if proto else 0
        u.proto_imports = pick_weighted(rng, proto, pw, k)
    # test
    tests = []
    lib_w = [(indeg[j] + 1) ** alpha for j in range(n_lib)]
    allowed = [j for j in range(n_lib) if (not off) or plain_ok[j]]
    allowed_w = [lib_w[j] for j in allowed]
    ifaces = [j for j in allowed if units[j].kind == 'iface']
    if_w = [lib_w[j] for j in ifaces]
    mock_ix = set(rng.sample(range(n_test), min(n_mock, n_test)))
    specs_left = n_spec
    for t in range(n_test):
        d = rng.randrange(dirs)
        is_mock = t in mock_ix
        u = Unit(name, f'test/src/d{d:02d}/h{t:04d}_test.dart', 'mocktest' if is_mock else 'test',
                 f'HT{t:04d}', is_test=True)
        k = max(1, rng.outdeg(H['test_outdeg']))
        u.imports = [units[j] for j in pick_weighted(rng, allowed, allowed_w, k)]
        if is_mock and ifaces:
            remaining_tests = max(1, len([x for x in mock_ix if x >= t]))
            m = max(1, min(12, round(specs_left / remaining_tests + rng.uniform(-1.5, 1.5))))
            specs_left -= m
            u.mockspecs = [units[j] for j in pick_weighted(rng, ifaces, if_w, m)]
            for ms in u.mockspecs:
                if ms not in u.imports:
                    u.imports.append(ms)
        if is_mock and not u.mockspecs:
            # No eligible mock target: emit a plain test instead of an
            # empty @GenerateNiceMocks (see build_satellite).
            u.kind = 'test'
        if proto:
            kp = int(rng.expovariate(1.0 / PROTO['hub_imports_per_test']))
            u.proto_imports = pick_weighted(rng, proto, pw, kp)
        tests.append(u)
    target = pick_target(units, tests, off, args.target_reach * args._all_tests)
    return name, units, tests, target


def pick_target(units, tests, off, want):
    """Pick the incremental target: the freezed model whose reached-test count is closest to `want`.
    With off, pick from freezed models without a .g.dart part or plain classes without a part."""
    rev = {}
    for x in units + tests:
        for y in x.imports:
            rev.setdefault(id(y), []).append(x)
    if off:
        # a freezed model without a .g.dart part, or a plain class without a part
        cands = [u for u in units if (u.kind == 'freezed' and not u.json) or not u.parted]
    else:
        # a freezed model with a .g.dart part (combining_builder shared part), or a JsonSerializable class
        cands = [u for u in units if u.json and u.kind in ('freezed', 'json')]
    best = None
    for c in cands:
        seen = {id(c)}
        st = [c]
        n = 0
        while st:
            x = st.pop()
            for y in rev.get(id(x), ()):
                if id(y) not in seen:
                    seen.add(id(y))
                    st.append(y)
                    n += y.is_test
        score = abs(n - want)
        if best is None or score < best[0]:
            best = (score, c, n)
    best[1].reach = best[2]
    return best[1]


def build_satellite(idx, prof, rng, s, proto, lower, with_build_test, off=False):
    lib, test, fz, fzk, js, jsk, rp, mt, ms = prof
    name = f'pkg_{idx:03d}'
    n_lib = scaled(lib, s, 1)
    n_test = scaled(test, s, 0)
    fz = min(scaled(fz, s, 1 if fz else 0), n_lib)
    js = min(scaled(js, s, 1 if js else 0), n_lib)
    rp = min(scaled(rp, s, 1 if rp else 0), n_lib)
    mt = min(scaled(mt, s, 1 if mt else 0), n_test)
    ms = max(mt, scaled(ms, s, 1 if ms else 0))
    kinds = ['plain'] * n_lib
    free = list(range(n_lib))
    rng.shuffle(free)

    def take(n, kind):
        nonlocal free
        for i in free[:n]:
            kinds[i] = kind
        free = free[n:]
    take(fz, 'freezed')
    take(min(js, len(free)), 'json')
    take(min(rp, len(free)), 'riverpod')
    n_if = max(1 if mt else 0, n_lib // 6)
    take(min(n_if, len(free)), 'iface')
    units = []
    for i in range(n_lib):
        k = kinds[i]
        u = Unit(name, f'lib/src/s{i:04d}.dart', k, f'P{idx:03d}T{i:04d}')
        u.idx = i
        if k == 'freezed':
            u.fz_kind = fzk
            u.json = False
        elif k == 'json':
            u.json = True
            u.parted = True
        elif k == 'riverpod':
            u.riverpod = True
            u.parted = True
        units.append(u)
    indeg = [0] * n_lib
    for i in range(1, n_lib):
        k = rng.outdeg(3.5)
        cands = list(range(i))
        if off and not units[i].parted:
            cands = [j for j in cands if not units[j].parted]
        w = [(indeg[j] + 1) for j in cands]
        for j in pick_weighted(rng, cands, w, k):
            units[i].imports.append(units[j])
            indeg[j] += 1
    lower_units = [u for p in lower for u in p[1] if u.kind in ('plain', 'iface', 'freezed', 'json')]
    for u in units:
        cand = lower_units
        if off and not u.parted:
            cand = [x for x in lower_units if not x.parted]
        if cand and rng.random() < 0.35:
            u.ext_imports = rng.sample(cand, min(len(cand), rng.randint(1, 2)))
        if proto and rng.random() < 0.4:
            u.proto_imports = rng.sample(proto[:200], 1)
    tests = []
    ifaces = ([u for u in units if u.kind == 'iface'] or [u for u in units if u.kind == 'plain'][:1]
              or ([u for u in units if not u.parted][:1] if off else units[:1]))
    mock_ix = set(rng.sample(range(n_test), mt)) if n_test else set()
    left = ms
    for t in range(n_test):
        is_mock = t in mock_ix
        u = Unit(name, f'test/s{t:04d}_test.dart', 'mocktest' if is_mock else 'test', f'P{idx:03d}X{t:04d}',
                 is_test=True)
        pool = [x for x in units if not (off and x.parted)] or ([] if off else units[:1])
        u.imports = rng.sample(pool, min(len(pool), rng.randint(1, 4)))
        if is_mock:
            rem = max(1, len([x for x in mock_ix if x >= t]))
            m = max(1, min(12, round(left / rem)))
            left -= m
            u.mockspecs = rng.sample(ifaces, min(len(ifaces), m))
            for x in u.mockspecs:
                if x not in u.imports:
                    u.imports.append(x)
            if not u.mockspecs:
                # No eligible mock target (possible with
                # --mock-shared-parts off in a fully parted package):
                # an empty @GenerateNiceMocks would import a .mocks.dart
                # that mockito never writes, so emit a plain test.
                u.kind = 'test'
        tests.append(u)
    deps_needed = {'freezed': fz > 0, 'json': js > 0, 'riverpod': rp > 0, 'mock': mt > 0}
    meta = dict(name=name, fzk=fzk if fz else '', jsk=jsk if js else '', rp=rp > 0, mock=mt > 0,
                build_test=with_build_test and n_test > 0, lower=[p[0] for p in lower], uses=deps_needed)
    return name, units, tests, meta


def build_proto(rng, s, kb):
    n = scaled(PROTO['files'], s, 10)
    units = []
    for i in range(n):
        g = rng.random() < PROTO['g_named']
        rel = f'lib/src/gen/m{i:04d}.g.dart' if g else f'lib/src/gen/m{i:04d}.pb.dart'
        u = Unit('api_proto', rel, 'proto', f'Pb{i:04d}')
        u.idx = i
        if i > 0:
            k = rng.outdeg(1.6, cap=8)
            u.imports = rng.sample(units[max(0, i - 300):i], min(k, i, 300))
        units.append(u)
    return units


# ---------------------------------------------------------------- output

BUILDER_PKGS = {
    'custom_freezed': dict(
        pubspec=pubspec('custom_freezed', deps=['freezed']),
        build_yaml='''builders:
  # freezed's build.yaml has no json wrapper in runs_before, so the builder is redefined
  custom_freezed:
    import: "package:freezed/builder.dart"
    builder_factories: ["freezed"]
    build_extensions: {".dart": [".freezed.dart"]}
    auto_apply: dependents
    build_to: source
    runs_before: ["json_serializable|json_serializable", "custom_json|custom_json"]
''',
        files={}),
    'custom_json': dict(
        pubspec=pubspec('custom_json', deps=['build', 'json_annotation', 'json_serializable', 'source_gen']),
        build_yaml='''targets:
  $default:
    builders:
      json_serializable:
        generate_for:
          - none
      custom_json:
        generate_for:
          - none
      source_gen:combining_builder: {}

builders:
  custom_json:
    import: "package:custom_json/builder.dart"
    builder_factories: ["customJson"]
    build_extensions: {".dart": ["custom_json.g.part"]}
    auto_apply: dependents
    build_to: cache
    applies_builders: ["source_gen|combining_builder"]
''',
        files={'lib/builder.dart': '''import 'package:build/build.dart';
import 'package:json_annotation/json_annotation.dart';
import 'package:json_serializable/json_serializable.dart';
import 'package:source_gen/source_gen.dart';

/// A wrapper that wraps the json_serializable generator under a different part ID.
Builder customJson(BuilderOptions options) => SharedPartBuilder(
  [JsonSerializableGenerator.withDefaultHelpers(const [], config: JsonSerializable.fromJson(options.config))],
  'custom_json',
);
'''}),
    'json_expander': dict(
        pubspec=pubspec('json_expander', deps=['build', 'glob']),
        build_yaml='''builders:
  expand:
    import: "package:json_expander/builder.dart"
    builder_factories: ["expand"]
    build_extensions: {".dart": [".jsons.dart"]}
    build_to: source
    auto_apply: none
''',
        files={'lib/builder.dart': '''import 'dart:convert';

import 'package:build/build.dart';
import 'package:glob/glob.dart';

/// Expands the JSON files under lib/spec/ into Dart constants (also uses the resolver).
Builder expand(BuilderOptions options) => _Expand();

class _Expand implements Builder {
  @override
  final buildExtensions = const {
    '.dart': ['.jsons.dart'],
  };

  @override
  Future<void> build(BuildStep step) async {
    await step.inputLibrary;
    final out = StringBuffer('// GENERATED CODE - DO NOT MODIFY BY HAND\\n\\n');
    final ids = await step.findAssets(Glob('lib/spec/**.json')).toList()..sort();
    for (final id in ids) {
      final decoded = jsonDecode(await step.readAsString(id));
      final name = id.pathSegments.last.replaceAll(RegExp('[^A-Za-z0-9]'), '_');
      out.writeln('const String spec_$name = ${jsonEncode(jsonEncode(decoded))};');
    }
    await step.writeAsString(step.inputId.changeExtension('.jsons.dart'), out.toString());
  }
}
'''}),
}


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('out', help='output directory')
    ap.add_argument('--scale', type=float, default=1.0, help='file count multiplier (default 1.0 = reference size)')
    ap.add_argument('--mock-shared-parts', choices=['on', 'off'], default='on')
    ap.add_argument('--accelerator', default='', help="build_runner_accelerator spec (e.g. '^0.20.0' / 'path:/path/to/checkout'); empty adds nothing")
    ap.add_argument('--seed', type=int, default=1)
    ap.add_argument('--pa-alpha', type=float, default=1.0, help='strength of preferential attachment for import targets')
    ap.add_argument('--window', type=int, default=0, help='limit import targets to the previous N files (0 = no limit)')
    ap.add_argument('--proto-kb', type=float, default=PROTO['kb'])
    ap.add_argument('--target-reach', type=float, default=0.47,
                    help='fraction of tests (of all packages) reached by the incremental edit (reference: about 0.47)')
    ap.add_argument('--force', action='store_true', help='delete the output directory first if it exists')
    args = ap.parse_args()
    out = os.path.abspath(args.out)
    if os.path.exists(out):
        if not args.force:
            sys.exit(f'{out} already exists (use --force to recreate)')
        shutil.rmtree(out)
    rng = Rng(args.seed)
    s = args.scale
    members = []

    # builder packages
    for name, spec in BUILDER_PKGS.items():
        base = os.path.join(out, 'tools', name)
        write(os.path.join(base, 'pubspec.yaml'), spec['pubspec'])
        write(os.path.join(base, 'build.yaml'), spec['build_yaml'])
        for rel, text in spec['files'].items():
            write(os.path.join(base, rel), text)
        if name == 'custom_json':
            write(os.path.join(base, 'lib', 'custom_json.dart'), 'library;\n')
        if name == 'custom_freezed':
            write(os.path.join(base, 'lib', 'custom_freezed.dart'), 'library;\n')
        members.append(f'tools/{name}')

    # proto
    proto = build_proto(rng, s, args.proto_kb)
    base = os.path.join(out, 'packages', 'api_proto')
    write(os.path.join(base, 'pubspec.yaml'), pubspec('api_proto'))
    for p in proto:
        write(os.path.join(base, p.rel), render_proto(p, rng, args.proto_kb * rng.uniform(0.3, 1.7)))
    members.append('packages/api_proto')

    # satellite packages
    sats = []
    for i, prof in enumerate(SATELLITES):
        lower = rng.sample(sats, min(len(sats), rng.randint(0, 3))) if sats and i % 3 else []
        bt = i < BUILD_TEST_PACKAGES + 8 and prof[1] > 0
        name, units, tests, meta = build_satellite(i, prof, rng, s, proto, lower, bt,
                                                   off=args.mock_shared_parts == 'off')
        sats.append((name, units, tests, meta))
    # build_test goes to the top BUILD_TEST_PACKAGES packages that have tests
    n_bt = 0
    for name, units, tests, meta in sats:
        meta['build_test'] = bool(tests) and n_bt < BUILD_TEST_PACKAGES
        if meta['build_test']:
            n_bt += 1

    for name, units, tests, meta in sats:
        deps, dev = [], ['test']
        if meta['fzk']:
            deps += ['freezed_annotation']
            if meta['fzk'] == 'std':
                dev += ['freezed']
        if meta['jsk']:
            deps += ['json_annotation']
            if meta['jsk'] == 'std':
                dev += ['json_serializable']
        if meta['rp']:
            deps += ['riverpod', 'riverpod_annotation']
            dev += ['riverpod_generator']
        if meta['mock']:
            dev += ['mockito']
        if meta['build_test']:
            dev += ['build_test']
        if meta['fzk'] or meta['jsk'] or meta['rp'] or meta['mock'] or meta['build_test']:
            dev += ['build_runner']
        path_deps = list(meta['lower']) + ['api_proto']
        if meta['fzk'] == 'custom':
            path_deps.append('custom_freezed')
        if meta['jsk'] == 'custom':
            path_deps.append('custom_json')
        base = os.path.join(out, 'packages', name)
        write(os.path.join(base, 'pubspec.yaml'), pubspec(name, deps, dev, path_deps))
        by = []
        if meta['fzk'] == 'custom':
            by.append('      freezed:\n        enabled: false')
        if meta['jsk'] == 'custom' or meta['fzk'] == 'custom' or meta['jsk'] == 'std':
            by.append('      source_gen:combining_builder: {}')
        if meta['mock']:
            by.append('      mockito:mockBuilder:\n        generate_for:\n          include:\n            - test/**')
        if by:
            write(os.path.join(base, 'build.yaml'), 'targets:\n  $default:\n    builders:\n' + '\n'.join(by) + '\n')
        for u in units:
            write(os.path.join(base, u.rel), render(u, rng, 1.6))
        for t in tests:
            write(os.path.join(base, t.rel), render_test(t, rng, 3.0))
        members.append(f'packages/{name}')

    # the 3 packages using the JSON expansion builder
    for k in range(3):
        name = f'spec_provider_{k}'
        base = os.path.join(out, 'packages', name)
        write(os.path.join(base, 'pubspec.yaml'), pubspec(name, dev=['build_runner'], path_deps=['json_expander']))
        write(os.path.join(base, 'build.yaml'), 'targets:\n  $default:\n    builders:\n      json_expander:expand:\n        enabled: true\n        generate_for:\n          - lib/spec_provider.dart\n')
        write(os.path.join(base, 'lib', 'spec_provider.dart'), "// Synthetic benchmark\nlibrary;\n\nexport 'spec_provider.jsons.dart';\n")
        for j in range(6):
            doc = {f'k{a}': {f'f{b}': [rng.randint(0, 999) for _ in range(8)] for b in range(30)} for a in range(int(12 * max(s, 0.1)))}
            write(os.path.join(base, 'lib', 'spec', f'part{j}.json'), json.dumps(doc))
        members.append(f'packages/{name}')

    # hub
    args._all_tests = sum(len(x[2]) for x in sats) + scaled(HUB['test'], s, 0)
    hub, hunits, htests, target = build_hub(args, rng, s, proto)
    base = os.path.join(out, 'packages', hub)
    sat_names = [x[0] for x in sats]
    write(os.path.join(base, 'pubspec.yaml'), pubspec(
        hub, deps=['freezed_annotation', 'json_annotation', 'riverpod', 'riverpod_annotation'],
        dev=['build_runner', 'freezed', 'mockito', 'riverpod_generator', 'test'],
        path_deps=sat_names + ['api_proto', 'custom_freezed', 'custom_json']))
    dirs = HUB['dirs']
    write(os.path.join(base, 'build.yaml'), f'''targets:
  $default:
    sources:
      exclude:
        - bin/**/*.dart
    builders:
      custom_json:
        enabled: true
        generate_for:
          exclude:
            - lib/src/d{dirs-3:02d}/**/*
            - lib/src/d{dirs-2:02d}/**/*
            - lib/src/d{dirs-1:02d}/**/*
            - test/**/*
      freezed:
        enabled: false
      custom_freezed:
        enabled: true
        generate_for:
          exclude:
            - lib/src/d{dirs-2:02d}/**/*
            - lib/src/d{dirs-1:02d}/**/*
            - test/**/*
      riverpod_generator:
        generate_for:
          include:
''' + ''.join(f'            - lib/src/d{d:02d}/**\n' for d in range(6)) + '''      mockito:mockBuilder:
        generate_for:
          include:
            - test/**
      build_test|test_bootstrap:
        enabled: false
      source_gen:combining_builder: {}
''')
    # also reference types from other packages
    sat_units = [u for x in sats for u in x[1] if u.kind in ('plain', 'iface', 'freezed', 'json')]
    for u in hunits:
        if sat_units and rng.random() < 0.5:
            cand = sat_units
            if args.mock_shared_parts == 'off' and not u.parted:
                cand = [x for x in sat_units if not x.parted]
            u.ext_imports = rng.sample(cand, min(len(cand), rng.randint(1, 3)))
    for u in hunits:
        write(os.path.join(base, u.rel), render(u, rng, HUB['lib_kb'] * rng.uniform(0.3, 1.7) * 0.55))
    for t in htests:
        write(os.path.join(base, t.rel), render_test(t, rng, HUB['test_kb'] * rng.uniform(0.3, 1.7) * 0.7))
    members.append(f'packages/{hub}')

    # root
    root_dev = ['build_runner']
    acc = ''
    if args.accelerator.startswith('path:'):
        acc = f'  build_runner_accelerator:\n    path: {args.accelerator[5:]}\n'
    elif args.accelerator:
        acc = f'  build_runner_accelerator: {args.accelerator}\n'
    write(os.path.join(out, 'pubspec.yaml'), 'name: synth_root\npublish_to: none\nenvironment:\n'
          f'  sdk: {SDK}\nworkspace:\n' + ''.join(f'  - {m}\n' for m in members) +
          '\ndev_dependencies:\n' + ''.join(f'  {d}: {VERSIONS[d]}\n' for d in root_dev) + acc +
          # Pinned to the same resolution as the reference repository (source_helper 1.4 conflicts with json_serializable 6.14.1 extensions)
          '\ndependency_overrides:\n' + ''.join(f'  {k}: {v}\n' for k, v in OVERRIDES.items()))

    # statistics
    def closure(u):
        seen = set()
        st = [u]
        while st:
            x = st.pop()
            for y in x.imports + x.ext_imports:
                if id(y) not in seen:
                    seen.add(id(y))
                    st.append(y)
        return seen
    parted_ids = {id(u) for u in hunits if u.parted} | {id(u) for x in sats for u in x[1] if u.parted}
    mt = [t for t in htests if t.kind == 'mocktest']
    smp = rng.sample(mt, min(40, len(mt)))
    cl = [len(closure(t)) for t in smp]
    with_parts = sum(1 for t in smp if closure(t) & parted_ids)
    all_tests = htests + [t for x in sats for t in x[2]]
    tests_with_parts = sum(1 for t in all_tests if closure(t) & parted_ids)
    indeg = {}
    for u in hunits + htests:
        for v in u.imports:
            indeg[id(v)] = indeg.get(id(v), 0) + 1
    ind = sorted((indeg.get(id(u), 0) for u in hunits), reverse=True)
    meta = dict(
        mock_shared_parts=args.mock_shared_parts, scale=s, seed=args.seed,
        members=len(members), target=os.path.relpath(os.path.join(base, target.rel), out),
        target_fanin=indeg.get(id(target), 0),
        target_reach_tests=f'{target.reach}/{len(all_tests)}', target_has_g_part=target.parted,
        hub_lib=len(hunits), hub_test=len(htests), hub_mock_tests=len(mt),
        hub_mockspecs=sum(len(t.mockspecs) for t in mt),
        hub_indeg_top=ind[:8], hub_indeg_p50=ind[len(ind) // 2],
        mock_closure_mean=int(sum(cl) / max(1, len(cl))),
        mock_tests_with_g_part_in_closure=f'{with_parts}/{len(smp)} (sample)',
        all_tests_with_g_part_in_closure=f'{tests_with_parts}/{len(all_tests)}',
        proto_files=len(proto),
        generated_extensions=['.g.dart', '.freezed.dart', '.mocks.dart', '.jsons.dart'],
        non_builder_generated_package='packages/api_proto',
    )
    write(os.path.join(out, 'synth_meta.json'), json.dumps(meta, indent=2, ensure_ascii=False) + '\n')
    shutil.copy(os.path.join(os.path.dirname(os.path.abspath(__file__)), 'bench.sh'), os.path.join(out, 'bench.sh'))
    print(json.dumps(meta, indent=2, ensure_ascii=False))


if __name__ == '__main__':
    main()
