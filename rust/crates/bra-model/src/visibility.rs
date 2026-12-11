use crate::builder::{BuildTo, BuilderKind, RustBuildConfig};
use crate::graph::GraphState;
use crate::plan::BuildSpec;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

/// The logical asset view exposed to a worker during one build.
///
/// An asset's phase visibility and its on-disk location are independent
/// properties. A cache output can be visible to a later phase even though it
/// is never written at the package path, and a stale output can remain on
/// disk while being hidden by the transaction overlay.
#[derive(Clone)]
pub struct AssetVisibility {
    /// Identity of this visibility view, unique per `from_specs` build
    /// (0 for the empty default). Clones share it. Lets connection state
    /// tell whether a memoized hint belongs to the current build's view.
    id: u64,
    locations: BTreeMap<String, BuildTo>,
    normal_output_phases: BTreeMap<u32, BTreeSet<String>>,
    post_process_outputs: BTreeSet<String>,
    /// Memoized [`Self::blocked_assets`] results. The list is a pure
    /// function of this visibility plus (phase, kind, deleted), and the
    /// same inputs recur for nearly every batch, so rebuilding or
    /// stream-comparing the full list per batch is pure recomputation.
    /// Shared across clones; entries are bounded and simply dropped when
    /// the bound is reached.
    blocked_cache: Arc<Mutex<BlockedAssetsMemo>>,
}

/// Memoized blocked-assets lists by canonical (phase, kind), each with the
/// deleted overlays seen for it. Variants per phase are few, so lookup
/// compares deleted sets directly instead of cloning and hashing a set that
/// can hold tens of thousands of assets on every call.
type BlockedAssetsMemo = HashMap<(u32, BuilderKind), Vec<(BTreeSet<String>, Arc<Vec<String>>)>>;

impl Default for AssetVisibility {
    fn default() -> Self {
        Self {
            id: 0,
            locations: BTreeMap::new(),
            normal_output_phases: BTreeMap::new(),
            post_process_outputs: BTreeSet::new(),
            blocked_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl std::fmt::Debug for AssetVisibility {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AssetVisibility")
            .field("locations", &self.locations)
            .field("normal_output_phases", &self.normal_output_phases)
            .field("post_process_outputs", &self.post_process_outputs)
            .finish_non_exhaustive()
    }
}

impl PartialEq for AssetVisibility {
    fn eq(&self, other: &Self) -> bool {
        self.locations == other.locations
            && self.normal_output_phases == other.normal_output_phases
            && self.post_process_outputs == other.post_process_outputs
    }
}

impl Eq for AssetVisibility {}

impl AssetVisibility {
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Builds the visibility index for the current action plan and restores
    /// the physical location of post-process outputs from the previous graph.
    pub fn from_specs(specs: &[BuildSpec], state: &GraphState, config: &RustBuildConfig) -> Self {
        let mut visibility = Self::default();

        // The current plan is authoritative for normal outputs. State is
        // still needed for post-process outputs because those outputs are
        // dynamic and therefore do not appear in BuildSpec.outputs.
        for spec in specs {
            for output in &spec.outputs {
                visibility
                    .locations
                    .insert(output.clone(), spec.instance.builder.build_to);
                match spec.instance.builder.kind {
                    BuilderKind::Normal => {
                        visibility
                            .normal_output_phases
                            .entry(spec.instance.phase)
                            .or_default()
                            .insert(output.clone());
                    }
                    BuilderKind::PostProcess => {
                        visibility.post_process_outputs.insert(output.clone());
                    }
                }
            }
        }

        for action in state.actions.values() {
            let Some(builder) = config.definition(&action.builder) else {
                continue;
            };
            for output in &action.outputs {
                // Do not overwrite a location already determined by the
                // current plan. This matters when a builder changed its
                // build_to setting and the old graph is being invalidated.
                visibility
                    .locations
                    .entry(output.clone())
                    .or_insert(builder.build_to);
                if builder.kind == BuilderKind::PostProcess {
                    visibility.post_process_outputs.insert(output.clone());
                }
            }
        }

        // A shared part evolves after each contributing phase. Its final
        // graph owner does not hide earlier contributions from later phases.
        let mut shared = BTreeMap::<String, u32>::new();
        for spec in specs
            .iter()
            .filter(|spec| spec.instance.builder.adds_to_library)
        {
            if let Some(id) = crate::shared_library::part_id(&spec.input) {
                shared
                    .entry(id)
                    .and_modify(|phase| *phase = (*phase).min(spec.instance.phase))
                    .or_insert(spec.instance.phase);
            }
        }
        for (asset, first_phase) in shared {
            visibility.locations.insert(asset.clone(), BuildTo::Source);
            for outputs in visibility.normal_output_phases.values_mut() {
                outputs.remove(&asset);
            }
            visibility
                .normal_output_phases
                .entry(first_phase)
                .or_default()
                .insert(asset);
        }
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        visibility.id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        visibility
    }

    pub fn summary(&self) -> (usize, usize, usize) {
        let normal_phase_outputs = self.normal_output_phases.values().map(BTreeSet::len).sum();
        (
            self.locations.len(),
            normal_phase_outputs,
            self.post_process_outputs.len(),
        )
    }

    pub fn location(&self, asset: &str) -> Option<BuildTo> {
        self.locations.get(asset).copied()
    }

    pub fn generated_assets<'a>(
        &'a self,
        package: &'a str,
        pattern: &'a str,
    ) -> impl Iterator<Item = &'a String> {
        bra_core::glob::glob_candidates(&self.locations, package, pattern)
            .filter(move |asset| bra_core::glob::asset_matches_glob(asset, package, pattern))
    }

