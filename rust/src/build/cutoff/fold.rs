use super::stability::fingerprint_bound;
use crate::graph::GraphState;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// The recorded fingerprints that are baseline evidence for this
/// build: a record counts only when it is bound to the previous
/// snapshot's bytes for that unit. A worker can learn a fingerprint
/// from content newer than the snapshot a watch build commits (an
/// edit that arrives mid-build), and such a record must never stand
/// in for the earlier content.
pub(super) fn bound_fingerprints(state: &GraphState) -> BTreeMap<String, String> {
    state
        .asset_fingerprints
        .iter()
        .filter(|(asset, _)| fingerprint_bound(state, asset))
        .map(|(asset, record)| (asset.clone(), record.fingerprint.clone()))
        .collect()
}

/// For each target set, the subset of `roots` that can reach any of
/// its targets over the dep graph. `reachable` is the forward closure
/// of `roots` over `graph`, supplied by the caller and shared across
/// calls; the reverse map is built once and shared by every target
/// set, which then walks the reverse graph from its own targets
/// within `reachable`.
pub(super) fn reverse_reachable_sets<'a, const N: usize>(
    graph: &GraphView<'a>,
    roots: &[&str],
    reachable: &HashSet<&'a str>,
    target_sets: [&BTreeSet<&str>; N],
) -> [BTreeSet<String>; N] {
    if target_sets.iter().all(|targets| targets.is_empty()) {
        return std::array::from_fn(|_| BTreeSet::new());
    }
    let mut reverse: HashMap<&str, Vec<&str>> = HashMap::new();
    for &asset in reachable {
        for dep in graph.deps(asset) {
            if reachable.contains(dep.as_str()) {
                reverse.entry(dep.as_str()).or_default().push(asset);
            }
        }
    }
    let root_set: BTreeSet<&str> = roots.iter().copied().collect();
    target_sets.map(|targets| {
        let mut reached_roots = BTreeSet::new();
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut stack: Vec<&str> = targets
            .iter()
            .copied()
            .filter(|target| reachable.contains(*target))
            .collect();
        for target in &stack {
            seen.insert(target);
        }
        while let Some(asset) = stack.pop() {
            if root_set.contains(asset) {
                reached_roots.insert(asset.to_owned());
            }
            if let Some(dependents) = reverse.get(asset) {
                for dependent in dependents {
                    if seen.insert(dependent) {
                        stack.push(dependent);
                    }
                }
            }
        }
        reached_roots
    })
}

/// The forward closure of `roots` over the dep graph, roots included.
pub(super) fn forward_closure<'a>(graph: &GraphView<'a>, roots: &[&'a str]) -> HashSet<&'a str> {
    let mut seen: HashSet<&'a str> = HashSet::with_capacity(roots.len());
    let mut stack: Vec<&'a str> = Vec::with_capacity(roots.len());
    for &root in roots {
        if seen.insert(root) {
            stack.push(root);
        }
    }
    while let Some(asset) = stack.pop() {
        for dep in graph.deps(asset) {
            let dep = dep.as_str();
            if seen.insert(dep) {
                stack.push(dep);
            }
        }
    }
    seen
}

/// A dep graph view: recorded edges with per-asset overrides applied.
#[derive(Clone, Copy)]
pub(super) struct GraphView<'a> {
    pub(super) base: &'a BTreeMap<String, Vec<String>>,
    pub(super) overrides: Option<&'a BTreeMap<String, Vec<String>>>,
}

impl<'a> GraphView<'a> {
    fn deps(&self, asset: &str) -> &'a [String] {
        self.overrides
            .and_then(|overrides| overrides.get(asset))
            .or_else(|| self.base.get(asset))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

/// Maximum bitset table size for [`UniverseReachability`]: 8,388,608
/// `u64` words (64 MiB). Larger graphs fall back to cached per-root
/// walks via [`Reachability::Cached`].
const MAX_REACHABILITY_BITSET_WORDS: usize = 8_388_608;

/// Precomputed reachability from every node in a [`GraphView`] to a
/// target universe, condensed by SCC and stored as one bitset per SCC.
///
/// Covers all graph keys and dependency targets so that any root
/// query matches `forward_closure` filtered to `universe`. A universe
/// asset outside the graph reaches only itself and is answered
/// without a bitset entry.
pub(super) struct UniverseReachability<'a> {
    universe: Vec<&'a str>,
    universe_set: &'a BTreeSet<String>,
    bitset_words: usize,
    scc_of: HashMap<&'a str, usize>,
    bitsets: Vec<u64>,
    /// Per-SCC OR of the row's words; zero marks a row that reaches no
    /// universe asset, so queries can skip unioning and scanning it.
    row_or: Vec<u64>,
}

