use crate::builder::{BuildTo, BuilderDefinition};
use crate::graph::{ActionState, GraphState};
use crate::plan::BuildSpec;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

/// Overlay mutations since the last resolver reset. A single-worker reset can
/// forward these deltas so the worker refreshes only those assets in its
/// Analyzer filesystem instead of re-walking every source.
#[derive(Default)]
pub(super) struct ResolverChanges {
    resolver_updated: BTreeSet<String>,
    resolver_deleted: BTreeSet<String>,
    resolver_cache_updated: BTreeSet<String>,
    resolver_cache_deleted: BTreeSet<String>,
}

impl ResolverChanges {
    /// Whether a resolver reset has any source or artifact-tree delta to apply.
    pub(super) fn has_changes(&self) -> bool {
        !self.resolver_updated.is_empty()
            || !self.resolver_deleted.is_empty()
            || !self.resolver_cache_updated.is_empty()
            || !self.resolver_cache_deleted.is_empty()
    }

    pub(super) fn mark_updated(&mut self, build_to: BuildTo, asset: &str) {
        let (updated, deleted) = match build_to {
            BuildTo::Source => (&mut self.resolver_updated, &mut self.resolver_deleted),
            BuildTo::Cache => (
                &mut self.resolver_cache_updated,
                &mut self.resolver_cache_deleted,
            ),
        };
        deleted.remove(asset);
        if !updated.contains(asset) {
            updated.insert(asset.to_owned());
        }
    }

    pub(super) fn mark_deleted(&mut self, build_to: BuildTo, asset: &str) {
        let (updated, deleted) = match build_to {
            BuildTo::Source => (&mut self.resolver_updated, &mut self.resolver_deleted),
            BuildTo::Cache => (
                &mut self.resolver_cache_updated,
                &mut self.resolver_cache_deleted,
            ),
        };
        updated.remove(asset);
        if !deleted.contains(asset) {
            deleted.insert(asset.to_owned());
        }
    }

    pub(super) fn take_sets(
        &mut self,
    ) -> (
        BTreeSet<String>,
        BTreeSet<String>,
        BTreeSet<String>,
        BTreeSet<String>,
    ) {
        (
            std::mem::take(&mut self.resolver_updated),
            std::mem::take(&mut self.resolver_deleted),
            std::mem::take(&mut self.resolver_cache_updated),
            std::mem::take(&mut self.resolver_cache_deleted),
        )
    }

    /// Every asset whose bytes this reset changes or deletes.
    pub(super) fn changed_assets(&self) -> BTreeSet<String> {
        self.resolver_updated
            .iter()
            .chain(&self.resolver_deleted)
            .chain(&self.resolver_cache_updated)
            .chain(&self.resolver_cache_deleted)
            .cloned()
            .collect()
    }

    /// Clears deltas after a resolver reset or worker reinitialization consumes
    /// their baseline.
    pub(super) fn clear(&mut self) {
        self.resolver_updated.clear();
        self.resolver_deleted.clear();
        self.resolver_cache_updated.clear();
        self.resolver_cache_deleted.clear();
    }
}

/// In-memory output, deletion, graph, and resolver-reset state for one build
/// attempt. Staging changes here does not alter workspace files; callers must
/// reach `commit` only after every required action has succeeded.
pub(super) struct PendingTransaction {
    pub(super) source_edits: BTreeMap<String, SourceEdit>,
    // Immutable output allocations are shared with pending_outputs (and lazy
    // results); deleting an overlay entry only releases that entry's reference.
    pub(super) overlay: BTreeMap<String, Arc<[u8]>>,
    pub(super) deleted_overlay: BTreeSet<String>,
    // Assets that may need invalidation if deleted later in this attempt.
    pub(super) deleted_notify: BTreeSet<String>,
    pub(super) pending_outputs: BTreeMap<String, PendingOutput>,
    pub(super) pending_deletions: Vec<(BuildTo, String)>,
    pub(super) clean_artifact_tree: bool,
    pub(super) pending_actions: BTreeMap<String, ActionState>,
    pub(super) source_edit_evidence: BTreeMap<String, crate::shared_library::SourceEditEvidence>,
    pub(super) pending_stock_inputs: BTreeMap<String, Option<Vec<String>>>,
    pub(super) pending_stock_globs: BTreeMap<String, BTreeMap<String, Vec<String>>>,
    pub(super) deleted_actions: Vec<(String, ActionState)>,
    // Resolver walks can report edges independently of API fingerprints.
    pub(super) reported_deps: HashSet<String>,
    pub(super) resolver: ResolverChanges,
    // Visibility journal: a superset of the assets whose overlay /
    // deleted_overlay / deleted_notify membership may have changed since
    // the journal was enabled. The workspace scheduler uses it to skip
    // baseline revalidation when every candidate since a phase cache last
    // verified is hidden from that phase. Only the workspace scheduler
    // enables it; other execution paths leave it `None` and pay nothing.
    //
    // Invariant: every write to overlay / deleted_overlay / deleted_notify
    // that can happen while the journal is enabled must have its asset
    // recorded here first, at the entry of the function that owns the
    // mutation (`activate`, `record_build_result`,
    // `record_missing_primary_input`). A missing candidate would let a
    // stale baseline be reused, so adding a new write to those sets in
    // result recording requires extending the candidate collection too.
    pub(super) visibility_journal: Option<Vec<String>>,
}