    /// Returns the logical assets hidden from an action at [phase].
    pub fn blocked_assets(
        &self,
        phase: u32,
        kind: BuilderKind,
        deleted: &BTreeSet<String>,
    ) -> Vec<String> {
        let mut blocked = deleted.clone();
        blocked.extend(self.post_process_outputs.iter().cloned());
        if kind == BuilderKind::Normal {
            for assets in self
                .normal_output_phases
                .range(phase..)
                .map(|(_, assets)| assets)
            {
                blocked.extend(assets.iter().cloned());
            }
        }
        blocked.into_iter().collect()
    }

    /// [`Self::blocked_assets`], memoized per (phase, kind, deleted).
    /// Repeated calls with equal inputs return the same `Arc`, so callers
    /// can detect an unchanged list by pointer identity. Inputs that
    /// cannot change the list share a key: post-process blocking ignores
    /// the phase, a normal phase past the last output blocks the same
    /// assets as post-process, and phases without outputs block the same
    /// assets as the next phase with outputs.
    pub fn blocked_assets_cached(
        &self,
        phase: u32,
        kind: BuilderKind,
        deleted: &BTreeSet<String>,
    ) -> Arc<Vec<String>> {
        let (phase, kind) = match kind {
            BuilderKind::PostProcess => (0, kind),
            BuilderKind::Normal => match self.normal_output_phases.range(phase..).next() {
                Some((&next, _)) => (next, kind),
                None => (0, BuilderKind::PostProcess),
            },
        };
        if let Some(cached) = self
            .blocked_cache
            .lock()
            .unwrap()
            .get(&(phase, kind))
            .and_then(|variants| {
                variants
                    .iter()
                    .find(|(seen, _)| seen == deleted)
                    .map(|(_, list)| Arc::clone(list))
            })
        {
            return cached;
        }
        // Compute outside the lock; a racing caller may insert first, in
        // which case its list wins so identity stays stable.
        let computed = if deleted.is_empty() {
            Arc::new(self.blocked_assets(phase, kind, deleted))
        } else {
            // Merge the deleted overlay into the memoized base list
            // instead of rebuilding the union through a set.
            let base = self.blocked_assets_cached(phase, kind, &BTreeSet::new());
            if deleted
                .iter()
                .all(|asset| base.binary_search(asset).is_ok())
            {
                // Every deleted asset was already blocked; share the base
                // allocation so identity still detects an unchanged hint.
                base
            } else {
                let mut merged = Vec::with_capacity(base.len() + deleted.len());
                let mut base_iter = base.iter().peekable();
                let mut deleted_iter = deleted.iter().peekable();
                let mut added = false;
                loop {
                    match (base_iter.peek(), deleted_iter.peek()) {
                        (Some(base_asset), Some(deleted_asset)) => {
                            match base_asset.cmp(deleted_asset) {
                                std::cmp::Ordering::Less => {
                                    merged.push((*base_asset).clone());
                                    base_iter.next();
                                }
                                std::cmp::Ordering::Greater => {
                                    merged.push((*deleted_asset).clone());
                                    deleted_iter.next();
                                    added = true;
                                }
                                std::cmp::Ordering::Equal => {
                                    merged.push((*base_asset).clone());
                                    base_iter.next();
                                    deleted_iter.next();
                                }
                            }
                        }
                        (Some(_), None) => {
                            merged.extend(base_iter.cloned());
                            break;
                        }
                        (None, Some(_)) => {
                            added = true;
                            merged.extend(deleted_iter.cloned());
                            break;
                        }
                        (None, None) => break,
                    }
                }
                debug_assert!(added);
                Arc::new(merged)
            }
        };
        let mut cache = self.blocked_cache.lock().unwrap();
        if let Some(cached) = cache.get(&(phase, kind)).and_then(|variants| {
            variants
                .iter()
                .find(|(seen, _)| seen == deleted)
                .map(|(_, list)| Arc::clone(list))
        }) {
            return cached;
        }
        if cache.values().map(Vec::len).sum::<usize>() >= 64 {
            cache.clear();
        }
        cache
            .entry((phase, kind))
            .or_default()
            .push((deleted.clone(), Arc::clone(&computed)));
        computed
    }