impl<'a> UniverseReachability<'a> {
    pub(super) fn build(graph: &GraphView<'a>, universe: &'a BTreeSet<String>) -> Option<Self> {
        Self::build_with_word_limit(graph, universe, MAX_REACHABILITY_BITSET_WORDS)
    }

    pub(super) fn build_with_word_limit(
        graph: &GraphView<'a>,
        universe: &'a BTreeSet<String>,
        max_bitset_words: usize,
    ) -> Option<Self> {
        if universe.is_empty() {
            return Some(Self {
                universe: Vec::new(),
                universe_set: universe,
                bitset_words: 0,
                scc_of: HashMap::new(),
                bitsets: Vec::new(),
                row_or: Vec::new(),
            });
        }
        // The node set is the graph itself: every key and every dep
        // target. A universe asset outside the graph is not a node: no
        // root can reach it except itself, and `for_each_reachable`
        // answers that case directly. Only universe assets inside the
        // graph need a bit, which keeps the bitset table proportional
        // to the recorded graph rather than to the number of declared
        // outputs (the universe also carries every planned output,
        // most of which never appear in the resolver graph).
        let mut nodes: BTreeSet<&'a str> = graph
            .base
            .keys()
            .map(String::as_str)
            .chain(
                graph
                    .overrides
                    .into_iter()
                    .flat_map(|overrides| overrides.keys().map(String::as_str)),
            )
            .collect();
        for key in nodes.clone() {
            for dep in graph.deps(key) {
                nodes.insert(dep.as_str());
            }
        }
        let universe_assets: Vec<&'a str> = universe
            .iter()
            .map(String::as_str)
            .filter(|asset| nodes.contains(asset))
            .collect();
        let bitset_words = universe_assets.len().div_ceil(64);
        if nodes.len().saturating_mul(bitset_words) > max_bitset_words {
            return None;
        }
        let sccs =
            strongly_connected_components(nodes.iter().copied(), |node| graph.deps(node), |_| true);
        let node_count: usize = sccs.iter().map(Vec::len).sum();
        debug_assert_eq!(node_count, nodes.len());
        let universe_index: HashMap<&'a str, usize> = universe_assets
            .iter()
            .enumerate()
            .map(|(idx, &asset)| (asset, idx))
            .collect();
        let mut scc_of: HashMap<&'a str, usize> = HashMap::with_capacity(node_count);
        for (scc_id, members) in sccs.iter().enumerate() {
            for &member in members {
                scc_of.insert(member, scc_id);
            }
        }
        let mut bitsets = vec![0u64; sccs.len() * bitset_words];
        let mut dep_sccs: Vec<usize> = Vec::new();
        for (scc_id, members) in sccs.iter().enumerate() {
            let dst_start = scc_id * bitset_words;
            for &member in members {
                if let Some(&idx) = universe_index.get(member) {
                    bitsets[dst_start + (idx / 64)] |= 1u64 << (idx % 64);
                }
            }
            dep_sccs.clear();
            for &member in members {
                for dep in graph.deps(member) {
                    let dep_scc = scc_of[dep.as_str()];
                    if dep_scc != scc_id {
                        debug_assert!(dep_scc < scc_id);
                        dep_sccs.push(dep_scc);
                    }
                }
            }
            dep_sccs.sort_unstable();
            dep_sccs.dedup();
            if !dep_sccs.is_empty() {
                // Tarjan emits SCCs in reverse topological order, so
                // every `dep_scc < scc_id` lies strictly in `head` and
                // its bitset is already complete.
                let (head, tail) = bitsets.split_at_mut(dst_start);
                let dst = &mut tail[..bitset_words];
                for &dep_scc in &dep_sccs {
                    let src_start = dep_scc * bitset_words;
                    let src = &head[src_start..src_start + bitset_words];
                    for (d, &s) in dst.iter_mut().zip(src.iter()) {
                        *d |= s;
                    }
                }
            }
        }
        let row_or: Vec<u64> = bitsets
            .chunks(bitset_words.max(1))
            .map(|row| row.iter().fold(0u64, |acc, &word| acc | word))
            .collect();
        Some(Self {
            universe: universe_assets,
            universe_set: universe,
            bitset_words,
            scc_of,
            bitsets,
            row_or,
        })
    }

