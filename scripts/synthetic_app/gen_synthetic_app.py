#!/usr/bin/env python3
"""Generate a synthetic build_runner benchmark workspace.

The generated app mirrors the *shape* of a large production Flutter app
(file counts, builder mix, import-graph structure) without any of its code:

  * ~2,100 lib libraries and ~510 test libraries (at --scale 1.0)
  * riverpod_generator on ~32% of lib files (shared `.g.dart` parts, i.e.
    assembled by source_gen's combining_builder), a few freezed / json
    models, mockito on ~32% of tests including one large shared mock file
  * an import graph with a lower DAG layer, one giant strongly connected
    component (~54% of lib) and a thin top layer, two very high fan-in hub
    libraries, a heavy-tailed fan-in distribution and a few barrels
  * two path-dependency packages outside the app root: a large generated
    "API" package (protobuf-like message classes) and a small UI kit
  * a pub workspace with one builder-free member

Layout written to OUT:

  OUT/synthetic_api/   large message-class package (path dependency)
  OUT/synthetic_ui/    small UI kit (path dependency)
  OUT/app/             the app (pub workspace root, git repository)
  OUT/app/tools/       builder-free workspace member
  OUT/app/bench.sh     scenario runner (clean / no-op / comment / body / semantic)

Usage:
  python3 gen_synthetic_app.py OUT [--scale 1.0] [--seed 1] [--pure-dart]

Then:
  cd OUT/app && flutter pub get   (or `dart pub get` with --pure-dart)
  CMD="dart run build_runner build --delete-conflicting-outputs" ./bench.sh init
  CMD="dart run build_runner build --delete-conflicting-outputs" ./bench.sh run
"""

import argparse
import json
import math
import os
import random
import stat
import subprocess
import sys
import textwrap

# ---------------------------------------------------------------------------
# Shape parameters at --scale 1.0 (measured on the reference app).
SHAPE = {
    "lib_files": 2107,
    "test_files": 510,
    "frac_lower": 0.41,  # lower DAG layer (core/config/models)
    "frac_scc": 0.545,  # giant strongly connected component
    # remainder: top layer (screens/app/main)
    "riverpod_files": 671,
    "riverpod_extra_provider": 0.10,  # files with a second provider
    "riverpod_class_frac": 0.20,  # notifier classes vs function providers
    "freezed_files": 31,
    "freezed_unions": 8,
    "json_files": 2,
    "flutter_files": 565,  # lib+test files importing Flutter (flutter mode)
    "api_importers": 0.41,  # fraction of libraries importing the API package
    "ui_importers": 0.30,
    "hub_a_p": 0.09,  # probability any library imports hub A
    "hub_b_p": 0.16,
    "barrels": 12,
    "barrel_exports": 56,
    "part_parents": 41,  # hand-written `part`/`part of` pairs
    "registry_imports": 116,  # one library importing many SCC members
    "lib_deg_median": 2.6,
    "lib_deg_sigma": 0.75,
    "test_deg_median": 6.0,
    "test_deg_sigma": 0.72,
    "lines_median": 76,
    "lines_sigma": 0.9,
    "mock_tests": 162,
    "shared_mock_specs": 107,
    "shared_mock_importers": 0.30,
    "store_mockers": 26,  # tests whose own mocks include the semantic-edit class
    "api_files": 120,
    "api_msgs_per_file": 20,
    "api_services_per_file": 2,
    "ui_files": 40,
}

VERSIONS = {
    "build_runner": "^2.16.1",
    "riverpod_generator": "^4.0.10",
    "riverpod_annotation": "^4.0.8",
    "flutter_riverpod": "^3.5.0",
    "riverpod": "^3.5.0",
    "freezed": "^4.0.1",
    "freezed_annotation": "^3.1.0",
    "json_serializable": "^6.15.2",
    "json_annotation": "^4.12.0",
    "mockito": "^5.8.1",
    "test": "^1.31.1",
}

PKG = "synthetic_app"


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)


class Node:
    def __init__(self, nid, layer, kind, path):
        self.id = nid
        self.layer = layer  # L, S, T, X (test)
        self.kind = kind
        self.path = path  # relative to app root
        self.deps = []
        self.exports = []
        self.api = []
        self.ui = []
        self.flutter = False
        self.lines = 0
        self.markers = set()
        self.second_provider = False
        self.notifier = False
        self.json = False
        self.mocks = []  # (kind, id) mock specs for tests
        self.shared_mocks = False

    @property
    def uri(self):
        assert self.path.startswith("lib/")
        return f"package:{PKG}/{self.path[4:]}"

    @property
    def stem(self):
        return os.path.splitext(os.path.basename(self.path))[0]


# ---------------------------------------------------------------------------
# Graph construction


def lognorm_int(rng, median, sigma, lo, hi):
    return max(lo, min(hi, int(round(rng.lognormvariate(math.log(median), sigma)))))


def zipf_pick(rng, pool, alpha, k, exclude):
    """Pick up to k distinct members, earlier members being more popular."""
    if not pool:
        return []
    weights = [1.0 / (i + 1) ** alpha for i in range(len(pool))]
    out = []
    seen = set()
    tries = 0
    while len(out) < k and tries < k * 20:
        tries += 1
        x = rng.choices(pool, weights)[0]
        if x not in exclude and x not in seen:
            seen.add(x)
            out.append(x)
    return out