    /// Checks that the list [`Self::blocked_assets`] would produce equals
    /// `expected`, without rebuilding the list or cloning asset strings:
    /// streams the merged, deduplicated union in sorted order and compares
    /// element by element, stopping at the first difference. The only
    /// allocations are the merge bookkeeping, proportional to the number of
    /// source sets rather than the number of assets. Lets the batch
    /// dispatcher verify a reuse candidate cheaply.
    pub fn blocked_assets_eq(
        &self,
        phase: u32,
        kind: BuilderKind,
        deleted: &BTreeSet<String>,
        expected: &[String],
    ) -> bool {
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;

        let mut streams: Vec<std::collections::btree_set::Iter<'_, String>> =
            vec![deleted.iter(), self.post_process_outputs.iter()];
        if kind == BuilderKind::Normal {
            streams.extend(
                self.normal_output_phases
                    .range(phase..)
                    .map(|(_, assets)| assets.iter()),
            );
        }
        let mut heap = BinaryHeap::new();
        for (index, stream) in streams.iter_mut().enumerate() {
            if let Some(value) = stream.next() {
                heap.push(Reverse((value, index)));
            }
        }
        let mut expected = expected.iter();
        let mut last: Option<&str> = None;
        while let Some(Reverse((value, index))) = heap.pop() {
            if let Some(next) = streams[index].next() {
                heap.push(Reverse((next, index)));
            }
            if last == Some(value.as_str()) {
                continue;
            }
            last = Some(value.as_str());
            match expected.next() {
                Some(candidate) if candidate == value => {}
                _ => return false,
            }
        }
        expected.next().is_none()
    }