    /// Unions the reachable universe assets for `roots` into `scratch`
    /// and invokes `visit` for each reached asset. Indexed assets are
    /// visited in universe order; a root outside the graph that is
    /// itself in the universe is visited when it is queried, once per
    /// occurrence, so callers collect into a set rather than rely on
    /// visit order or uniqueness.
    pub(super) fn for_each_reachable<'r>(
        &self,
        roots: impl IntoIterator<Item = &'r str>,
        scratch: &mut Vec<u64>,
        mut visit: impl FnMut(&str),
    ) {
        // Scratch is zeroed lazily, on the first row that reaches a
        // universe asset; a query over empty rows only pays the direct
        // membership checks above.
        let mut any = false;
        for root in roots {
            let Some(&scc_id) = self.scc_of.get(root) else {
                // A root outside the graph has no recorded deps, so
                // its closure is itself alone.
                if self.universe_set.contains(root) {
                    visit(root);
                }
                continue;
            };
            if self.bitset_words == 0 || self.row_or[scc_id] == 0 {
                continue;
            }
            if !any {
                scratch.clear();
                scratch.resize(self.bitset_words, 0);
                any = true;
            }
            let start = scc_id * self.bitset_words;
            let src = &self.bitsets[start..start + self.bitset_words];
            for (d, &s) in scratch.iter_mut().zip(src.iter()) {
                *d |= s;
            }
        }
        if !any {
            return;
        }
        for (word_idx, &word) in scratch.iter().enumerate() {
            let mut bits = word;
            let base = word_idx * 64;
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                visit(self.universe[base + tz]);
                bits &= bits - 1;
            }
        }
    }
}

/// Upper bound on entries retained by the [`Reachability::Cached`]
/// fallback, counting each cached root plus its reachable members.
/// The fallback runs exactly when the graph is too large for the
/// bitset index, so an unbounded per-root cache could retain one
/// owned ID set per distinct candidate root for the whole assessment.
/// At the bound the cache is dropped and rebuilt from later queries;
/// a single root whose reachable set alone exceeds the bound is
/// answered from temporary storage and never retained.
const MAX_CACHED_REACHABLE_ENTRIES: usize = 1_048_576;

/// Reachability oracle over a recorded graph and target universe: uses
/// a precomputed [`UniverseReachability`] index with a reusable scratch
/// buffer, or falls back to caching per-root forward closures when the
/// bitset table would exceed the memory budget.
pub(super) enum Reachability<'a> {
    Indexed {
        index: UniverseReachability<'a>,
        scratch: Vec<u64>,
    },
    Cached {
        graph: GraphView<'a>,
        universe: &'a BTreeSet<String>,
        cache: BTreeMap<String, BTreeSet<String>>,
        cached_entries: usize,
        max_cached_entries: usize,
    },
}

impl<'a> Reachability<'a> {
    pub(super) fn build(graph: &GraphView<'a>, universe: &'a BTreeSet<String>) -> Self {
        match UniverseReachability::build(graph, universe) {
            Some(index) => {
                let scratch = vec![0u64; index.bitset_words];
                Self::Indexed { index, scratch }
            }
            None => Self::cached(graph, universe),
        }
    }

    #[cfg(test)]
    pub(super) fn build_with_word_limit(
        graph: &GraphView<'a>,
        universe: &'a BTreeSet<String>,
        max_bitset_words: usize,
    ) -> Self {
        match UniverseReachability::build_with_word_limit(graph, universe, max_bitset_words) {
            Some(index) => {
                let scratch = vec![0u64; index.bitset_words];
                Self::Indexed { index, scratch }
            }
            None => Self::cached(graph, universe),
        }
    }

