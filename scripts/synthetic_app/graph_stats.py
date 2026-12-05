#!/usr/bin/env python3
"""Print import-graph shape statistics of a Dart package (lib/ + test/).

Usage: python3 graph_stats.py PACKAGE_DIR PACKAGE_NAME
Only structure is printed (counts and distributions), never file names.

Directives are scanned line by line, in both single- and double-quoted
form. This is a shape comparison tool, not a Dart parser: a conditional
import counts only its first (default) URI, and directive-shaped text
inside a string literal at the start of a line can be miscounted. Both
sides of a comparison use the same scan, so the statistics stay
comparable.
"""
import collections, os, re, statistics as st, sys

root, pkg = sys.argv[1], sys.argv[2]
files = {}
for top in ("lib", "test"):
    for dp, _, fn in os.walk(os.path.join(root, top)):
        for f in fn:
            if f.endswith(".dart") and not re.search(r"\.(g|freezed|mocks)\.dart$", f):
                p = os.path.relpath(os.path.join(dp, f), root)
                files[p] = open(os.path.join(root, p), errors="ignore").read()

DIRECTIVE = re.compile(r"""^(?:import|export) (?:'([^']+)'|"([^"]+)")""", re.M)
PART_G = re.compile(r"""^part (?:'[^']*\.g\.dart'|"[^"]*\.g\.dart");""", re.M)
PART_FZ = re.compile(r"""^part (?:'[^']*\.freezed\.dart'|"[^"]*\.freezed\.dart");""", re.M)
PKG_IMPORT = re.compile(r"""^import (?:'package:([a-z_0-9]+)/|"package:([a-z_0-9]+)/)""", re.M)


def uri_of(m):
    return m.group(1) if m.group(1) is not None else m.group(2)


G = {}
for p, s in files.items():
    if re.search(r"^part of", s, re.M):
        continue
    deps = set()
    for m in DIRECTIVE.finditer(s):
        u = uri_of(m)
        if u.startswith(f"package:{pkg}/"):
            t = os.path.normpath("lib/" + u[len(pkg) + 9:])
        elif not u.startswith(("package:", "dart:")):
            t = os.path.normpath(os.path.join(os.path.dirname(p), u))
        else:
            continue
        if t in files:
            deps.add(t)
    G[p] = deps
gen = {p for p in G if PART_G.search(files[p])}
fz = {p for p in G if PART_FZ.search(files[p])}
mocks = {p for p in G if re.search(r"@GenerateNiceMocks|@GenerateMocks", files[p])}
fanin = sorted(collections.Counter(d for p in G for d in G[p]).values(), reverse=True)
print(f"libraries {len(G)} (lib {sum(p.startswith('lib') for p in G)}, test {sum(p.startswith('test') for p in G)}), edges {sum(map(len, G.values()))}")
print(f"with .g.dart part {len(gen)}, with .freezed.dart part {len(fz)}, with mock annotations {len(mocks)}, part-of files {len(files) - len(G)}")
print(f"fan-in top {fanin[:8]}, >=50: {sum(x >= 50 for x in fanin)}, >=20: {sum(x >= 20 for x in fanin)}")
for t in ("lib", "test"):
    v = [len(G[p]) for p in G if p.startswith(t)]
    if not v:
        print(f"{t} local imports: no files")
        continue
    print(f"{t} local imports mean {st.mean(v):.1f} median {st.median(v)} p90 {sorted(v)[int(.9 * len(v))]} max {max(v)}")
def closure(p):
    seen, stack = set(), [p]
    while stack:
        for d in G.get(stack.pop(), ()):
            if d not in seen:
                seen.add(d); stack.append(d)
    return seen
cs = {p: closure(p) for p in G}
for t in ("lib", "test"):
    ps = [p for p in G if p.startswith(t)]
    if not ps:
        print(f"{t} closure: no files")
        continue
    v = [len(cs[p]) for p in ps]
    print(f"{t} closure mean {st.mean(v):.0f} median {st.median(v)}; reaching a .g.dart-part library {100 * sum(bool(cs[p] & gen) for p in ps) / len(ps):.0f}%")
order, seen = [], set()
for s0 in G:
    if s0 in seen:
        continue
    seen.add(s0); stack = [(s0, iter(G[s0]))]
    while stack:
        n, it = stack[-1]
        for d in it:
            if d not in seen:
                seen.add(d); stack.append((d, iter(G[d]))); break
        else:
            stack.pop(); order.append(n)
R = collections.defaultdict(set)
for p in G:
    for d in G[p]:
        R[d].add(p)
comp, sizes = set(), []
for s0 in reversed(order):
    if s0 in comp:
        continue
    c = [s0]; comp.add(s0); i = 0
    while i < len(c):
        for d in R[c[i]]:
            if d not in comp:
                comp.add(d); c.append(d)
        i += 1
    sizes.append(len(c))
print(f"largest SCCs {sorted(sizes, reverse=True)[:3]}")
lines = [s.count(chr(10)) for s in files.values()]
if lines:
    print(f"lines per file mean {st.mean(lines):.0f} median {st.median(lines)}")
else:
    print("lines per file: no files")
ext = collections.Counter(uri_of(m) for s in files.values() for m in PKG_IMPORT.finditer(s) if uri_of(m) != pkg)
print("external package importers (top 8):", ext.most_common(8))