    pub fn is_blocked(
        &self,
        asset: &str,
        phase: u32,
        kind: BuilderKind,
        deleted: &BTreeSet<String>,
    ) -> bool {
        if bra_core::placeholders::is_placeholder_asset(asset)
            || deleted.contains(asset)
            || self.post_process_outputs.contains(asset)
        {
            return true;
        }
        kind == BuilderKind::Normal
            && self
                .normal_output_phases
                .range(phase..)
                .any(|(_, assets)| assets.contains(asset))
    }
}

#[cfg(test)]
mod tests {
    use super::AssetVisibility;
    use crate::builder::{
        BuildTo, BuilderDefinition, BuilderExtension, BuilderKind, RustBuildConfig,
    };
    use crate::graph::GraphState;
    use crate::plan::{BuildAction, BuildSpec, BuilderInstance};
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;

    fn spec(id: &str, phase: u32, build_to: BuildTo, output: &str) -> BuildSpec {
        Arc::new(BuildAction {
            instance: Arc::new(BuilderInstance {
                builder: Arc::new(BuilderDefinition {
                    adds_to_library: false,
                    id: id.to_owned(),
                    kind: BuilderKind::Normal,
                    extensions: vec![BuilderExtension {
                        input_suffix: ".txt".to_owned(),
                        input_match: crate::builder::InputMatch::Suffix,
                        input_is_anchored: false,
                        output_suffixes: vec![".out".to_owned()],
                    }],
                    post_process_input_extensions: Vec::new(),
                    build_to,
                    phase,
                    is_optional: false,
                    output_is_optional: false,
                    required_input_suffixes: Vec::new(),
                    excluded_input_suffixes: Vec::new(),
                    applies_builder: None,
                    triggers: Vec::new(),
                }),
                target: "app:app".to_owned(),
                package: "app".to_owned(),
                is_root: true,
                phase,
                instance_key: id.to_owned(),
                options: serde_json::Map::new(),
                part_directive_suffix: None,
                api_cutoff: false,
            }),
            input: "app|lib/input.txt".to_owned(),
            outputs: vec![output.to_owned()],
        })
    }

    #[test]
    fn phase_visibility_and_location_are_independent() {
        let specs = vec![
            spec("app:cache", 0, BuildTo::Cache, "app|lib/input.cache"),
            spec("app:source", 1, BuildTo::Source, "app|lib/input.source"),
        ];
        let config = RustBuildConfig {
            asset_sources: None,
            builders: Vec::new(),
            worker_entrypoint: None,
            manifest_signature: None,
            trigger_digest: None,
            definitions: BTreeMap::new(),
        };
        let empty = BTreeSet::new();
        let visibility = AssetVisibility::from_specs(&specs, &GraphState::default(), &config);

        assert_eq!(
            visibility.location("app|lib/input.cache"),
            Some(BuildTo::Cache)
        );
        assert_eq!(
            visibility.location("app|lib/input.source"),
            Some(BuildTo::Source)
        );
        assert!(visibility.is_blocked("app|lib/input.cache", 0, BuilderKind::Normal, &empty,));
        assert!(!visibility.is_blocked("app|lib/input.cache", 1, BuilderKind::Normal, &empty,));
        assert!(visibility.is_blocked("app|lib/input.source", 1, BuilderKind::Normal, &empty,));
        assert_eq!(
            visibility.blocked_assets(0, BuilderKind::Normal, &empty),
            vec![
                "app|lib/input.cache".to_owned(),
                "app|lib/input.source".to_owned(),
            ]
        );
        assert_eq!(
            visibility.blocked_assets(1, BuilderKind::Normal, &empty),
            vec!["app|lib/input.source".to_owned()]
        );
    }