    pub(super) fn cached(graph: &GraphView<'a>, universe: &'a BTreeSet<String>) -> Self {
        Self::cached_with_entry_limit(graph, universe, MAX_CACHED_REACHABLE_ENTRIES)
    }

    pub(super) fn cached_with_entry_limit(
        graph: &GraphView<'a>,
        universe: &'a BTreeSet<String>,
        max_cached_entries: usize,
    ) -> Self {
        Self::Cached {
            graph: *graph,
            universe,
            cache: BTreeMap::new(),
            cached_entries: 0,
            max_cached_entries,
        }
    }

    #[cfg(test)]
    pub(super) fn is_indexed(&self) -> bool {
        matches!(self, Self::Indexed { .. })
    }

    #[cfg(test)]
    pub(super) fn cached_entries(&self) -> Option<usize> {
        match self {
            Self::Indexed { .. } => None,
            Self::Cached { cached_entries, .. } => Some(*cached_entries),
        }
    }

    /// Invokes `visit` for every universe asset reachable from any root
    /// in `roots` over the recorded graph.
    pub(super) fn for_each_reachable<'r>(
        &mut self,
        roots: impl IntoIterator<Item = &'r str>,
        mut visit: impl FnMut(&str),
    ) {
        match self {
            Self::Indexed { index, scratch } => {
                index.for_each_reachable(roots, scratch, visit);
            }
            Self::Cached {
                graph,
                universe,
                cache,
                cached_entries,
                max_cached_entries,
            } => {
                for root in roots {
                    if let Some(members) = cache.get(root) {
                        for asset in members {
                            visit(asset.as_str());
                        }
                        continue;
                    }
                    let members: BTreeSet<String> = forward_closure(graph, &[root])
                        .into_iter()
                        .filter(|asset| universe.contains(*asset))
                        .map(str::to_owned)
                        .collect();
                    for asset in &members {
                        visit(asset.as_str());
                    }
                    let entries = members.len() + 1;
                    if entries > *max_cached_entries {
                        continue;
                    }
                    if *cached_entries + entries > *max_cached_entries {
                        cache.clear();
                        *cached_entries = 0;
                    }
                    *cached_entries += entries;
                    cache.insert(root.to_owned(), members);
                }
            }
        }
    }
}

/// A fingerprint view: recorded fingerprints with overrides applied.
pub(super) struct FingerprintView<'a> {
    pub(super) base: &'a BTreeMap<String, String>,
    pub(super) overrides: Option<&'a BTreeMap<String, String>>,
}

impl FingerprintView<'_> {
    fn get(&self, asset: &str) -> Option<&str> {
        self.overrides
            .and_then(|overrides| overrides.get(asset))
            .or_else(|| self.base.get(asset))
            .map(String::as_str)
    }
}

/// Folds effective signatures for `roots`: for each root, the hash of
/// its SCC's member fingerprints and the folds of the SCCs it depends
/// on, seeded with `seed`. Returns `None` when any unit in the
/// reachable subgraph has no fingerprint.
#[cfg(test)]
pub(super) fn fold_all(
    roots: &[String],
    graph: &GraphView<'_>,
    fingerprints: &FingerprintView<'_>,
    seed: &str,
) -> Option<BTreeMap<String, String>> {
    let root_refs: Vec<&str> = roots.iter().map(String::as_str).collect();
    let reachable = forward_closure(graph, &root_refs);
    let folds = fold_map(&reachable, graph, fingerprints, seed);
    let mut result = BTreeMap::new();
    for root in roots {
        result.insert(root.clone(), folds.get(root.as_str())?.clone());
    }
    Some(result)
}