def build_graph(rng, shape, scale, pure):
    n_lib = max(30, int(shape["lib_files"] * scale))
    n_test = max(5, int(shape["test_files"] * scale))
    n_l = int(n_lib * shape["frac_lower"])
    n_s = int(n_lib * shape["frac_scc"])
    n_t = n_lib - n_l - n_s

    nodes = []

    def new(layer, kind, path):
        n = Node(len(nodes), layer, kind, path)
        nodes.append(n)
        return n

    # --- kinds per layer -------------------------------------------------
    n_rp = int(shape["riverpod_files"] * scale)
    rp_l = int(n_rp * 0.06)
    rp_t = min(n_t - 2, int(n_rp * 0.10))
    rp_s = n_rp - rp_l - rp_t
    n_fz = max(2, int(shape["freezed_files"] * scale))
    n_un = max(1, int(shape["freezed_unions"] * scale))
    n_js = max(1, int(shape["json_files"] * scale))

    lower, scc, top = [], [], []
    # hubs first so they become the most popular lower libraries
    hub_a = new("L", "plain", "lib/core/common/app_core.dart")
    hub_b = new("L", "plain", "lib/core/common/app_types.dart")
    lower += [hub_a, hub_b]
    feature_count = max(4, int(60 * scale))

    def feature_dir(i):
        return f"lib/feature/f{i % feature_count:03d}"

    l_kinds = (["freezed"] * (n_fz - n_un - 1) + ["json"] * n_js +
               ["riverpod"] * rp_l)
    l_kinds += ["plain"] * (n_l - 2 - len(l_kinds))
    rng.shuffle(l_kinds)
    for i, k in enumerate(l_kinds):
        if i < int(n_l * 0.45):
            path = f"lib/core/m{i // 40:02d}/{k[0]}{len(nodes):05d}.dart"
        elif i < int(n_l * 0.50):
            path = f"lib/config/{k[0]}{len(nodes):05d}.dart"
        else:
            path = f"{feature_dir(i)}/model/{k[0]}{len(nodes):05d}.dart"
        lower.append(new("L", k, path))

    s_kinds = ["riverpod"] * rp_s + ["union"] * n_un + ["union_json"]
    s_kinds += ["plain"] * (n_s - len(s_kinds))
    rng.shuffle(s_kinds)
    for i, k in enumerate(s_kinds):
        if i < int(n_s * 0.33):
            path = f"lib/legacy/l{i // 50:02d}/{k[0]}{len(nodes):05d}.dart"
        else:
            sub = "state" if k == "riverpod" else rng.choice(["data", "ui", "domain"])
            path = f"{feature_dir(i)}/{sub}/{k[0]}{len(nodes):05d}.dart"
        scc.append(new("S", k, path))

    t_kinds = ["riverpod"] * rp_t + ["plain"] * (n_t - 2 - rp_t)
    rng.shuffle(t_kinds)
    for i, k in enumerate(t_kinds):
        top.append(new("T", k, f"lib/screen/{k[0]}{len(nodes):05d}.dart"))
    registry = new("T", "plain", "lib/app/registry.dart")
    main = new("T", "main", "lib/main.dart")
    top += [registry, main]

    # widgets (flutter mode): a share of plain files in S/T become widgets;
    # always keep a few plain SCC libraries for the bench scenarios
    lib_nodes = lower + scc + top
    n_flutter_lib = int(shape["flutter_files"] * scale * 0.93)
    plains_st = [n for n in scc + top if n.kind == "plain" and n not in (registry,)]
    rng.shuffle(plains_st)
    scc_ids = {id(n) for n in scc}
    scc_plain_cap = max(0, sum(1 for n in plains_st if id(n) in scc_ids) - 4)
    converted_scc = 0
    for n in plains_st[:n_flutter_lib]:
        if id(n) in scc_ids:
            if converted_scc >= scc_plain_cap:
                continue
            converted_scc += 1
        n.kind = "widget"
        n.flutter = not pure

    # barrels in the lower layer
    n_bar = max(1, int(shape["barrels"] * scale))
    exports_each = max(2, shape["barrel_exports"] // shape["barrels"])
    barrels = []
    for b in range(n_bar):
        bn = new("L", "barrel", f"lib/core/barrels/barrel_{b:02d}.dart")
        barrels.append(bn)
    lower += barrels

    # hand-written part parents; never convert the last plain SCC
    # library, which the bench scenarios need
    cand = [n for n in lower + scc if n.kind == "plain" and n not in (hub_a, hub_b)]
    scc_plain_left = sum(1 for n in scc if n.kind == "plain")
    for n in rng.sample(cand, min(len(cand), max(1, int(shape["part_parents"] * scale)))):
        if id(n) in scc_ids:
            if scc_plain_left <= 1:
                continue
            scc_plain_left -= 1
        n.kind = "part_parent"

    # --- edges -------------------------------------------------------------
    deg = lambda: lognorm_int(rng, shape["lib_deg_median"], shape["lib_deg_sigma"], 0, 40)
    # lower-layer riverpod files get low popularity: move them to the end of
    # the candidate pool so Zipf rarely picks them
    lower_pool_order = [n for n in lower if n.kind not in ("riverpod", "barrel")]
    lower_pool_order += [n for n in lower if n.kind == "riverpod"]

    for idx, n in enumerate(lower):
        if n.kind == "barrel":
            continue
        pool = [m for m in lower_pool_order if m.id < n.id and m.kind != "riverpod"]
        n.deps = zipf_pick(rng, pool, 1.0, deg(), {n})
    for b in barrels:
        members = [m for m in lower if m.kind in ("plain", "freezed", "json")]
        b.exports = rng.sample(members, min(len(members), exports_each))

    for i, n in enumerate(scc):
        k = deg()
        ring = scc[(i + 1) % len(scc)]
        s_part = zipf_pick(rng, scc, 0.6, max(0, k // 2), {n, ring})
        l_part = zipf_pick(rng, lower_pool_order, 1.0, k - k // 2, {n})
        n.deps = [ring] + s_part + l_part

    # every lower library is reached from the SCC, so SCC closures cover
    # (almost) the whole lower layer, as in the reference app
    reached = {d.id for n in scc for d in n.deps}
    for m in lower:
        if m.kind != "barrel" and m.id not in reached:
            rng.choice(scc).deps.append(m)

    for n in top:
        if n is main:
            n.deps = [registry] + rng.sample(top[:-2], min(5, len(top) - 2))
            continue
        if n is registry:
            n.deps = rng.sample(scc, min(len(scc), max(3, int(shape["registry_imports"] * scale))))
            continue
        k = max(1, deg())
        n.deps = zipf_pick(rng, scc, 0.6, (k + 1) // 2, {n}) + \
            zipf_pick(rng, lower_pool_order, 1.0, k // 2, {n})

    # hubs and barrels sprinkled in
    for n in lib_nodes:
        if n.kind in ("barrel", "main") or n in (hub_a, hub_b):
            continue
        if n is not hub_b and n.id > hub_b.id:
            if rng.random() < shape["hub_a_p"] and hub_a not in n.deps:
                n.deps.append(hub_a)
            if rng.random() < shape["hub_b_p"] and hub_b not in n.deps:
                n.deps.append(hub_b)
        if n.layer != "L" and rng.random() < 0.04:
            n.deps.append(rng.choice(barrels))
    hub_b.deps = [hub_a]

    # external packages
    for n in lib_nodes:
        if n.kind in ("barrel", "main"):
            continue
        if rng.random() < shape["api_importers"] or n.kind == "riverpod" and rng.random() < 0.5:
            n.api = rng.sample(range(API_MSGS_TOTAL[0]), rng.randint(1, 3))
        if (n.kind == "widget" or rng.random() < shape["ui_importers"] * 0.5):
            n.ui = rng.sample(range(UI_TOTAL[0]), rng.randint(1, 2))

    # riverpod details
    for n in lib_nodes:
        if n.kind == "riverpod":
            n.notifier = rng.random() < shape["riverpod_class_frac"]
            n.second_provider = rng.random() < shape["riverpod_extra_provider"]

    for n in lib_nodes:
        n.lines = lognorm_int(rng, shape["lines_median"], shape["lines_sigma"], 12, 900)
        # de-duplicate deps, drop self
        seen, out = set(), []
        for d in n.deps:
            if d is not n and d.id not in seen:
                seen.add(d.id)
                out.append(d)
        n.deps = out

    # --- tests --------------------------------------------------------------
    mockable = [n for n in lower + scc if n.kind in ("plain", "part_parent") and n not in (hub_a, hub_b)]
    shared_specs = rng.sample(mockable, min(len(mockable), max(2, int(shape["shared_mock_specs"] * scale))))
    shared_ids = {n.id for n in shared_specs}
    tests = []
    shared = new("X", "shared_mocks", "test/mocks/shared_mocks.dart")
    shared.deps = list(shared_specs)
    n_mock = max(1, int(shape["mock_tests"] * scale)) - 1
    for t in range(n_test - 1):
        subj = rng.choice(scc + lower[2:] if rng.random() < 0.8 else top[:-2])
        while subj.kind == "barrel":
            subj = rng.choice(scc)
        d = lognorm_int(rng, shape["test_deg_median"], shape["test_deg_sigma"], 1, 64)
        deps = [subj] + zipf_pick(rng, scc + lower_pool_order, 0.7, d - 1, {subj})
        sub = subj.path[4:].rsplit("/", 1)[0]
        tn = new("X", "test", f"test/{sub}/{subj.stem}_{t:04d}_test.dart")
        tn.deps = [x for x in deps if x.kind != "main"]
        tn.flutter = (not pure) and (subj.kind == "widget" or rng.random() < 0.9)
        if t < n_mock:
            own = [x for x in tn.deps if x.kind in ("plain", "part_parent") and x.id not in shared_ids
                   and x not in (hub_a, hub_b)]
            k = min(len(own), lognorm_int(rng, 2.5, 0.6, 1, 8))
            tn.mocks = [("C", x.id) for x in own[:k]]
            if rng.random() < 0.3:
                tn.mocks.append(("S", rng.randrange(API_SERVICES_TOTAL[0])))
            if not tn.mocks:
                tn.mocks = [("S", rng.randrange(API_SERVICES_TOTAL[0]))]
        if rng.random() < shape["shared_mock_importers"]:
            tn.shared_mocks = True
        tests.append(tn)

    # --- scenario targets ---------------------------------------------------
    fan_in = {}
    for n in nodes:
        for d in n.deps:
            fan_in[d.id] = fan_in.get(d.id, 0) + 1
    rp_s_nodes = sorted([n for n in scc if n.kind == "riverpod"], key=lambda n: fan_in.get(n.id, 0))
    if not rp_s_nodes or not any(n.kind == "plain" for n in scc) \
            or not any(n.kind == "union_json" for n in scc):
        raise SystemExit("scale too small: a bench scenario has no target library; use a larger --scale")
    comment = rp_s_nodes[len(rp_s_nodes) // 2]
    plain_s = sorted([n for n in scc if n.kind == "plain"], key=lambda n: -fan_in.get(n.id, 0))
    body = plain_s[0]
    store = next((n for n in plain_s[len(plain_s) // 4:] if n.id not in shared_ids),
                 next((n for n in plain_s if n.id not in shared_ids), plain_s[0]))
    if store.id in shared_ids:
        # The store mockers below add the store to their own mocks; if it
        # also stayed in the shared mocks, MockC<store> would be defined
        # by both files and ambiguous in tests importing both.
        shared_ids.discard(store.id)
        shared.deps = [n for n in shared.deps if n.id != store.id]
    mock_tests = [t for t in tests if t.mocks]
    users = [t for t in mock_tests if store in t.deps] + [t for t in mock_tests if store not in t.deps]
    for t in users[:max(1, int(shape["store_mockers"] * scale))]:
        if store not in t.deps:
            t.deps.append(store)
        if ("C", store.id) not in t.mocks:
            t.mocks.append(("C", store.id))
    union = [n for n in scc if n.kind == "union_json"][0]
    body.markers.add("body")
    store.markers.add("api")
    union.markers.add("union")
    scenarios = {
        "comment_edit": comment.path,
        "body_edit": body.path,
        "semantic_edit": [store.path, union.path],
    }
    return nodes, scenarios, (hub_a, hub_b)


API_MSGS_TOTAL = [0]
PURE = [False]
ACCEL = [None]
EXACT = [False]
# transitive pins of the reference resolution (used with --exact)
REFERENCE_TRANSITIVE = {"analyzer": "13.3.0", "source_gen": "4.2.4"}
API_SERVICES_TOTAL = [0]
UI_TOTAL = [0]

# ---------------------------------------------------------------------------
# Dart emitters


def expr_for(dep, in_riverpod):
    k = dep.kind
    i = dep.id
    if k in ("plain", "part_parent"):
        return f"C{i}.create().value()"
    if k == "riverpod":
        return f"ref.watch(p{i}Provider)" if in_riverpod else f"p{i}Provider.hashCode"
    if k == "freezed":
        return f"F{i}(id: 'x').count"
    if k == "freezed_json":
        return f"F{i}(id: 'x').count"
    if k in ("union", "union_json"):
        return f"U{i}.a().hashCode"
    if k == "json":
        return f"J{i}(id: 'x').count"
    if k == "widget":
        return f"W{i}.create().value()" if PURE[0] else f"W{i}().hashCode"
    return None


def imports_block(n, extra):
    lines = list(extra)
    if n.api:
        lines.append("import 'package:synthetic_api/synthetic_api.dart';")
    if n.ui:
        lines.append("import 'package:synthetic_ui/synthetic_ui.dart';")
    for d in n.deps:
        lines.append(f"import '{d.uri}';")
    return "\n".join(sorted(set(lines), key=lambda s: (not s.startswith("import 'package:flutter"), s)))


def filler(n, count, prefix="m"):
    out = []
    for j in range(count):
        out.append(f"  int {prefix}{j}(int x) {{\n    final y = x * {j + 1} + {n.id % 97};\n    return y.isEven ? y : y + 1;\n  }}\n")
    return "".join(out)


def dep_sum(n, in_riverpod, marker=False):
    body = ["    var v = 0;"]
    for d in n.deps:
        e = expr_for(d, in_riverpod)
        if e:
            body.append(f"    v += {e};")
    for a in n.api:
        body.append(f"    v += ApiMsg{a}().count;")
    if marker:
        body.append("    // BENCH_BODY")
    body.append("    return v;")
    return "\n".join(body)


def emit_plain(n, cname="C"):
    head = imports_block(n, [])
    parts = ""
    if n.kind == "part_parent":
        parts = f"\npart '{n.stem}_ext.dart';\n"
    fields = "".join(f"  final ApiMsg{a} msg{a} = ApiMsg{a}();\n" for a in n.api)
    fill = max(0, (n.lines - 15 - len(n.deps)) // 4)
    api_marker = "  // BENCH_API\n" if "api" in n.markers else ""
    return f"""{head}
{parts}
/// Synthetic library {n.id} ({n.layer}).
class {cname}{n.id} {{
  {cname}{n.id}();

  static {cname}{n.id} create() => {cname}{n.id}();

{fields}
  int value() => {n.id};

  int deps() {{
{dep_sum(n, False, 'body' in n.markers)}
  }}

  String describe(int x) => '{cname}{n.id}-$x';

{filler(n, fill)}{api_marker}}}
"""


def emit_part_file(n):
    return f"""part of '{n.stem}.dart';

extension C{n.id}Ext on C{n.id} {{
  int extra() => value() + 1;
}}
"""


def emit_widget(n, pure):
    if pure:
        return emit_plain(n, "W")
    head = imports_block(n, ["import 'package:flutter/widgets.dart';"])
    ui = n.ui[0] if n.ui else None
    child = "Text('$v', textDirection: TextDirection.ltr)"
    if ui is not None:
        child = f"UiBox{ui}(child: {child})"
    fill = max(0, (n.lines - 20 - len(n.deps)) // 4)
    return f"""{head}

/// Synthetic widget {n.id} ({n.layer}).
class W{n.id} extends StatelessWidget {{
  const W{n.id}({{super.key}});

  int deps() {{
{dep_sum(n, False)}
  }}

{filler(n, fill)}
  @override
  Widget build(BuildContext context) {{
    final v = deps();
    return {child};
  }}
}}
"""


def emit_riverpod(n):
    head = imports_block(n, ["import 'package:riverpod_annotation/riverpod_annotation.dart';"])
    fill = max(0, (n.lines - 25 - len(n.deps)) // 4)
    second = ""
    if n.second_provider:
        second = f"""
@riverpod
Future<int> p{n.id}b(Ref ref) async {{
  return ref.watch(p{n.id}Provider) + 1;
}}
"""
    notifier = ""
    if n.notifier:
        notifier = f"""
@riverpod
class N{n.id} extends _$N{n.id} {{
  @override
  int build() => ref.watch(p{n.id}Provider);

  void bump() => state = state + 1;
}}
"""
    return f"""{head}

part '{n.stem}.g.dart';

/// Synthetic provider library {n.id} ({n.layer}).
@riverpod
int p{n.id}(Ref ref) {{
{dep_sum(n, True)}
}}
{second}{notifier}
class R{n.id}Helper {{
{filler(n, fill)}}}
"""


def emit_freezed(n, with_json):
    head = imports_block(n, ["import 'package:freezed_annotation/freezed_annotation.dart';"])
    dep_fields = ""
    if not with_json:
        for j, d in enumerate([d for d in n.deps if d.kind in ("plain", "part_parent")][:3]):
            dep_fields += f", C{d.id}? dep{j}"
    json_part = f"part '{n.stem}.g.dart';\n" if with_json else ""
    json_factory = (f"\n  factory F{n.id}.fromJson(Map<String, dynamic> json) => _$F{n.id}FromJson(json);\n"
                    if with_json else "")
    return f"""{head}

part '{n.stem}.freezed.dart';
{json_part}
@freezed
abstract class F{n.id} with _$F{n.id} {{
  const factory F{n.id}({{required String id, @Default(0) int count{dep_fields}}}) = _F{n.id};
{json_factory}}}

int f{n.id}Deps() {{
{dep_sum(n, False)}
}}
"""


def emit_union(n, with_json=False):
    head = imports_block(n, ["import 'package:freezed_annotation/freezed_annotation.dart';"])
    json_part = f"part '{n.stem}.g.dart';\n" if with_json else ""
    json_factory = (f"\n  factory U{n.id}.fromJson(Map<String, dynamic> json) => _$U{n.id}FromJson(json);\n"
                    if with_json else "")
    return f"""{head}

part '{n.stem}.freezed.dart';
{json_part}
@freezed
sealed class U{n.id} with _$U{n.id} {{
  const factory U{n.id}.a() = U{n.id}A;
  const factory U{n.id}.b(int amount) = U{n.id}B;
  const factory U{n.id}.c({{required String label}}) = U{n.id}C;
  // BENCH_UNION
{json_factory}}}

int u{n.id}Deps() {{
{dep_sum(n, False)}
}}
"""


def emit_json(n):
    head = imports_block(n, ["import 'package:json_annotation/json_annotation.dart';"])
    return f"""{head}

part '{n.stem}.g.dart';

@JsonSerializable()
class J{n.id} {{
  J{n.id}({{required this.id, this.count = 0, this.tags = const []}});

  final String id;
  final int count;
  final List<String> tags;

  factory J{n.id}.fromJson(Map<String, dynamic> json) => _$J{n.id}FromJson(json);

  Map<String, dynamic> toJson() => _$J{n.id}ToJson(this);
}}

int j{n.id}Deps() {{
{dep_sum(n, False)}
}}
"""


def emit_barrel(n):
    return "".join(f"export '{d.uri}';\n" for d in n.exports)


def emit_main(n):
    head = imports_block(n, [])
    return f"""{head}

void main() {{
  print(deps());
}}

int deps() {{
{dep_sum(n, False)}
}}
"""


def emit_test(n, pure):
    lines = ["import 'package:flutter_test/flutter_test.dart';" if n.flutter else "import 'package:test/test.dart';"]
    if n.mocks:
        lines += ["import 'package:mockito/annotations.dart';", "import 'package:mockito/mockito.dart';"]
    if any(k == "S" for k, _ in n.mocks):
        lines.append("import 'package:synthetic_api/synthetic_api.dart';")
    for d in n.deps:
        lines.append(f"import '{d.uri}';")
    if n.shared_mocks:
        lines.append("import '" + "../" * (n.path.count("/") - 1) + "mocks/shared_mocks.dart';")
    if n.mocks:
        lines.append(f"import '{os.path.basename(n.path)[:-5]}.mocks.dart';")
    head = "\n".join(sorted(set(lines)))
    annot = ""
    body = []
    if n.mocks:
        specs = ", ".join(f"MockSpec<C{i}>()" if k == "C" else f"MockSpec<ApiService{i}>()" for k, i in n.mocks)
        annot = f"@GenerateNiceMocks([{specs}])\n"
        for k, i in n.mocks:
            if k == "C":
                body.append(f"    final m{i} = MockC{i}();\n    when(m{i}.value()).thenReturn(1);\n    expect(m{i}.value(), 1);")
            else:
                body.append(f"    expect(MockApiService{i}(), isNotNull);")
    for d in n.deps[:6]:
        e = expr_for(d, False)
        if e:
            body.append(f"    expect({e}, isA<int>());")
    return f"""{head}

{annot}void main() {{
  test('synthetic {n.id}', () {{
{chr(10).join(body)}
  }});
}}
"""


def emit_shared_mocks(n):
    specs = ",\n  ".join(f"MockSpec<C{d.id}>()" for d in n.deps)
    imports = "\n".join(sorted(f"import '{d.uri}';" for d in n.deps))
    return f"""import 'package:mockito/annotations.dart';
{imports}

export 'shared_mocks.mocks.dart';

@GenerateNiceMocks([
  {specs},
])
void _unused() {{}}
"""


# ---------------------------------------------------------------------------
# Packages


def gen_api(root, shape, scale):
    files = max(4, int(shape["api_files"] * scale))
    per = shape["api_msgs_per_file"]
    svc = shape["api_services_per_file"]
    API_MSGS_TOTAL[0] = files * per
    API_SERVICES_TOTAL[0] = files * svc
    write(f"{root}/pubspec.yaml", textwrap.dedent("""\
        name: synthetic_api
        publish_to: none
        environment:
          sdk: ^3.10.0
        """))
    exports = []
    for f in range(files):
        out = []
        for j in range(per):
            k = f * per + j
            child = f"ApiMsg{k - 1}" if j else "Object"
            nfields = 6 + (k * 7) % 14
            extra = "".join(f"  final String f{x};\n" for x in range(nfields))
            extra_ctor = "".join(f"this.f{x} = '', " for x in range(nfields))
            out.append(f"""class ApiMsg{k} {{
  ApiMsg{k}({{this.id = '', this.count = 0, this.items = const [], this.child, {extra_ctor}}});

  final String id;
  final int count;
  final List<String> items;
  final {child}? child;
{extra}
  ApiMsg{k} copyWith({{String? id, int? count}}) =>
      ApiMsg{k}(id: id ?? this.id, count: count ?? this.count, items: items, child: child);

  Map<String, Object?> toMap() => {{'id': id, 'count': count, 'items': items}};

  @override
  bool operator ==(Object other) => other is ApiMsg{k} && other.id == id && other.count == count;

  @override
  int get hashCode => Object.hash(id, count);

  @override
  String toString() => 'ApiMsg{k}($id, $count)';
}}
""")
        for s in range(svc):
            k = f * svc + s
            a, b = f * per, f * per + per - 1
            out.append(f"""abstract class ApiService{k} {{
  Future<ApiMsg{b}> get{k}(ApiMsg{a} request);
  Future<List<ApiMsg{a}>> list{k}(ApiMsg{b} request);
  Stream<ApiMsg{a}> watch{k}(String id);
}}
""")
        prev = f"import 'msg_{f - 1:03d}.dart';\n\n" if f else ""
        write(f"{root}/lib/src/msg_{f:03d}.dart", prev + "\n".join(out))
        exports.append(f"export 'src/msg_{f:03d}.dart';")
    write(f"{root}/lib/synthetic_api.dart", "\n".join(exports) + "\n")


def gen_ui(root, shape, scale, pure):
    files = max(2, int(shape["ui_files"] * scale))
    UI_TOTAL[0] = files
    dep = "" if pure else "dependencies:\n  flutter:\n    sdk: flutter\n"
    env_flutter = "" if pure else "  flutter: '>=3.38.0'\n"
    write(f"{root}/pubspec.yaml", f"name: synthetic_ui\npublish_to: none\nenvironment:\n  sdk: ^3.10.0\n{env_flutter}{dep}")
    exports = []
    for k in range(files):
        if pure:
            body = f"""class UiBox{k} {{
  const UiBox{k}({{this.child}});
  final Object? child;
  String render() => 'UiBox{k}(${{child ?? ''}})';
}}
"""
        else:
            body = f"""import 'package:flutter/widgets.dart';

class UiBox{k} extends StatelessWidget {{
  const UiBox{k}({{super.key, this.child, this.padding = {k % 16}.0}});
  final Widget? child;
  final double padding;

  @override
  Widget build(BuildContext context) => Padding(
        padding: EdgeInsets.all(padding),
        child: child ?? const SizedBox.shrink(),
      );
}}
"""
        write(f"{root}/lib/src/ui_{k:03d}.dart", body)
        exports.append(f"export 'src/ui_{k:03d}.dart';")
    write(f"{root}/lib/synthetic_ui.dart", "\n".join(exports) + "\n")


def gen_app(root, nodes, scenarios, pure):
    deps = {
        "riverpod_annotation": VERSIONS["riverpod_annotation"],
        "freezed_annotation": VERSIONS["freezed_annotation"],
        "json_annotation": VERSIONS["json_annotation"],
    }
    if pure:
        deps["riverpod"] = VERSIONS["riverpod"]
    else:
        deps["flutter_riverpod"] = VERSIONS["flutter_riverpod"]
    dev = {k: VERSIONS[k] for k in ("build_runner", "riverpod_generator", "freezed", "json_serializable", "mockito")}
    dev["test"] = VERSIONS["test"]
    accel_path = None
    if ACCEL[0]:
        if ACCEL[0].startswith("path:"):
            accel_path = ACCEL[0][len("path:"):]
        else:
            dev["build_runner_accelerator"] = ACCEL[0]
    if EXACT[0]:
        deps = {k: v.lstrip("^") for k, v in deps.items()}
        dev = {k: v.lstrip("^") for k, v in dev.items()}
        dev.update(REFERENCE_TRANSITIVE)
    y = [f"name: {PKG}", "publish_to: none", "environment:", "  sdk: ^3.10.0"]
    if not pure:
        y.append("  flutter: '>=3.38.0'")
    y += ["workspace:", "  - tools", "dependencies:"]
    if not pure:
        y += ["  flutter:", "    sdk: flutter"]
    y += [f"  {k}: {v}" for k, v in deps.items()]
    y += ["  synthetic_api:", "    path: ../synthetic_api", "  synthetic_ui:", "    path: ../synthetic_ui"]
    y += ["dev_dependencies:"]
    if not pure:
        y += ["  flutter_test:", "    sdk: flutter"]
    y += [f"  {k}: {v}" for k, v in dev.items()]
    if accel_path is not None:
        y += ["  build_runner_accelerator:", f"    path: {accel_path}"]
    write(f"{root}/pubspec.yaml", "\n".join(y) + "\n")
    write(f"{root}/tools/pubspec.yaml", "name: synthetic_tools\npublish_to: none\nresolution: workspace\nenvironment:\n  sdk: ^3.10.0\n")
    write(f"{root}/tools/lib/tools.dart", "int toolVersion() => 1;\n")
    write(f"{root}/analysis_options.yaml", "analyzer:\n  exclude:\n    - '**/*.g.dart'\n    - '**/*.freezed.dart'\n    - '**/*.mocks.dart'\n")
    write(f"{root}/.gitignore", ".dart_tool/\nbuild/\n.packages\n")

    for n in nodes:
        k = n.kind
        if k in ("plain", "part_parent"):
            src = emit_plain(n)
            if k == "part_parent":
                write(f"{root}/{os.path.dirname(n.path)}/{n.stem}_ext.dart", emit_part_file(n))
        elif k == "widget":
            src = emit_widget(n, pure)
        elif k == "riverpod":
            src = emit_riverpod(n)
        elif k == "freezed":
            src = emit_freezed(n, False)
        elif k == "freezed_json":
            src = emit_freezed(n, True)
        elif k == "union":
            src = emit_union(n)
        elif k == "union_json":
            src = emit_union(n, True)
        elif k == "json":
            src = emit_json(n)
        elif k == "barrel":
            src = emit_barrel(n)
        elif k == "main":
            src = emit_main(n)
        elif k == "test":
            src = emit_test(n, pure)
        elif k == "shared_mocks":
            src = emit_shared_mocks(n)
        else:
            raise ValueError(k)
        write(f"{root}/{n.path}", src)

    with open(f"{root}/scenarios.json", "w") as f:
        json.dump(scenarios, f, indent=2)
    write(f"{root}/bench.sh", BENCH_SH.replace("@COMMENT@", scenarios["comment_edit"])
          .replace("@BODY@", scenarios["body_edit"])
          .replace("@STORE@", scenarios["semantic_edit"][0])
          .replace("@UNION@", scenarios["semantic_edit"][1]))
    os.chmod(f"{root}/bench.sh", os.stat(f"{root}/bench.sh").st_mode | stat.S_IEXEC)


BENCH_SH = r"""#!/usr/bin/env bash
# Scenario runner for the synthetic app.
#   CMD="<build command>" ./bench.sh init   # first build, commits generated outputs
#   CMD="<build command>" ./bench.sh run    # clean / no-op / comment x2 / body x2 / semantic
# CLEAN_DIRS: directories removed for the "clean" case
#   (default: .dart_tool/build .dart_tool/build_runner_accelerator).
# Every case restores the tree and rebuilds untimed; the generated diff of
# the semantic edit is hashed so different tools can be compared.
# Logs go to bench_out/<case>.log and timings to bench_out/times.tsv
# (name, seconds, exit code), the same format as the synthetic_workspace
# bench, so results of the two workloads can be compared side by side.
# The app must be its own Git worktree (the generator creates one unless
# --no-git was used) and, for `run`, lib/ and test/ must be clean against
# the committed baseline: restores use git checkout and would discard
# uncommitted edits.
set -euo pipefail
cd "$(dirname "$0")"
if [ "$(git rev-parse --show-toplevel 2>/dev/null)" != "$PWD" ]; then
  echo "bench.sh: the app must be its own git worktree; run git init here first if it was generated with --no-git" >&2; exit 1
fi
: "${CMD:?set CMD, e.g. CMD='dart run build_runner build --delete-conflicting-outputs'}"
CLEAN_DIRS=${CLEAN_DIRS:-".dart_tool/build .dart_tool/build_runner_accelerator"}
COMMENT=@COMMENT@
BODY=@BODY@
STORE=@STORE@
UNION=@UNION@
mkdir -p bench_out

now() { python3 -c 'import time; print(time.time())'; }
timed() { local label=$1; shift; local t0 t1 rc=0; t0=$(now); "$@" >"bench_out/$label.log" 2>&1 || rc=$?
  t1=$(now); python3 -c "
label, dur, rc = '$label', $t1 - $t0, $rc
print('%-14s %7.2fs rc=%d' % (label, dur, rc))
with open('bench_out/times.tsv', 'a') as f: f.write('%s\t%.2f\trc=%d\n' % (label, dur, rc))
"; return $rc; }
build() { eval "$CMD"; }
restore() { git checkout -q -- lib test || return 1
  git ls-files -o --exclude-standard -- lib test | grep -E '\.(g|freezed|mocks)\.dart$' | while IFS= read -r f; do rm -f "$f"; done || true
  build >/dev/null 2>&1; }
restore_checked() { restore || { echo "bench.sh: the untimed restore build failed; aborting" >&2; exit 1; }; }
fail() { restore || true; echo "bench.sh: case $1 failed (see bench_out/$1.log); baseline restored" >&2; exit 1; }
check() { local n; n=$(git status --short -- lib test | wc -l | tr -d ' '); echo "  changed files vs committed outputs: $n"; }

case "${1:-run}" in
init)
  build
  git add -A && git -c user.name=bench -c user.email=bench@example.invalid commit -qm "generated outputs" && echo "committed generated outputs"
  ;;
run)
  if [ -n "$(git status --porcelain -- lib test)" ]; then
    echo "bench.sh: lib/ and test/ have uncommitted changes; commit or revert them first" >&2; exit 1
  fi
  for d in $CLEAN_DIRS; do rm -rf "$d"; done
  git ls-files -- lib test | grep -E '\.(g|freezed|mocks)\.dart$' | while IFS= read -r f; do rm -f "$f"; done || true
  timed clean build || fail clean; check
  timed no-op build || fail no-op
  for i in 1 2; do echo "// bench comment $i" >> "$COMMENT"; timed "comment-$i" build || fail "comment-$i"; done
  restore_checked
  for i in 1 2; do perl -0pi -e "s|// BENCH_BODY|// BENCH_BODY\n    v += $i;|" "$BODY"; timed "body-$i" build || fail "body-$i"; done
  restore_checked; check
  perl -0pi -e 's|  // BENCH_API|  int benchProbe(String value) => value.length;\n  // BENCH_API|' "$STORE"
  perl -0pi -e 's|  // BENCH_UNION|  const factory __U__.benchProbe(int amount) = __U__BenchProbe;\n  // BENCH_UNION|' "$UNION"
  u=$(grep -o 'sealed class U[0-9]*' "$UNION" | awk '{print $3}'); perl -pi -e "s/__U__/$u/g" "$UNION"
  timed semantic build || fail semantic
  new_gen=$(git ls-files -o --exclude-standard -- '*.g.dart' '*.freezed.dart' '*.mocks.dart')
  echo "  semantic generated diff: $({ git diff -- '*.g.dart' '*.freezed.dart' '*.mocks.dart'; printf '%s\n' "$new_gen" | while IFS= read -r f; do [ -n "$f" ] && printf '%s %s\n' "$(git hash-object "$f")" "$f"; done; } | git hash-object --stdin | cut -c1-16) ($(( $(git diff --name-only -- '*.g.dart' '*.freezed.dart' '*.mocks.dart' | wc -l) + $(printf '%s' "$new_gen" | grep -c .) )) files)"
  restore_checked; check
  ;;
*) echo "usage: $0 init|run"; exit 2;;
esac
"""


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("out")
    ap.add_argument("--scale", type=float, default=1.0, help="multiply all file counts (default 1.0)")
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--pure-dart", action="store_true", help="no Flutter dependency (package:test, riverpod)")
    ap.add_argument("--accelerator", metavar="SPEC",
                    help="also add build_runner_accelerator as a dev dependency: "
                         "a version constraint (e.g. ^0.21.0) or 'path:/path/to/checkout'")
    ap.add_argument("--exact", action="store_true",
                    help="pin the reference versions exactly (build_runner 2.16.1, analyzer 13.3.0, ...)")
    ap.add_argument("--no-git", action="store_true", help="do not initialise a git repository in app/")
    a = ap.parse_args()
    rng = random.Random(a.seed)
    PURE[0] = a.pure_dart
    ACCEL[0] = a.accelerator
    EXACT[0] = a.exact
    out = os.path.abspath(a.out)
    if a.scale < 0.05:
        raise SystemExit("--scale below 0.05 cannot host the bench scenarios; use --scale 0.05 or larger")
    for child in ("app", "synthetic_api", "synthetic_ui"):
        if os.path.exists(os.path.join(out, child)):
            raise SystemExit(f"{out}/{child} already exists")
    gen_api(f"{out}/synthetic_api", SHAPE, a.scale)
    gen_ui(f"{out}/synthetic_ui", SHAPE, a.scale, a.pure_dart)
    try:
        nodes, scenarios, hubs = build_graph(rng, SHAPE, a.scale, a.pure_dart)
    except BaseException:
        # Do not leave the sibling packages behind: they would block a
        # rerun at the existence check above.
        import shutil
        for child in ("synthetic_api", "synthetic_ui"):
            shutil.rmtree(f"{out}/{child}", ignore_errors=True)
            if os.path.exists(f"{out}/{child}"):
                print(f"warning: could not remove {out}/{child}; "
                      "delete it before rerunning", file=sys.stderr)
        raise
    gen_app(f"{out}/app", nodes, scenarios, a.pure_dart)
    libs = [n for n in nodes if n.path.startswith("lib/")]
    tests = [n for n in nodes if n.path.startswith("test/")]
    kinds = {}
    for n in nodes:
        kinds[n.kind] = kinds.get(n.kind, 0) + 1
    print(f"wrote {out}: {len(libs)} lib libraries, {len(tests)} test libraries, kinds {kinds}")
    print(f"scenarios: {json.dumps(scenarios)}")
    if not a.no_git:
        subprocess.run(["git", "init", "-q"], cwd=f"{out}/app", check=True)
        subprocess.run(["git", "add", "-A"], cwd=f"{out}/app", check=True)
        subprocess.run(["git", "-c", "user.name=bench", "-c", "user.email=bench@example.invalid",
                        "commit", "-qm", "synthetic sources"], cwd=f"{out}/app", check=True)


if __name__ == "__main__":
    main()