    #[test]
    fn blocked_assets_eq_matches_the_materialized_list() {
        let specs = vec![
            spec("app:cache", 0, BuildTo::Cache, "app|lib/input.cache"),
            spec("app:source", 1, BuildTo::Source, "app|lib/input.source"),
            spec("app:late", 2, BuildTo::Source, "app|lib/late.source"),
        ];
        let config = RustBuildConfig {
            asset_sources: None,
            builders: Vec::new(),
            worker_entrypoint: None,
            manifest_signature: None,
            trigger_digest: None,
            definitions: BTreeMap::new(),
        };
        let visibility = AssetVisibility::from_specs(&specs, &GraphState::default(), &config);
        // The deleted overlay overlaps a phase output (deduplication) and
        // adds an asset of its own.
        let deleted: BTreeSet<String> = [
            "app|lib/deleted.dart".to_owned(),
            "app|lib/input.source".to_owned(),
        ]
        .into_iter()
        .collect();

        for (phase, kind) in [
            (0, BuilderKind::Normal),
            (1, BuilderKind::Normal),
            (2, BuilderKind::Normal),
            (3, BuilderKind::Normal),
            (0, BuilderKind::PostProcess),
        ] {
            let mut expected = visibility.blocked_assets(phase, kind, &deleted);
            assert!(
                visibility.blocked_assets_eq(phase, kind, &deleted, &expected),
                "exact list must match at phase {phase} {kind:?}",
            );
            let mut shortened = expected.clone();
            shortened.pop();
            assert!(
                !visibility.blocked_assets_eq(phase, kind, &deleted, &shortened),
                "missing element must not match at phase {phase} {kind:?}",
            );
            let mut extended = expected.clone();
            extended.push("app|lib/zzz.dart".to_owned());
            assert!(
                !visibility.blocked_assets_eq(phase, kind, &deleted, &extended),
                "extra element must not match at phase {phase} {kind:?}",
            );
            if let Some(first) = expected.first_mut() {
                *first = "app|lib/aaa.dart".to_owned();
                assert!(
                    !visibility.blocked_assets_eq(phase, kind, &deleted, &expected),
                    "changed element must not match at phase {phase} {kind:?}",
                );
            }
        }

        // A different deleted overlay changes the list even at the same phase.
        let expected = visibility.blocked_assets(0, BuilderKind::Normal, &deleted);
        assert!(!visibility.blocked_assets_eq(0, BuilderKind::Normal, &BTreeSet::new(), &expected));
    }

    #[test]
    fn blocked_assets_cached_shares_lists_per_input() {
        let specs = vec![
            spec("app:cache", 0, BuildTo::Cache, "app|lib/input.cache"),
            spec("app:source", 1, BuildTo::Source, "app|lib/input.source"),
        ];
        let config = RustBuildConfig {
            asset_sources: None,
            builders: Vec::new(),
            worker_entrypoint: None,
            manifest_signature: None,
            trigger_digest: None,
            definitions: BTreeMap::new(),
        };
        let visibility = AssetVisibility::from_specs(&specs, &GraphState::default(), &config);
        let empty = BTreeSet::new();
        let deleted: BTreeSet<String> = ["app|lib/deleted.dart".to_owned()].into_iter().collect();

        let first = visibility.blocked_assets_cached(0, BuilderKind::Normal, &empty);
        let again = visibility.blocked_assets_cached(0, BuilderKind::Normal, &empty);
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(
            *first,
            visibility.blocked_assets(0, BuilderKind::Normal, &empty)
        );

        // Different phase, kind, or deleted overlay is a different list.
        for other in [
            visibility.blocked_assets_cached(1, BuilderKind::Normal, &empty),
            visibility.blocked_assets_cached(0, BuilderKind::PostProcess, &empty),
            visibility.blocked_assets_cached(0, BuilderKind::Normal, &deleted),
        ] {
            assert!(!Arc::ptr_eq(&first, &other));
        }
        assert_eq!(
            *visibility.blocked_assets_cached(0, BuilderKind::Normal, &deleted),
            visibility.blocked_assets(0, BuilderKind::Normal, &deleted)
        );

        // Clones share the cache, so identity survives cloning.
        let cloned = visibility.clone();
        assert!(Arc::ptr_eq(
            &first,
            &cloned.blocked_assets_cached(0, BuilderKind::Normal, &empty)
        ));
    }
}