/// Computes the effective-signature fold of every unit in `reachable`
/// (the forward closure of the candidates' roots over `graph`,
/// supplied by the caller) whose fold is determined. A unit's fold
/// needs its own fingerprint and the folds of all its dependencies,
/// so a unit with no fingerprint, and everything depending on it, is
/// absent from the result. Folds are per-unit values, so one
/// computation serves every candidate that shares the dependency
/// tree.
/// Iterative Tarjan SCC in reverse topological order (dependencies first).
pub(super) fn strongly_connected_components<'a>(
    nodes: impl IntoIterator<Item = &'a str>,
    mut neighbors: impl FnMut(&'a str) -> &'a [String],
    mut include: impl FnMut(&'a str) -> bool,
) -> Vec<Vec<&'a str>> {
    let mut index_of: HashMap<&'a str, usize> = HashMap::new();
    let mut lowlink: HashMap<&'a str, usize> = HashMap::new();
    let mut on_stack: BTreeSet<&'a str> = BTreeSet::new();
    let mut tarjan_stack: Vec<&'a str> = Vec::new();
    let mut next_index = 0usize;
    let mut sccs: Vec<Vec<&'a str>> = Vec::new();
    for root in nodes {
        if index_of.contains_key(root) {
            continue;
        }
        let mut frames: Vec<(&'a str, usize)> = vec![(root, 0)];
        index_of.insert(root, next_index);
        lowlink.insert(root, next_index);
        next_index += 1;
        tarjan_stack.push(root);
        on_stack.insert(root);
        while let Some(&(node, child)) = frames.last() {
            let deps = neighbors(node);
            if child < deps.len() {
                frames.last_mut().expect("frame exists").1 += 1;
                let dep = deps[child].as_str();
                if !include(dep) {
                    continue;
                }
                if !index_of.contains_key(dep) {
                    index_of.insert(dep, next_index);
                    lowlink.insert(dep, next_index);
                    next_index += 1;
                    tarjan_stack.push(dep);
                    on_stack.insert(dep);
                    frames.push((dep, 0));
                } else if on_stack.contains(dep) {
                    let dep_index = index_of[dep];
                    let low = lowlink.get_mut(node).expect("node indexed");
                    *low = (*low).min(dep_index);
                }
            } else {
                frames.pop();
                if let Some(&(parent, _)) = frames.last() {
                    let node_low = lowlink[node];
                    let parent_low = lowlink.get_mut(parent).expect("parent indexed");
                    *parent_low = (*parent_low).min(node_low);
                }
                if lowlink[node] == index_of[node] {
                    let mut scc = Vec::new();
                    loop {
                        let member = tarjan_stack.pop().expect("SCC member on stack");
                        on_stack.remove(member);
                        scc.push(member);
                        if member == node {
                            break;
                        }
                    }
                    sccs.push(scc);
                }
            }
        }
    }
    sccs
}

pub(super) fn fold_map<'a>(
    reachable: &HashSet<&'a str>,
    graph: &GraphView<'a>,
    fingerprints: &FingerprintView<'_>,
    seed: &str,
) -> BTreeMap<String, String> {
    let sccs = strongly_connected_components(
        reachable.iter().copied(),
        |node| graph.deps(node),
        |dep| reachable.contains(dep),
    );
    let mut scc_fold: HashMap<&str, String> = HashMap::new();
    for mut members in sccs {
        members.sort_unstable();
        let mut external: BTreeMap<&str, &str> = BTreeMap::new();
        let mut computable = true;
        for member in &members {
            for dep in graph.deps(member) {
                let dep = dep.as_str();
                // `members` is sorted above; a linear scan per edge
                // would make folding a large import cycle quadratic.
                if members.binary_search(&dep).is_err() {
                    match scc_fold.get(dep) {
                        Some(fold) => {
                            external.insert(dep, fold);
                        }
                        None => computable = false,
                    }
                }
            }
        }
        if !computable
            || members
                .iter()
                .any(|member| fingerprints.get(member).is_none())
        {
            continue;
        }
        let mut hasher = blake3::Hasher::new();
        hash_field(&mut hasher, seed);
        for member in &members {
            hash_field(&mut hasher, member);
            hash_field(
                &mut hasher,
                fingerprints.get(member).expect("checked computable"),
            );
        }
        for (dep, fold) in &external {
            hash_field(&mut hasher, dep);
            hash_field(&mut hasher, fold);
        }
        let fold = hasher.finalize().to_hex().to_string();
        for member in &members {
            scc_fold.insert(member, fold.clone());
        }
    }
    scc_fold
        .into_iter()
        .map(|(asset, fold)| (asset.to_owned(), fold))
        .collect()
}

fn hash_field(hasher: &mut blake3::Hasher, value: &str) {
    hasher.update(&(value.len() as u32).to_be_bytes());
    hasher.update(value.as_bytes());
}
