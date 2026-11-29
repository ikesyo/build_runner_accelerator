//! Bounded workspace leases with one package context per resident process.
use super::client::WorkerClient;
use super::overlay_blob::OverlayBlob;
use super::request::BuildRequest;
use crate::builder::BuildTo;
use crate::protocol::BuildResult;
use crate::visibility::AssetVisibility;
use crate::worker_kernel::{WorkerArtifact, resolve_worker_artifact};
use crate::workspace::Workspace;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, OnceLock, Weak, mpsc};
use std::time::{Duration, Instant};

/// A complete baseline of the phase-visible asset view. Assets already hidden
/// by the phase guard need not be transported or invalidate a resident view.
pub(crate) struct WorkspaceBaseline {
    overlay: BTreeMap<String, Arc<[u8]>>,
    deleted: BTreeSet<String>,
    updated_sources: Value,
    deleted_sources: Value,
    updated_cache: Value,
    deleted_cache: Value,
    deleted_notify: BTreeSet<String>,
    blob: OverlayBlob,
}

impl WorkspaceBaseline {
    pub(crate) fn matches(
        &self,
        overlay: &BTreeMap<String, Arc<[u8]>>,
        deleted: &BTreeSet<String>,
        deleted_notify: &BTreeSet<String>,
        hidden: &BTreeSet<String>,
    ) -> bool {
        overlay
            .iter()
            .filter(|(asset, _)| !hidden.contains(*asset))
            .eq(self.overlay.iter())
            && deleted
                .iter()
                .filter(|asset| !hidden.contains(*asset))
                .eq(self.deleted.iter())
            && self
                .deleted
                .intersection(deleted_notify)
                .eq(self.deleted_notify.iter())
    }

    fn is_empty(&self) -> bool {
        self.overlay.is_empty() && self.deleted.is_empty()
    }

    pub(crate) fn new(
        workspace: &Workspace,
        overlay: &BTreeMap<String, Arc<[u8]>>,
        deleted: &BTreeSet<String>,
        deleted_notify: &BTreeSet<String>,
        visibility: &AssetVisibility,
        hidden: &BTreeSet<String>,
    ) -> io::Result<Arc<Self>> {
        // Rust and Dart still receive the full phase guard on each batch.
        // Keep logical deletions not covered by it, including removed outputs
        // absent from the current plan and visible post-process cleanup.
        let overlay = overlay
            .iter()
            .filter(|(asset, _)| !hidden.contains(*asset))
            .map(|(asset, bytes)| (asset.clone(), Arc::clone(bytes)))
            .collect::<BTreeMap<_, _>>();
        let deleted = deleted
            .iter()
            .filter(|asset| !hidden.contains(*asset))
            .cloned()
            .collect::<BTreeSet<_>>();
        let (sources, cache): (BTreeSet<_>, BTreeSet<_>) = overlay
            .keys()
            .cloned()
            .partition(|asset| visibility.location(asset) != Some(BuildTo::Cache));
        // Only notify the resolver of deletions that may invalidate prior bytes.
        let deleted_notify: BTreeSet<_> = deleted.intersection(deleted_notify).cloned().collect();
        let (source_deletes, cache_deletes): (Vec<_>, Vec<_>) = deleted_notify
            .iter()
            .partition(|asset| visibility.location(asset) != Some(BuildTo::Cache));
        let blob = OverlayBlob::create(
            &workspace.root,
            &overlay,
            &overlay.keys().cloned().collect(),
        )?;
        Ok(Arc::new(Self {
            overlay,
            deleted,
            updated_sources: json!(sources),
            deleted_sources: json!(source_deletes),
            updated_cache: json!(cache),
            deleted_cache: json!(cache_deletes),
            deleted_notify,
            blob,
        }))
    }
}

pub(crate) struct WorkspaceLease {
    pub(crate) trace_context: Option<opentelemetry::Context>,
    pub(crate) queued: Option<std::time::Instant>,
    pub(crate) application: usize,
    pub(crate) package: String,
    pub(crate) requests: Arc<Vec<BuildRequest>>,
    pub(crate) range: Range<usize>,
    pub(crate) baseline: Arc<WorkspaceBaseline>,
}

pub(crate) struct WorkspaceCompletion {
    pub(crate) worker: usize,
    pub(crate) application: usize,
    pub(crate) range: Range<usize>,
    pub(crate) results: io::Result<Vec<BuildResult>>,
    pub(crate) dep_graph: BTreeMap<String, Vec<String>>,
    pub(crate) api_fingerprints: BTreeMap<String, Option<crate::protocol::ApiFingerprintRecord>>,
    pub(crate) elapsed: Duration,
}