/// Own the digest of the final staged bytes, shared by graph and publication.
pub(super) struct PendingOutput {
    pub(super) builder: Arc<BuilderDefinition>,
    pub(super) bytes: Arc<[u8]>,
    pub(super) digest: String,
}

impl PendingOutput {
    pub(super) fn new(builder: Arc<BuilderDefinition>, bytes: Arc<[u8]>) -> Self {
        let digest = crate::digest::digest_bytes(&bytes);
        Self {
            builder,
            bytes,
            digest,
        }
    }
}

pub(super) struct SourceEdit {
    pub(super) original: Arc<[u8]>,
    pub(super) updated: Arc<[u8]>,
}

impl PendingTransaction {
    pub(super) fn merge_dep_graph(
        &mut self,
        state: &mut GraphState,
        reports: BTreeMap<String, Vec<String>>,
    ) {
        self.reported_deps.extend(reports.keys().cloned());
        state.resolver_dep_graph.extend(reports);
    }

    pub(super) fn obligation_digest<'a>(
        &'a self,
        state: &'a GraphState,
        producer: &str,
        asset: &str,
    ) -> Option<&'a str> {
        let Some(record) = self.pending_actions.get(producer) else {
            // Every dirty or removed action masks all its recorded outputs
            // in deleted_notify at setup. The set only grows, including on
            // activation. An untouched eager owner keeps its committed bytes.
            let record = state.actions.get(producer)?;
            if record.status != "success"
                || !record.outputs.iter().any(|output| output == asset)
                || self.deleted_notify.contains(asset)
                || self.deleted_overlay.contains(asset)
                || self.pending_outputs.contains_key(asset)
                || self.overlay.contains_key(asset)
            {
                return None;
            }
            return record.output_digests.get(asset).map(String::as_str);
        };
        if record.status != "success"
            || !record.outputs.iter().any(|output| output == asset)
            || self.deleted_overlay.contains(asset)
        {
            return None;
        }
        let output = self.pending_outputs.get(asset)?;
        (record.output_digests.get(asset) == Some(&output.digest)).then_some(&output.digest)
    }

    fn mask_previous_outputs(&mut self, action: &ActionState) {
        self.deleted_overlay.extend(action.outputs.iter().cloned());
        self.deleted_notify.extend(action.outputs.iter().cloned());
    }

    /// Starts recording visibility journal candidates. Must be called
    /// before any scheduler mutation whose effect a baseline cache might
    /// later skip revalidating; the initial seeding in `new` happens
    /// before any cache exists, so it needs no candidates.
    pub(super) fn enable_visibility_journal(&mut self) {
        if self.visibility_journal.is_none() {
            self.visibility_journal = Some(Vec::new());
        }
    }

    fn record_visibility_candidates<'a>(&mut self, assets: impl IntoIterator<Item = &'a String>) {
        if let Some(journal) = self.visibility_journal.as_mut() {
            journal.extend(assets.into_iter().cloned());
        }
    }

    /// Records the candidate superset for recording one action's result
    /// (or its missing-primary skip): the declared outputs, any dynamic
    /// outputs/deletions in `additional`, and the action's previous
    /// outputs from both the graph and this transaction. Must run before
    /// `replace_action_outputs`, which discards the pending previous
    /// outputs. Duplicates are harmless; they only lengthen the scan.
    pub(super) fn record_action_visibility_candidates(
        &mut self,
        state: &GraphState,
        spec: &BuildSpec,
        additional: &[&str],
    ) {
        let Some(journal) = self.visibility_journal.as_mut() else {
            return;
        };
        journal.extend(spec.outputs.iter().cloned());
        journal.extend(additional.iter().map(|asset| (*asset).to_owned()));
        let key = spec.action_key();
        if let Some(previous) = state.actions.get(&key) {
            journal.extend(previous.outputs.iter().cloned());
        }
        if let Some(previous) = self.pending_actions.get(&key) {
            journal.extend(previous.outputs.iter().cloned());
        }
    }

    pub(super) fn activate(&mut self, state: &GraphState, spec: &BuildSpec) {
        if let Some(action) = state.actions.get(&spec.action_key()) {
            self.record_visibility_candidates(&action.outputs);
            self.mask_previous_outputs(action);
            for asset in &action.outputs {
                self.resolver
                    .mark_deleted(spec.instance.builder.build_to, asset);
            }
        }
    }

    pub(super) fn action<'a>(
        &'a self,
        key: &str,
        state: &'a GraphState,
    ) -> Option<&'a ActionState> {
        self.pending_actions
            .get(key)
            .or_else(|| state.actions.get(key))
    }

    /// An action result replaces its earlier staged outputs, including dynamic
    /// post-process outputs. Other actions' buffers remain untouched.
    pub(super) fn replace_action_outputs(&mut self, spec: &BuildSpec) {
        for asset in &spec.outputs {
            self.pending_outputs.remove(asset);
        }
        if let Some(previous) = self.pending_actions.get(&spec.action_key()) {
            for asset in &previous.outputs {
                self.pending_outputs.remove(asset);
                self.overlay.remove(asset);
                self.deleted_overlay.insert(asset.clone());
                self.deleted_notify.insert(asset.clone());
                self.resolver
                    .mark_deleted(spec.instance.builder.build_to, asset);
            }
        }
    }

    /// Check the observed source version and stage an edit with its original
    /// bytes retained for publication checks and undo recovery.
    pub(super) fn edit_source(
        &mut self,
        workspace: &crate::workspace::Workspace,
        asset: &str,
        original: &str,
        replacement: &str,
    ) -> std::io::Result<bool> {
        let current = self
            .overlay
            .get(asset)
            .cloned()
            .map(Ok)
            .unwrap_or_else(|| std::fs::read(workspace.path_for_asset(asset)?).map(Arc::from))?;
        if current.as_ref() != original.as_bytes() {
            return Err(std::io::Error::other(
                "shared-part source changed during the build; retry",
            ));
        }
        let bytes: Arc<[u8]> = Arc::from(replacement.as_bytes());
        if current == bytes {
            return Ok(false);
        }
        self.source_edits
            .entry(asset.to_owned())
            .and_modify(|edit| edit.updated = bytes.clone())
            .or_insert(SourceEdit {
                original: current,
                updated: bytes.clone(),
            });
        self.overlay.insert(asset.to_owned(), bytes);
        self.resolver.mark_updated(BuildTo::Source, asset);
        Ok(true)
    }

    /// Only invalidated lazy producers lose their staged output. Keep paths
    /// demandable; a logical deletion hint would suppress the producer RPC.
    pub(super) fn invalidate_optional_outputs(
        &mut self,
        specs: &[BuildSpec],
        keys: &BTreeSet<String>,
    ) {
        for spec in specs
            .iter()
            .filter(|spec| spec.instance.builder.is_optional && keys.contains(&spec.action_key()))
        {
            for output in &spec.outputs {
                self.pending_outputs.remove(output);
                self.overlay.remove(output);
                self.deleted_overlay.remove(output);
                self.resolver
                    .mark_deleted(spec.instance.builder.build_to, output);
            }
        }
    }

    /// Seeds logical deletions from outputs of dirty and removed actions.
    /// This hides stale bytes during the attempt without deleting them from
    /// disk; current results and filesystem mutations are staged separately.
    pub(super) fn new(
        dirty: &[BuildSpec],
        state: &GraphState,
        deleted_actions: Vec<(String, ActionState)>,
    ) -> Self {
        let mut transaction = Self {
            source_edits: BTreeMap::new(),
            overlay: BTreeMap::new(),
            deleted_notify: BTreeSet::new(),
            deleted_overlay: BTreeSet::new(),
            pending_outputs: BTreeMap::new(),
            pending_deletions: Vec::new(),
            clean_artifact_tree: state.config_digest.is_empty(),
            pending_actions: BTreeMap::new(),
            source_edit_evidence: BTreeMap::new(),
            pending_stock_inputs: BTreeMap::new(),
            pending_stock_globs: BTreeMap::new(),
            deleted_actions: Vec::new(),
            reported_deps: HashSet::new(),
            resolver: ResolverChanges::default(),
            visibility_journal: None,
        };
        for action in dirty
            .iter()
            .filter_map(|spec| state.actions.get(&spec.action_key()))
        {
            transaction.mask_previous_outputs(action);
        }
        for (_, action) in &deleted_actions {
            transaction.mask_previous_outputs(action);
        }
        transaction.deleted_actions = deleted_actions;
        transaction
    }
}