pub(crate) struct WorkspaceDispatch {
    pub(super) leases: Vec<mpsc::SyncSender<WorkspaceLease>>,
    pub(super) completions: mpsc::Receiver<WorkspaceCompletion>,
}

impl WorkspaceDispatch {
    pub(crate) fn worker_count(&self) -> usize {
        self.leases.len()
    }

    pub(crate) fn send(&self, worker: usize, mut lease: WorkspaceLease) -> io::Result<()> {
        lease.queued = crate::telemetry::enabled().then(std::time::Instant::now);
        self.leases[worker]
            .send(lease)
            .map_err(|_| io::Error::other("workspace worker disconnected"))
    }

    pub(crate) fn receive(&self) -> io::Result<WorkspaceCompletion> {
        let _wait = crate::wall::Span::new("controller_wait");
        self.completions
            .recv()
            .map_err(|_| io::Error::other("workspace completion channel disconnected"))
    }
}

pub(super) struct WorkspaceWorkerFactory<'a> {
    pub(super) workspace: &'a Workspace,
    pub(super) dart_binary: &'a str,
    pub(super) worker_executable: &'a str,
    pub(super) auto_worker_artifact: bool,
    pub(super) artifact: OnceLock<io::Result<WorkerArtifact>>,
    pub(super) phase_count: usize,
    pub(super) restrictions: BTreeMap<String, Vec<String>>,
    pub(super) retained_output_guard: bool,
    pub(super) asset_digests: Option<Arc<BTreeMap<String, String>>>,
    pub(super) visibility: &'a AssetVisibility,
}

#[derive(Default)]
pub(super) struct WorkspaceWorkerOutcome {
    pub(super) worker: Option<WorkerClient>,
    pub(super) starts: u64,
    pub(super) initializes: u64,
    pub(super) package_switches: u64,
    pub(super) resets: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum ResolverBaselineAction {
    Reuse,
    Reset,
    Skip,
}

fn resolver_baseline_action(
    requests: &[BuildRequest],
    unchanged: bool,
    initializing_empty: bool,
) -> ResolverBaselineAction {
    if unchanged || initializing_empty {
        ResolverBaselineAction::Reuse
    } else if !requests.is_empty() && requests.iter().all(|request| request.post_process) {
        ResolverBaselineAction::Skip
    } else {
        ResolverBaselineAction::Reset
    }
}

/// Lazily starts a process on its first lease. Artifact compilation is shared
/// once across the whole session. Every error/panic reports a completion so
/// the controller never waits for a lease whose thread disappeared silently.
pub(super) fn run_worker(
    index: usize,
    factory: &WorkspaceWorkerFactory<'_>,
    leases: mpsc::Receiver<WorkspaceLease>,
    completions: mpsc::Sender<WorkspaceCompletion>,
) -> WorkspaceWorkerOutcome {
    let mut outcome = WorkspaceWorkerOutcome::default();
    let mut package = None;
    let mut baseline: Option<Weak<WorkspaceBaseline>> = None;
    let mut retire_worker = false;
    while let Ok(lease) = leases.recv() {
        let _context = crate::telemetry::attach(lease.trace_context.clone());
        let interval = crate::wall::Span::new("worker_lease");
        if let Some(queued) = lease.queued {
            interval.attribute("queue.wait.us", queued.elapsed().as_micros() as u64);
        }
        let mut elapsed = Duration::ZERO;
        let result = catch_unwind(AssertUnwindSafe(|| {
            if outcome.worker.is_none() {
                let artifact = factory
                    .artifact
                    .get_or_init(|| {
                        resolve_worker_artifact(
                            factory.workspace,
                            factory.dart_binary,
                            factory.worker_executable,
                            factory.auto_worker_artifact,
                        )
                    })
                    .as_ref()
                    .map_err(|error| io::Error::new(error.kind(), error.to_string()))?;
                let mut worker = WorkerClient::start(
                    &factory.workspace.root,
                    factory.dart_binary,
                    factory.worker_executable,
                    artifact,
                )?;
                worker.stage_asset_digests(factory.asset_digests.clone());
                outcome.worker = Some(worker);
                outcome.starts += 1;
            }
            let worker = outcome.worker.as_mut().expect("started worker");
            let initializing = package.as_ref() != Some(&lease.package);
            if initializing {
                if package.is_some() && worker.set_package_capable {
                    if let Err(error) = worker.set_package(&lease.package) {
                        // A failed switch leaves the worker's package state
                        // unknown; retire it instead of returning it for reuse.
                        retire_worker = true;
                        return Err(error);
                    }
                    outcome.package_switches += 1;
                } else {
                    worker.initialize(
                        &factory.workspace.root,
                        &lease.package,
                        factory.phase_count,
                        false,
                        &factory.restrictions,
                        factory.retained_output_guard,
                    )?;
                    outcome.initializes += 1;
                }
                package = Some(lease.package.clone());
                baseline = None;
            }
            let unchanged = baseline
                .as_ref()
                .and_then(Weak::upgrade)
                .is_some_and(|previous| Arc::ptr_eq(&previous, &lease.baseline));
            let requests = &lease.requests[lease.range.clone()];
            baseline = match resolver_baseline_action(
                requests,
                unchanged,
                initializing && lease.baseline.is_empty(),
            ) {
                ResolverBaselineAction::Reuse => Some(Arc::downgrade(&lease.baseline)),
                ResolverBaselineAction::Reset => {
                    let baseline = &lease.baseline;
                    worker.reset_resolver(
                        &baseline.updated_sources,
                        &baseline.deleted_sources,
                        &baseline.updated_cache,
                        &baseline.deleted_cache,
                        true,
                        &baseline.blob.metadata,
                    )?;
                    outcome.resets += 1;
                    Some(Arc::downgrade(baseline))
                }
                // Full snapshots let the next reset skip intermediate baselines.
                // A delta-based baseline would require applying those updates.
                ResolverBaselineAction::Skip => None,
            };
            let started = Instant::now();
            let result = worker.build_batch(
                factory.workspace,
                requests,
                &lease.baseline.overlay,
                &lease.baseline.deleted,
                factory.visibility,
            );
            elapsed = started.elapsed();
            result
        }))
        .unwrap_or_else(|_| Err(io::Error::other("workspace worker thread panicked")));
        if retire_worker {
            outcome.worker = None;
        }
        let failed = result.is_err();
        let dep_graph = outcome
            .worker
            .as_mut()
            .map(|worker| std::mem::take(&mut worker.dep_graph))
            .unwrap_or_default();
        let api_fingerprints = outcome
            .worker
            .as_mut()
            .map(|worker| std::mem::take(&mut worker.api_fingerprints))
            .unwrap_or_default();
        if completions
            .send(WorkspaceCompletion {
                worker: index,
                application: lease.application,
                range: lease.range,
                results: result,
                dep_graph,
                api_fingerprints,
                elapsed,
            })
            .is_err()
            || failed
        {
            break;
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(post_process: bool) -> BuildRequest {
        BuildRequest {
            part_phase_index: None,
            builder: "app:builder".into(),
            input: "app|lib/input.dart".into(),
            outputs: Vec::new(),
            options: Default::default(),
            phase: 0,
            instance_key: "app:builder".into(),
            is_root: true,
            api_cutoff: false,
            post_process,
            triggers: Vec::new(),
        }
    }

    #[test]
    fn only_nonempty_post_process_request_slices_can_skip_synchronization() {
        use ResolverBaselineAction::{Reset, Skip};

        let requests = [request(true), request(true), request(false)];
        assert_eq!(resolver_baseline_action(&requests[..2], false, false), Skip);
        assert_eq!(resolver_baseline_action(&requests, false, false), Reset);
        assert_eq!(
            resolver_baseline_action(&requests[..0], false, false),
            Reset
        );
        assert_eq!(
            resolver_baseline_action(&requests[2..], false, false),
            Reset
        );
    }

    #[test]
    fn resolver_baseline_reuse_takes_precedence_over_skipping_a_reset() {
        use ResolverBaselineAction::{Reset, Reuse, Skip};

        let post_process = [request(true)];
        let normal = [request(false)];
        assert_eq!(resolver_baseline_action(&post_process, true, false), Reuse);
        assert_eq!(resolver_baseline_action(&post_process, false, true), Reuse);
        assert_eq!(resolver_baseline_action(&normal, true, false), Reuse);
        assert_eq!(resolver_baseline_action(&normal, false, true), Reuse);
        assert_eq!(resolver_baseline_action(&post_process, false, false), Skip);
        assert_eq!(resolver_baseline_action(&normal, false, false), Reset);
    }

    #[test]
    fn baseline_filters_notifications_and_compares_the_sent_deletions() -> io::Result<()> {
        use crate::builder::{BuilderDefinition, BuilderKind, RustBuildConfig};
        use crate::graph::{ActionState, GraphState};

        let updated = "app|lib/updated.dart";
        let source = "app|lib/source.dart";
        let cache = "app|lib/cache.dart";
        let missing_source = "app|lib/missing_source.dart";
        let missing_cache = "app|lib/missing_cache.dart";
        let hidden_output = "app|lib/hidden.dart";
        let cache_builder = Arc::new(BuilderDefinition {
            adds_to_library: false,
            id: "app:cache".into(),
            kind: BuilderKind::Normal,
            extensions: Vec::new(),
            post_process_input_extensions: Vec::new(),
            build_to: BuildTo::Cache,
            phase: 0,
            is_optional: false,
            output_is_optional: false,
            required_input_suffixes: Vec::new(),
            excluded_input_suffixes: Vec::new(),
            applies_builder: None,
            triggers: Vec::new(),
        });
        let state = GraphState {
            actions: BTreeMap::from([(
                "prior".into(),
                ActionState {
                    builder: cache_builder.id.clone(),
                    outputs: vec![cache.into(), missing_cache.into()],
                    ..ActionState::default()
                },
            )]),
            ..GraphState::default()
        };
        let config = RustBuildConfig {
            asset_sources: None,
            builders: Vec::new(),
            worker_entrypoint: None,
            manifest_signature: None,
            trigger_digest: None,
            definitions: BTreeMap::from([(cache_builder.id.clone(), cache_builder)]),
        };
        let visibility = AssetVisibility::from_specs(&[], &state, &config);
        let mut overlay = BTreeMap::from([(updated.into(), Arc::<[u8]>::from(&b"update"[..]))]);
        let mut deleted = [source, cache, missing_source, missing_cache, hidden_output]
            .map(str::to_owned)
            .into();
        let hidden = BTreeSet::from([hidden_output.into()]);
        let mut notify = BTreeSet::from([source.into(), cache.into(), hidden_output.into()]);
        let root = std::env::temp_dir().join(format!(
            "accelerator-baseline-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join(".dart_tool"))?;
        std::fs::write(root.join("pubspec.yaml"), "name: app\n")?;
        std::fs::write(
            root.join(".dart_tool/package_config.json"),
            r#"{"configVersion":2,"packages":[{"name":"app","rootUri":"../"}]}"#,
        )?;
        let workspace = Workspace::load(root.clone())?;
        let baseline = WorkspaceBaseline::new(
            &workspace,
            &overlay,
            &deleted,
            &notify,
            &visibility,
            &hidden,
        )?;
        assert_eq!(baseline.updated_sources, json!([updated]));
        assert_eq!(baseline.deleted_sources, json!([source]));
        assert_eq!(baseline.deleted_cache, json!([cache]));
        assert_eq!(
            baseline.deleted,
            [source, cache, missing_source, missing_cache]
                .map(str::to_owned)
                .into()
        );
        assert_eq!(
            visibility.blocked_assets(1, BuilderKind::Normal, &baseline.deleted),
            baseline.deleted.iter().cloned().collect::<Vec<_>>()
        );

        overlay.insert(hidden_output.into(), Arc::from(&b"hidden output"[..]));
        notify.remove(hidden_output);
        notify.insert(updated.into());
        assert!(baseline.matches(&overlay, &deleted, &notify, &hidden));
        // Hidden entries may leave the caller's deleted set without changing
        // the visible baseline, but a new visible deletion must not match.
        deleted.remove(hidden_output);
        assert!(baseline.matches(&overlay, &deleted, &notify, &hidden));
        deleted.insert("app|lib/new-deletion.dart".into());
        assert!(!baseline.matches(&overlay, &deleted, &notify, &hidden));
        deleted.remove("app|lib/new-deletion.dart");
        deleted.insert(hidden_output.into());
        notify.insert(missing_cache.into());
        assert!(!baseline.matches(&overlay, &deleted, &notify, &hidden));
        notify.remove(missing_cache);
        deleted.remove(missing_source);
        assert!(!baseline.matches(&overlay, &deleted, &notify, &hidden));
        deleted.insert(missing_source.into());
        overlay.insert(updated.into(), Arc::from(&b"changed visible output"[..]));
        assert!(!baseline.matches(&overlay, &deleted, &notify, &hidden));
        drop(baseline);
        std::fs::remove_dir_all(root)
    }
}
