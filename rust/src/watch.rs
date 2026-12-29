mod graph;

use self::graph::ResidentGraph;
use crate::build;
use crate::builder::{BuildTo, BuilderKind, ConfiguredBuilder, RustBuildConfig};
use crate::cli::Options;
use crate::frontend::{
    NativeFrontend, contextual_error, prepare_native_frontend, unsupported, worker_executable,
};
use crate::graph::GraphState;
use crate::pattern::match_capture_pattern;
use crate::worker::WorkerPool;
use crate::workspace::{AssetSources, Workspace, matches_asset_sources};
use notify::{
    Event, EventKind, RecursiveMode, Watcher,
    event::{ModifyKind, RenameMode},
};
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct WatchChanges {
    pub(crate) paths: BTreeSet<PathBuf>,
    pub(crate) added_paths: BTreeSet<PathBuf>,
}

struct WatchEvents {
    _watcher: notify::RecommendedWatcher,
    sender: Sender<notify::Result<Event>>,
    receiver: Receiver<notify::Result<Event>>,
    paths: WatchPaths,
}

impl WatchEvents {
    fn new(workspace: &Workspace, options: &Options) -> io::Result<Self> {
        let (sender, receiver) = mpsc::channel();
        Ok(Self {
            _watcher: Self::subscribe(workspace, sender.clone())?,
            sender,
            receiver,
            paths: WatchPaths::new(
                workspace,
                options.workspace_output_packages.keys().cloned().collect(),
            ),
        })
    }

    fn refresh_paths(&mut self, workspace: &Workspace) -> io::Result<bool> {
        if self.paths.matches_resolution(workspace) {
            return Ok(false);
        }
        // Activate the new subscriptions before dropping the old ones.
        // Both use the same queue, including events received during builds.
        self._watcher = Self::subscribe(workspace, self.sender.clone())
            .map_err(|error| contextual_error("cannot refresh watch subscriptions", error))?;
        let mut paths = WatchPaths::new(workspace, self.paths.output_packages.clone());
        paths.sources = self.paths.sources.clone();
        self.paths = paths;
        Ok(true)
    }

    fn subscribe(
        workspace: &Workspace,
        sender: Sender<notify::Result<Event>>,
    ) -> io::Result<notify::RecommendedWatcher> {
        let mut watcher = notify::recommended_watcher(move |result| {
            let _ = sender.send(result);
        })
        .map_err(io::Error::other)?;
        let pub_tool_dir = workspace.pub_resolution_root().join(".dart_tool");
        let mut watches_pub_tool = false;
        for package_root in workspace.package_roots() {
            if package_root != workspace.root && package_root.starts_with(&workspace.root) {
                continue;
            }
            watcher
                .watch(&package_root, RecursiveMode::Recursive)
                .map_err(io::Error::other)?;
            watches_pub_tool |= pub_tool_dir.starts_with(normalized_watch_path(&package_root));
        }
        if !watches_pub_tool {
            // Watch the directory so atomic replacements by Pub are visible.
            watcher
                .watch(&pub_tool_dir, RecursiveMode::NonRecursive)
                .map_err(io::Error::other)?;
        }
        Ok(watcher)
    }
}

// Keep only event classification data between builds, without the build caches.
struct WatchPaths {
    root: PathBuf,
    root_package: String,
    output_packages: BTreeSet<String>,
    pub_root: PathBuf,
    graph_path: PathBuf,
    packages: Vec<(String, PathBuf)>,
    sources: Option<Arc<AssetSources>>,
}

impl WatchPaths {
    fn new(workspace: &Workspace, output_packages: BTreeSet<String>) -> Self {
        Self {
            output_packages,
            root: workspace.root.clone(),
            root_package: workspace.root_package.clone(),
            pub_root: workspace.pub_resolution_root().to_path_buf(),
            graph_path: build::graph_path(workspace),
            packages: workspace
                .packages()
                .map(|(name, path)| (name.to_owned(), path.to_path_buf()))
                .collect(),
            sources: workspace.asset_sources().cloned(),
        }
    }

    fn matches_resolution(&self, workspace: &Workspace) -> bool {
        self.root == workspace.root
            && self.root_package == workspace.root_package
            && self.pub_root == workspace.pub_resolution_root()
            && workspace.packages().eq(self
                .packages
                .iter()
                .map(|(name, path)| (name.as_str(), path.as_path())))
    }

    fn package_for_path(&self, path: &Path) -> Option<(&str, PathBuf)> {
        self.packages
            .iter()
            .map(|(package, root)| (package.as_str(), normalized_watch_path(root)))
            .filter(|(_, root)| path.starts_with(root))
            .max_by_key(|(_, root)| root.components().count())
    }
}

#[derive(Default)]
struct WatchState {
    cached_configuration: Option<RustBuildConfig>,
    configuration_stale: bool,
    events: Option<WatchEvents>,
    graph: ResidentGraph,
}

fn added_event_paths(event: &Event) -> Vec<PathBuf> {
    match event.kind {
        EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(RenameMode::To)) => event
            .paths
            .iter()
            .map(|path| normalized_watch_path(path))
            .collect(),
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => event
            .paths
            .last()
            .map(|path| vec![normalized_watch_path(path)])
            .unwrap_or_default(),
        EventKind::Modify(ModifyKind::Name(RenameMode::Any)) => event
            .paths
            .iter()
            .filter(|path| path.is_file())
            .map(|path| normalized_watch_path(path))
            .collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn run(options: &Options) -> io::Result<()> {
    let mut pool = None;
    let mut pool_signature = None;
    let mut pool_shape = None;
    let mut watch_state = WatchState::default();
    let settings = &options.settings;
    let stock_config_path = settings
        .config
        .as_ref()
        .map(|key| format!("build.{key}.yaml"));
    // Stock reads normalized AssetIds, but its watch reload predicate compares
    // the unnormalized spelling. Such a file edit is an ordinary source event;
    // keep the resolved plan until a recognized configuration change occurs.
    let normalized_config_path = settings.config_path()?;
    let aliased_config = stock_config_path
        .as_ref()
        .is_some_and(|raw| normalized_config_path.as_ref() != Some(raw));
    let mut native_build_succeeded = match run_watch_build(
        options,
        &mut pool,
        &mut pool_signature,
        &mut pool_shape,
        &mut watch_state,
        false,
        &WatchChanges::default(),
    ) {
        Ok(()) => true,
        Err(error) if crate::frontend::is_terminal_frontend_error(&error) => return Err(error),
        Err(error) => {
            eprintln!("initial watch build failed: {error}");
            false
        }
    };

    let mut last_build_succeeded = native_build_succeeded;

    // Preserve watch recovery when the first native attempt fails before plan
    // selection reaches the early subscription point.
    if watch_state.events.is_none() {
        let workspace = Workspace::load(options.root.clone())?;
        watch_state.events = Some(WatchEvents::new(&workspace, options)?);
    }
    let root = watch_state.events.as_ref().unwrap().paths.root.clone();
    let mut generated_outputs = if settings.workspace {
        GeneratedOutputs::default()
    } else {
        GeneratedOutputs::load(
            &root,
            watch_state.cached_configuration.as_ref(),
            watch_state.graph.committed(),
            native_build_succeeded,
        )
    };
    println!("Watching {} (native filesystem events)", root.display());

    loop {
        let events = watch_state.events.as_ref().unwrap();
        let paths = &events.paths;
        // Stock attributes an event to the deepest package. A selected root
        // AssetId physically inside a dependency is not a root config event.
        let retain_configuration = aliased_config
            || normalized_config_path.as_ref().is_some_and(|path| {
                configuration_package_root(paths, &root.join(path))
                    .is_some_and(|config_root| config_root != root)
            });
        // Workspace ownership can come from an earlier session even if the
        // initial build failed. for_events recovers before loading the graph.
        let previous_state = if native_build_succeeded || settings.workspace {
            Some(watch_state.graph.for_events(&paths.graph_path)?)
        } else {
            // Even an initial publication failure must roll back before waiting
            // or classifying events against a partially changed output tree.
            crate::build::recovery::recover(&paths.graph_path)?;
            None
        };
        let event_context = EventContext {
            workspace: paths,
            generated_outputs: &generated_outputs,
            selected_config: stock_config_path.as_deref(),
            previous_state,
            last_build_succeeded,
            filtered: !settings.build_filters.is_empty(),
        };
        let batch = wait_for_relevant_event(&events.receiver, &event_context, options.interval_ms)?;

        eprintln!("Change detected; rebuilding");
        match run_watch_build(
            options,
            &mut pool,
            &mut pool_signature,
            &mut pool_shape,
            &mut watch_state,
            retain_configuration && !batch.configuration_changed,
            &batch.changes,
        ) {
            Ok(()) => {
                native_build_succeeded = true;
                last_build_succeeded = true;
                if !settings.workspace {
                    generated_outputs = GeneratedOutputs::load(
                        &root,
                        watch_state.cached_configuration.as_ref(),
                        watch_state.graph.committed(),
                        true,
                    );
                }
            }
            Err(error) if crate::frontend::is_terminal_frontend_error(&error) => return Err(error),
            Err(error) => {
                last_build_succeeded = false;
                eprintln!("watch build failed: {error}");
            }
        }
    }
}

/// These reloads happen outside build metrics, including the graph held while
/// waiting for source events. Keep their cost visible before changing ownership.
fn load_watch_graph(path: &Path, purpose: &str) -> io::Result<GraphState> {
    let started = crate::metrics::summary_enabled().then(Instant::now);
    let result = crate::build::recovery::recover_and_load(path);
    if let Some(started) = started {
        eprintln!(
            "Rust watch graph metrics: purpose={} load_us={} load_bytes={} success={}",
            purpose,
            started.elapsed().as_micros(),
            crate::metrics::graph_file_size(path),
            result.is_ok(),
        );
    }
    result
}

/// Includes workspace/configuration preparation and worker setup, even when
/// they fail before the build can emit its ordinary graph/execution metrics.
struct WatchCycleMetrics {
    started: Option<Instant>,
    success: bool,
}

impl Drop for WatchCycleMetrics {
    fn drop(&mut self) {
        if let Some(started) = self.started {
            eprintln!(
                "Rust watch cycle metrics: elapsed_us={} success={}",
                started.elapsed().as_micros(),
                self.success
            );
        }
    }
}

fn run_watch_build(
    options: &Options,
    pool: &mut Option<WorkerPool>,
    pool_signature: &mut Option<String>,
    pool_shape: &mut Option<Vec<ConfiguredBuilder>>,
    watch_state: &mut WatchState,
    reuse_configuration: bool,
    changed_paths: &WatchChanges,
) -> io::Result<()> {
    let session = crate::wall::Session::new();
    let result = run_watch_build_inner(
        options,
        pool,
        pool_signature,
        pool_shape,
        watch_state,
        reuse_configuration,
        changed_paths,
    );
    session.finish(result.is_ok());
    result
}

fn run_watch_build_inner(
    options: &Options,
    pool: &mut Option<WorkerPool>,
    pool_signature: &mut Option<String>,
    pool_shape: &mut Option<Vec<ConfiguredBuilder>>,
    watch_state: &mut WatchState,
    reuse_configuration: bool,
    changed_paths: &WatchChanges,
) -> io::Result<()> {
    let started = Instant::now();
    let mut cycle_metrics = WatchCycleMetrics {
        started: crate::metrics::summary_enabled().then(Instant::now),
        success: false,
    };
    if options.settings.workspace {
        crate::workspace_discovery::check_watch_scope(
            &options.root,
            &options.workspace_output_packages,
        )?;
    }
    let workspace = Workspace::load(options.root.clone())?;
    // Subscribe to new dependency paths before reading their build configuration.
    // Edits during preparation then remain queued for the next watch cycle.
    if let Some(events) = &mut watch_state.events
        && events.refresh_paths(&workspace)?
    {
        // Keep the previous plan for topology checks until its replacement is ready.
        watch_state.configuration_stale = true;
        // Byte-identical package configs can resolve relative URIs differently.
        pool.take();
    }
    let reuse_configuration = reuse_configuration && !watch_state.configuration_stale;
    let loaded_graph = watch_state.graph.take_for_build(&workspace)?;
    let session_start = watch_state.cached_configuration.is_none();
    let filtered = !options.settings.build_filters.is_empty();
    let mut frontend = if reuse_configuration {
        if let Some(config) = &watch_state.cached_configuration {
            NativeFrontend::new(config.clone())
        } else {
            prepare_native_frontend(options, &workspace, &loaded_graph.state)?
        }
    } else {
        prepare_native_frontend(options, &workspace, &loaded_graph.state)?
    };
    let build_config = &frontend.config;
    workspace.configure_sources(build_config.asset_sources.as_ref());
    if let Some(reason) = workspace.overlapping_watch_sources()? {
        pool.take();
        return unsupported(&reason);
    }
    // A successful cold build can discover resolver cycles. Re-check the
    // incremental evidence even when filesystem events reuse the manifest.
    let transition_reason = if !reuse_configuration {
        None
    } else if filtered {
        build::filtered_transition_reason(
            &workspace,
            build_config,
            false,
            &loaded_graph.state,
            &mut frontend.preflight,
            &options.api_cutoff,
        )?
    } else {
        build::dependency_output_conflict_reason(
            &workspace,
            build_config,
            &loaded_graph.state,
            &mut frontend.preflight,
            &options.api_cutoff,
        )?
    };
    if let Some(reason) = transition_reason {
        pool.take();
        return unsupported(reason);
    }

    // Stock 2.16.2 reloads the plan in watch, but changing application/output
    // topology does not behave like a fresh build. Do not partially emulate
    // that transition: reject the transition before publishing outputs.
    let shape: Vec<_> = build_config
        .builders
        .iter()
        .cloned()
        .map(|mut builder| {
            builder.options.clear();
            // Trigger updates retain the existing native watch contract.
            std::sync::Arc::make_mut(&mut builder.definition)
                .triggers
                .clear();
            builder
        })
        .collect();
    if pool_shape
        .as_ref()
        .is_some_and(|previous| previous != &shape)
        || watch_state
            .cached_configuration
            .as_ref()
            .is_some_and(|previous| previous.asset_sources != build_config.asset_sources)
    {
        pool.take();
        let reason =
            "watch configuration changed builder applications or output topology; restart watch";
        return unsupported(reason);
    }
    // Start the first subscription only after native-plan validation and
    // before any worker or build can observe source files.
    match &mut watch_state.events {
        Some(events) => events.paths.sources = workspace.asset_sources().cloned(),
        None => watch_state.events = Some(WatchEvents::new(&workspace, options)?),
    }
    *pool_shape = Some(shape);
    watch_state.cached_configuration = Some(build_config.clone());
    watch_state.configuration_stale = false;
    if *pool_signature != build_config.manifest_signature {
        pool.take();
        *pool_signature = build_config.manifest_signature.clone();
    }
    if pool.is_none() {
        let dart_binary = options.dart_binary.as_deref().unwrap_or("dart");
        let worker_command = worker_executable(options, build_config)?;
        let mut worker_pool = if filtered || options.settings.workspace {
            WorkerPool::start_deferred(
                &workspace,
                dart_binary,
                &worker_command,
                options.jobs,
                options.worker.is_none(),
            )?
        } else {
            WorkerPool::start(
                &workspace,
                dart_binary,
                &worker_command,
                options.jobs,
                options.worker.is_none(),
            )?
        };
        worker_pool.pin_worker_artifact();
        *pool = Some(worker_pool);
    }
    let state_path = build::graph_path(&workspace);
    let committed = build::run_with_config_session(
        options,
        pool.as_mut(),
        workspace,
        frontend,
        loaded_graph,
        session_start,
        changed_paths,
        started,
    )?;
    // The owned working graph is returned only after successful publication.
    // Any earlier error drops it; the next attempt then reloads disk state.
    watch_state.graph.publish(&state_path, committed);
    cycle_metrics.success = true;
    Ok(())
}

fn quiet_window(interval_ms: Option<u64>, paths: &BTreeSet<PathBuf>) -> Duration {
    let single_dart = paths.len() == 1
        && paths
            .first()
            .and_then(|path| path.extension())
            .is_some_and(|ext| ext == "dart");
    Duration::from_millis(interval_ms.unwrap_or(if single_dart { 15 } else { 200 }))
}

#[derive(Clone, Copy)]
struct EventContext<'a> {
    workspace: &'a WatchPaths,
    generated_outputs: &'a GeneratedOutputs,
    selected_config: Option<&'a str>,
    previous_state: Option<&'a GraphState>,
    last_build_succeeded: bool,
    filtered: bool,
}

#[derive(Default, Debug, PartialEq, Eq)]
struct WatchBatch {
    configuration_changed: bool,
    changes: WatchChanges,
}

impl WatchBatch {
    fn record(&mut self, context: &EventContext<'_>, event: &Event) -> bool {
        if !context.is_relevant(event) {
            return false;
        }
        self.configuration_changed |= context.is_configuration(event);
        self.changes
            .paths
            .extend(event.paths.iter().map(|path| normalized_watch_path(path)));
        self.changes.added_paths.extend(added_event_paths(event));
        true
    }
}

fn wait_for_relevant_event(
    receiver: &Receiver<notify::Result<Event>>,
    context: &EventContext<'_>,
    debounce_ms: Option<u64>,
) -> io::Result<WatchBatch> {
    wait_for_relevant_event_with(
        context,
        debounce_ms,
        Instant::now,
        || receiver.recv(),
        |timeout| receiver.recv_timeout(timeout),
    )
}

fn wait_for_relevant_event_with<N, R, T>(
    context: &EventContext<'_>,
    debounce_ms: Option<u64>,
    mut now: N,
    mut recv: R,
    mut recv_timeout: T,
) -> io::Result<WatchBatch>
where
    N: FnMut() -> Instant,
    R: FnMut() -> Result<notify::Result<Event>, mpsc::RecvError>,
    T: FnMut(Duration) -> Result<notify::Result<Event>, mpsc::RecvTimeoutError>,
{
    loop {
        let event = recv().map_err(io::Error::other)?;
        let event = event.map_err(io::Error::other)?;
        let mut batch = WatchBatch::default();
        if !batch.record(context, &event) {
            continue;
        }

        // Coalesce the burst from one save/atomic rename into one build.
        // Only relevant events extend the quiet window, and an absolute
        // deadline caps the total wait, so sustained unrelated writes (for
        // example a background AOT compile under .dart_tool) cannot starve
        // the rebuild.
        // A second path in the same burst restores the longer window.
        let debounce = quiet_window(debounce_ms, &batch.changes.paths);
        let started = now();
        let deadline = started + debounce.saturating_mul(8).max(Duration::from_secs(2));
        let mut quiet_until = started + debounce;
        loop {
            let current = now();
            let remaining = deadline
                .saturating_duration_since(current)
                .min(quiet_until.saturating_duration_since(current));
            if remaining.is_zero() {
                break;
            }
            match recv_timeout(remaining) {
                Ok(Ok(event)) => {
                    if batch.record(context, &event) {
                        quiet_until = now() + quiet_window(debounce_ms, &batch.changes.paths);
                    }
                }
                Ok(Err(_)) => {}
                Err(_) => break,
            }
        }
        return Ok(batch);
    }
}

// Package-config relative URIs are stored as joined paths by Workspace. Stock
// resolves URI dot segments before assigning an event to the deepest package.
pub(crate) fn normalized_watch_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

fn configuration_package_root(workspace: &WatchPaths, path: &Path) -> Option<PathBuf> {
    workspace
        .package_for_path(&normalized_watch_path(path))
        .map(|(_, root)| root)
}

fn is_pub_configuration_path(workspace: &WatchPaths, path: &Path) -> bool {
    path.strip_prefix(&workspace.pub_root)
        .is_ok_and(|relative| {
            relative == Path::new(".dart_tool/package_config.json")
                || relative == Path::new(".dart_tool/package_graph.json")
        })
}

// Some(false) excludes unselected configuration files even when the
// package source globs would otherwise admit them as ordinary inputs.
fn configuration_file(
    workspace: &WatchPaths,
    root: &Path,
    relative: &str,
    selected: Option<&str>,
) -> Option<bool> {
    let is_root = root == workspace.root;
    if is_root && selected == Some(relative) {
        return Some(true);
    }
    let single = workspace.output_packages.is_empty();
    match relative {
        // The catalog loads default builder definitions even with --config.
        "pubspec.yaml" | "build.yaml" => Some(true),
        _ if relative.ends_with(".build.yaml") => {
            // loadBuildConfigs keys root overrides by the first filename segment.
            // Only workspace-root files can be overrides; nested files with
            // this suffix are ordinary source assets.
            if single {
                return Some(true);
            }
            if !is_root || relative.contains('/') {
                return None;
            }
            let package = relative.split('.').next()?;
            Some(workspace.packages.iter().any(|(name, _)| name == package))
        }
        _ if !single
            && is_root
            && !relative.contains('/')
            && relative.starts_with("build.")
            && relative.ends_with(".yaml") =>
        {
            Some(false)
        }
        _ => None,
    }
}

fn is_configuration_event(workspace: &WatchPaths, event: &Event, selected: Option<&str>) -> bool {
    event.paths.iter().any(|path| {
        let path = normalized_watch_path(path);
        if is_pub_configuration_path(workspace, &path) {
            return true;
        }
        let Some((_, root)) = workspace.package_for_path(&path) else {
            return false;
        };
        let Ok(relative) = path.strip_prefix(&root) else {
            return false;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        configuration_file(workspace, &root, &relative, selected) == Some(true)
    })
}

#[derive(Default)]
struct GeneratedOutputs {
    source_patterns: Vec<String>,
    source_post_process_outputs: BTreeSet<String>,
}

impl GeneratedOutputs {
    fn load(
        root: &Path,
        config: Option<&RustBuildConfig>,
        committed: Option<&GraphState>,
        include_post_process: bool,
    ) -> Self {
        let (source_patterns, source_post_process_ids) = match config {
            Some(config) => {
                let mut patterns = BTreeSet::new();
                let mut post_process = BTreeSet::new();
                for configured in &config.builders {
                    let definition = &configured.definition;
                    if definition.build_to != BuildTo::Source {
                        continue;
                    }
                    let extensions = configured
                        .runtime_extensions
                        .as_deref()
                        .unwrap_or(&definition.extensions);
                    for extension in extensions {
                        patterns.extend(extension.output_suffixes.iter().cloned());
                    }
                    if definition.kind == BuilderKind::PostProcess {
                        post_process.insert(definition.id.clone());
                    }
                }
                (patterns.into_iter().collect(), post_process)
            }
            None => Self::read_manifest(root),
        };
        let source_post_process_outputs =
            if !include_post_process || source_post_process_ids.is_empty() {
                BTreeSet::new()
            } else {
                let graph_path = root.join(".dart_tool/build_runner_accelerator/graph-v3.bin");
                let loaded;
                let state = match committed {
                    Some(state) => Some(state),
                    None => match load_watch_graph(&graph_path, "post_process_outputs") {
                        Ok(state) => {
                            loaded = state;
                            Some(&loaded)
                        }
                        Err(_) => None,
                    },
                };
                state
                    .into_iter()
                    .flat_map(|state| state.actions.values())
                    .filter(|action| source_post_process_ids.contains(action.builder.as_str()))
                    .flat_map(|action| action.outputs.iter())
                    .filter(|output| output.contains('|'))
                    .cloned()
                    .collect()
            };
        Self {
            source_patterns,
            source_post_process_outputs,
        }
    }

    fn read_manifest(root: &Path) -> (Vec<String>, BTreeSet<String>) {
        #[derive(serde::Deserialize)]
        struct Manifest {
            #[serde(default)]
            builders: Vec<Builder>,
        }
        #[derive(serde::Deserialize)]
        struct Builder {
            id: Option<String>,
            kind: Option<String>,
            build_to: Option<String>,
            #[serde(default)]
            extensions: Vec<Extension>,
        }
        #[derive(serde::Deserialize)]
        struct Extension {
            #[serde(default)]
            output_suffixes: Vec<String>,
        }

        let manifest_path = root.join(".dart_tool/build_runner_accelerator/builder-manifest.json");
        let Ok(contents) = fs::read_to_string(manifest_path) else {
            return (Vec::new(), BTreeSet::new());
        };
        let Ok(manifest) = serde_json::from_str::<Manifest>(&contents) else {
            return (Vec::new(), BTreeSet::new());
        };
        let mut patterns = BTreeSet::new();
        let mut post_process = BTreeSet::new();
        for builder in manifest.builders {
            if builder.build_to.as_deref() != Some("source") {
                continue;
            }
            for extension in builder.extensions {
                patterns.extend(extension.output_suffixes);
            }
            if builder.kind.as_deref() == Some("post_process")
                && let Some(id) = builder.id
            {
                post_process.insert(id);
            }
        }
        (patterns.into_iter().collect(), post_process)
    }

    fn matches(&self, root: &Path, path: &Path, root_package: &str) -> bool {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return false;
        };
        let Some(relative) = path.strip_prefix(root).ok().and_then(Path::to_str) else {
            return false;
        };
        if self
            .source_patterns
            .iter()
            .any(|pattern| output_pattern_matches(relative, name, pattern))
        {
            return true;
        }
        let asset = format!("{root_package}|{}", relative.replace('\\', "/"));
        self.source_post_process_outputs.contains(&asset)
    }
}

fn output_pattern_matches(relative: &str, name: &str, pattern: &str) -> bool {
    if pattern.contains("{{") {
        return match_capture_pattern(relative, pattern, false).is_some();
    }
    relative == pattern || relative.ends_with(pattern) || name.ends_with(pattern)
}

impl EventContext<'_> {
    fn is_configuration(&self, event: &Event) -> bool {
        is_configuration_event(self.workspace, event, self.selected_config)
    }

    fn is_relevant(&self, event: &Event) -> bool {
        if !matches!(
            event.kind,
            EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
        ) {
            return false;
        }
        event.paths.iter().any(|path| {
            let path = normalized_watch_path(path);
            if path.is_dir() {
                return false;
            }
            if is_pub_configuration_path(self.workspace, &path) {
                return true;
            }
            let Some((package, package_root)) = self.workspace.package_for_path(&path) else {
                return false;
            };
            let is_root_package = package == self.workspace.root_package;
            let relative = path
                .strip_prefix(&package_root)
                .ok()
                .and_then(Path::to_str)
                .unwrap_or_default()
                .replace('\\', "/");
            // An explicitly selected config takes precedence over generic native
            // artifact/generated-output filters, like stock's config predicate.
            if is_root_package && self.selected_config == Some(relative.as_str()) {
                return true;
            }
            let components = Path::new(&relative).components().collect::<Vec<_>>();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                return false;
            };
            if components
                .first()
                .is_some_and(|component| component.as_os_str().to_str() == Some(".dart_tool"))
            {
                return false;
            }
            if let Some(relevant) = configuration_file(
                self.workspace,
                &package_root,
                &relative,
                self.selected_config,
            ) {
                return relevant;
            }
            let asset = format!("{package}|{relative}");
            if !matches_asset_sources(self.workspace.sources.as_deref(), package, &relative)
                && !self.previous_state.is_some_and(|state| {
                    state.assets.contains_key(&asset) || state.output_locations.contains_key(&asset)
                })
            {
                return false;
            }
            // A workspace builder's suffix can also match ordinary sources in
            // another package or outside generate_for. Only committed source
            // outputs (including post-process outputs) establish ownership.
            let generated = if self.workspace.output_packages.is_empty() {
                is_root_package
                    && self
                        .generated_outputs
                        .matches(&package_root, &path, package)
            } else {
                self.workspace.output_packages.contains(package)
                    && self
                        .previous_state
                        .is_some_and(|state| state.output_locations.get(&asset) == Some(&false))
            };
            if generated {
                if self.filtered
                    && let Some(state) = self.previous_state
                {
                    // Filtered state omits undemanded outputs. Their external
                    // writes must reach conflict classification, even when the
                    // filename also matches a generated-output suffix. Only
                    // suppress source writes whose bytes match a committed result.
                    if state.output_locations.get(&asset) == Some(&false)
                        && let Some(expected) = state
                            .actions
                            .values()
                            .find_map(|action| action.output_digests.get(&asset))
                        && let Ok(bytes) = fs::read(path)
                        && crate::digest::digest_bytes(&bytes) == *expected
                    {
                        return false;
                    }
                    return true;
                }
                // Ignore our own generated writes, and ignore removals of stale
                // generated files already dropped by the last successful build,
                // while rebuilding when a live generated source output (or a
                // conflicting file after a failed build) is removed.
                let removed = matches!(event.kind, EventKind::Remove(_))
                    || (matches!(event.kind, EventKind::Modify(ModifyKind::Name(_)))
                        && !path.exists());
                return removed
                    && (!self.last_build_succeeded
                        || self.previous_state.is_none_or(|state| {
                            state.output_locations.get(&asset) == Some(&false)
                                || state.assets.contains_key(&asset)
                        }));
            }
            !name.contains(".build-runner-accelerator-")
        })
    }
}

#[cfg(test)]
mod manifest_tests {
    use super::*;

    #[test]
    fn only_a_single_dart_path_shortens_the_default_quiet_window() {
        let mut paths = BTreeSet::from([PathBuf::from("lib/model.dart")]);
        let parse = |args: &[&str]| {
            Options::parse(args.iter().map(|arg| arg.to_string()))
                .unwrap()
                .interval_ms
        };
        assert_eq!(quiet_window(parse(&["watch"]), &paths).as_millis(), 15);
        assert_eq!(
            quiet_window(parse(&["watch", "--interval-ms=200"]), &paths).as_millis(),
            200
        );
        paths.insert(PathBuf::from("lib/other.dart"));
        assert_eq!(quiet_window(None, &paths).as_millis(), 200);
        assert_eq!(quiet_window(Some(30), &paths).as_millis(), 30);
        assert_eq!(
            quiet_window(None, &BTreeSet::from([PathBuf::from("build.yaml")])).as_millis(),
            200
        );
    }

    #[test]
    fn rename_event_paths_preserve_modes_and_filter_any_to_existing_files() {
        let root = std::env::temp_dir().join(format!(
            "accelerator-watch-rename-paths-{}",
            std::process::id()
        ));
        let directory = root.join("lib");
        fs::create_dir_all(&directory).unwrap();
        let old = directory.join("old.side");
        let new = directory.join("new.side");
        fs::write(&old, "old").unwrap();
        fs::write(&new, "new").unwrap();
        let missing = directory.join("missing.side");
        let normalized_new = directory.join("new.side");

        let any_event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Any)))
            .add_path(directory.join(".").join("new.side"))
            .add_path(directory.clone())
            .add_path(missing.clone());
        assert_eq!(added_event_paths(&any_event), vec![normalized_new.clone()]);
        assert!(
            added_event_paths(
                &Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
                    .add_path(old.clone())
            )
            .is_empty()
        );
        assert_eq!(
            added_event_paths(
                &Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                    .add_path(old.clone())
                    .add_path(new.clone())
            ),
            vec![old.clone(), new.clone()]
        );
        assert_eq!(
            added_event_paths(
                &Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
                    .add_path(old)
                    .add_path(new.clone())
            ),
            vec![normalized_new]
        );
        assert_eq!(
            added_event_paths(
                &Event::new(EventKind::Create(notify::event::CreateKind::File))
                    .add_path(new.clone())
            ),
            vec![new.clone()]
        );
        assert!(
            added_event_paths(
                &Event::new(EventKind::Remove(notify::event::RemoveKind::File)).add_path(new)
            )
            .is_empty()
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn events_follow_deepest_package_sources_and_preserve_tracked_assets() {
        let root = std::env::temp_dir().join(format!(
            "accelerator-watch-source-events-{}",
            std::process::id()
        ));
        fs::create_dir_all(root.join(".dart_tool")).unwrap();
        fs::write(root.join("pubspec.yaml"), "name: app\n").unwrap();
        fs::write(
            root.join(".dart_tool/package_config.json"),
            r#"{"configVersion":2,"packages":[{"name":"dep","rootUri":"../dep/"}]}"#,
        )
        .unwrap();
        let workspace = Workspace::load(root.clone()).unwrap();
        let sources = std::sync::Arc::new(serde_json::from_value(serde_json::json!({
            "app": {"targets": [{"include": ["lib/*.txt"], "exclude": []}], "public_assets": null},
            "dep": {"targets": [{"include": ["lib/**"], "exclude": []}], "public_assets": ["lib/**"]},
        })).unwrap());
        workspace.configure_sources(Some(&sources));
        let workspace = WatchPaths::new(&workspace, BTreeSet::new());
        let mut state = GraphState::default();
        state.assets.insert(
            "app|generated/out.final".into(),
            crate::snapshot::AssetSnapshot {
                stamp: None,
                exists: true,
                digest: crate::digest::digest_bytes(b"generated"),
                size: 9,
            },
        );
        state
            .output_locations
            .insert("app|generated/location-only.final".into(), false);
        for kind in [
            EventKind::Create(notify::event::CreateKind::File),
            EventKind::Modify(ModifyKind::Any),
            EventKind::Remove(notify::event::RemoveKind::File),
        ] {
            for (relative, relevant) in [
                (".git/unrelated.txt", false),
                ("build/unrelated.txt", false),
                ("target/unrelated.txt", false),
                ("dep/private/unrelated.txt", false),
                ("lib/input.txt", true),
                ("dep/lib/build/.input.txt", true),
                ("build.yaml", true),
                ("pubspec.yaml", true),
                ("dep/pubspec.yaml", true),
                ("dep/build.yaml", true),
                ("overrides.build.yaml", true),
                ("selected/config.yaml", true),
                (".dart_tool/package_config.json", true),
                (".dart_tool/package_graph.json", true),
                (".dart_tool/other/package_graph.json", false),
                (
                    ".dart_tool/build_runner_accelerator/cache/out.build.yaml",
                    false,
                ),
                ("generated/out.final", true),
                ("generated/location-only.final", true),
                ("generated/untracked.final", false),
            ] {
                let generated = GeneratedOutputs::default();
                let context = EventContext {
                    workspace: &workspace,
                    generated_outputs: &generated,
                    selected_config: Some("selected/config.yaml"),
                    previous_state: Some(&state),
                    last_build_succeeded: true,
                    filtered: false,
                };
                let event = Event::new(kind).add_path(root.join(relative));
                assert_eq!(context.is_relevant(&event), relevant, "{kind:?} {relative}");
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn filtered_generated_events_suppress_committed_bytes_but_accept_conflicts() {
        let root = std::env::temp_dir().join(format!(
            "accelerator-filtered-watch-events-{}",
            std::process::id()
        ));
        let directory = root.join(".dart_tool/build_runner_accelerator");
        fs::create_dir_all(&directory).unwrap();
        fs::create_dir_all(root.join("lib")).unwrap();
        fs::write(root.join("pubspec.yaml"), "name: app\n").unwrap();
        fs::write(
            root.join(".dart_tool/package_config.json"),
            r#"{"configVersion":2,"packages":[{"name":"app","rootUri":"../"}]}"#,
        )
        .unwrap();
        fs::write(
            directory.join("builder-manifest.json"),
            r#"{"builders":[{"build_to":"source","extensions":[{"output_suffixes":[".final"]}]}]}"#,
        )
        .unwrap();
        let output = root.join("lib/a.final");
        fs::write(&output, "generated").unwrap();
        let workspace = Workspace::load(root.clone()).unwrap();
        let workspace = WatchPaths::new(&workspace, BTreeSet::new());
        let generated = GeneratedOutputs::load(&root, None, None, false);
        let event = Event::new(EventKind::Modify(ModifyKind::Any)).add_path(output.clone());
        let remove =
            Event::new(EventKind::Remove(notify::event::RemoveKind::File)).add_path(output.clone());
        let mut state = GraphState::default();
        state
            .output_locations
            .insert("app|lib/a.final".into(), false);
        state.actions.insert(
            "producer".into(),
            crate::graph::ActionState {
                outputs: vec!["app|lib/a.final".into()],
                output_digests: [(
                    "app|lib/a.final".into(),
                    crate::digest::digest_bytes(b"generated"),
                )]
                .into(),
                ..Default::default()
            },
        );
        let is_relevant =
            |event: &Event, previous_state: Option<&GraphState>, last_build_succeeded, filtered| {
                EventContext {
                    workspace: &workspace,
                    generated_outputs: &generated,
                    selected_config: None,
                    previous_state,
                    last_build_succeeded,
                    filtered,
                }
                .is_relevant(event)
            };
        assert!(!is_relevant(&event, Some(&state), true, true));
        fs::write(&output, "external edit").unwrap();
        assert!(is_relevant(&event, Some(&state), true, true));
        // Removing a live committed source output triggers restoration.
        assert!(is_relevant(&remove, Some(&state), true, false));
        // An undemanded output has no committed digest, even when an external
        // write leaves the same bytes on disk. It must reach conflict cleanup.
        state.actions.clear();
        state.output_locations.clear();
        assert!(is_relevant(&event, Some(&state), true, true));
        // Removing a stale generated output already dropped by a successful
        // build does not trigger a redundant no-op rebuild, while removal
        // after a failed build still retries conflict resolution.
        assert!(!is_relevant(&remove, Some(&state), true, false));
        assert!(is_relevant(&remove, Some(&state), false, false));
        // Ordinary watch retains its existing event contract.
        assert!(!is_relevant(&event, None, false, false));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workspace_events_use_the_owning_package_and_selected_config() {
        let dir = crate::test_support::TempDir::new("watch-event-scope");
        let root = dir.path().to_path_buf();
        let paths = WatchPaths {
            root: root.clone(),
            root_package: "app".into(),
            output_packages: ["app".into(), "member".into()].into(),
            pub_root: root.clone(),
            graph_path: root.join("graph"),
            packages: vec![
                ("app".into(), root.clone()),
                ("member".into(), root.join("member")),
                ("builder".into(), root.join("builder")),
            ],
            sources: None,
        };
        let generated = GeneratedOutputs {
            source_patterns: vec![".gen".into()],
            ..Default::default()
        };
        let mut state = GraphState::default();
        for asset in ["app|lib/a.gen", "member|lib/b.gen", "member|lib/a.final"] {
            state.output_locations.insert(asset.into(), false);
        }
        state
            .output_locations
            .insert("member|lib/cache.gen".into(), true);
        let classify = |path: &str, selected, kind| {
            let event = Event::new(kind).add_path(root.join(path));
            let context = EventContext {
                workspace: &paths,
                generated_outputs: &generated,
                selected_config: selected,
                previous_state: Some(&state),
                last_build_succeeded: true,
                filtered: false,
            };
            (
                context.is_configuration(&event),
                context.is_relevant(&event),
            )
        };
        let modify = EventKind::Modify(ModifyKind::Any);
        let selected = Some("build.alt.yaml");
        for path in [
            "build.alt.yaml",
            "build.yaml",
            "member.build.yaml",
            "builder.build.yaml",
            "member/build.yaml",
            "builder/build.yaml",
            "pubspec.yaml",
            "member/pubspec.yaml",
            "builder/pubspec.yaml",
        ] {
            assert_eq!(classify(path, selected, modify), (true, true), "{path}");
        }
        assert_eq!(classify("build.yaml", None, modify), (true, true));
        assert_eq!(classify("build.alt.yaml", None, modify), (false, false));
        for path in ["build.other.yaml", "unknown.build.yaml"] {
            assert_eq!(classify(path, selected, modify), (false, false), "{path}");
        }
        // Nested files that merely resemble configuration are ordinary sources.
        for path in [
            "member/build.alt.yaml",
            "member/builder.build.yaml",
            "member/lib/schema.build.yaml",
            "lib/member.build.yaml",
        ] {
            assert_eq!(classify(path, selected, modify), (false, true), "{path}");
        }
        for path in [
            "member/lib/a.gen",
            "member/lib/cache.gen",
            "lib/outside-scope.gen",
            "builder/lib/a.gen",
            "member/lib/a.dart",
        ] {
            assert_eq!(classify(path, selected, modify), (false, true), "{path}");
        }
        // The post-process output has no matching suffix or pattern.
        for path in ["lib/a.gen", "member/lib/b.gen", "member/lib/a.final"] {
            assert_eq!(classify(path, selected, modify), (false, false), "{path}");
            for kind in [
                EventKind::Remove(notify::event::RemoveKind::File),
                EventKind::Modify(ModifyKind::Name(RenameMode::From)),
            ] {
                assert_eq!(classify(path, selected, kind), (false, true), "{path}");
            }
        }
        let edit = Event::new(modify).add_path(root.join("member/lib/b.gen"));
        let context = EventContext {
            workspace: &paths,
            generated_outputs: &generated,
            selected_config: selected,
            previous_state: None,
            last_build_succeeded: false,
            filtered: false,
        };
        assert!(context.is_relevant(&edit));
    }

    #[test]
    fn selected_config_uses_deepest_package_with_parent_and_child_dependencies() {
        let parent =
            std::env::temp_dir().join(format!("accelerator-watch-packages-{}", std::process::id()));
        let root = parent.join("example");
        fs::create_dir_all(root.join(".dart_tool")).unwrap();
        fs::write(root.join("pubspec.yaml"), "name: example\n").unwrap();
        fs::write(
            root.join(".dart_tool/package_config.json"),
            r#"{"configVersion":2,"packages":[{"name":"parent","rootUri":"../../"},{"name":"child","rootUri":"../build.dir/"}]}"#,
        )
        .unwrap();
        let workspace = Workspace::load(root).unwrap();
        let workspace = WatchPaths::new(&workspace, BTreeSet::new());
        let root_config = workspace.root.join("build.named.yaml");
        assert_eq!(
            configuration_package_root(&workspace, &root_config),
            Some(workspace.root.clone())
        );
        let root_event =
            Event::new(EventKind::Modify(notify::event::ModifyKind::Any)).add_path(root_config);
        assert!(is_configuration_event(
            &workspace,
            &root_event,
            Some("build.named.yaml")
        ));
        let graph_event = Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
            .add_path(workspace.root.join(".dart_tool/package_graph.json"));
        assert!(is_configuration_event(&workspace, &graph_event, None));
        let pubspec_event = Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
            .add_path(workspace.root.join("build.dir/pubspec.yaml"));
        assert!(is_configuration_event(&workspace, &pubspec_event, None));
        let child_config = workspace.root.join("build.dir/name.yaml");
        assert_eq!(
            configuration_package_root(&workspace, &child_config),
            Some(workspace.root.join("build.dir"))
        );
        let child_event =
            Event::new(EventKind::Modify(notify::event::ModifyKind::Any)).add_path(child_config);
        assert!(!is_configuration_event(
            &workspace,
            &child_event,
            Some("build.dir/name.yaml")
        ));
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn watch_reads_explicit_extensions_without_flattened_fields() {
        let root =
            std::env::temp_dir().join(format!("accelerator-watch-manifest-{}", std::process::id()));
        let state = root.join(".dart_tool/build_runner_accelerator");
        fs::create_dir_all(&state).unwrap();
        let path = root.join("lib/model.g.dart");
        let manifest_path = state.join("builder-manifest.json");
        fs::write(&manifest_path, r#"{"version":9,"builders":[{"build_to":"source","extensions":[{"input_suffix":".dart","output_suffixes":[".g.dart"]}]}]}"#).unwrap();
        assert!(GeneratedOutputs::load(&root, None, None, false).matches(&root, &path, "app"));
        fs::write(&manifest_path, r#"{"version":8,"builders":[{"build_to":"source","output_suffix":".g.dart","output_suffixes":[".g.dart"]}]}"#).unwrap();
        assert!(!GeneratedOutputs::load(&root, None, None, false).matches(&root, &path, "app"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn watch_generated_outputs_ignores_disabled_definitions() {
        use crate::builder::{
            BuilderDefinition, BuilderExtension, ConfiguredBuilder, InputMatch, RustBuildConfig,
        };
        use std::collections::BTreeMap;
        use std::sync::Arc;

        let enabled_def = Arc::new(BuilderDefinition {
            id: "app:enabled".to_owned(),
            kind: BuilderKind::Normal,
            extensions: vec![BuilderExtension {
                input_suffix: ".dart".to_owned(),
                input_match: InputMatch::Suffix,
                input_is_anchored: false,
                output_suffixes: vec![".g.dart".to_owned()],
            }],
            post_process_input_extensions: Vec::new(),
            build_to: BuildTo::Source,
            phase: 0,
            is_optional: false,
            output_is_optional: false,
            adds_to_library: false,
            required_input_suffixes: Vec::new(),
            excluded_input_suffixes: Vec::new(),
            applies_builder: None,
            triggers: Vec::new(),
        });
        let disabled_def = Arc::new(BuilderDefinition {
            id: "app:disabled".to_owned(),
            extensions: vec![BuilderExtension {
                input_suffix: ".txt".to_owned(),
                input_match: InputMatch::Suffix,
                input_is_anchored: false,
                output_suffixes: vec![".meta.txt".to_owned()],
            }],
            ..(*enabled_def).clone()
        });
        let config = RustBuildConfig {
            asset_sources: None,
            builders: vec![ConfiguredBuilder {
                definition: enabled_def.clone(),
                target: "app:app".to_owned(),
                package: "app".to_owned(),
                is_root: true,
                target_order: 0,
                target_dependencies: None,
                package_dependencies: None,
                phase: 0,
                excluded_input_suffixes: Vec::new(),
                generate_for: vec!["lib/**".to_owned()],
                generate_for_exclude: Vec::new(),
                target_sources: vec!["**".to_owned()],
                target_sources_exclude: Vec::new(),
                options: serde_json::Map::new(),
                runtime_extensions: None,
                runtime_post_process_input_extensions: None,
                part_directive_suffix: None,
            }],
            worker_entrypoint: None,
            manifest_signature: None,
            trigger_digest: None,
            definitions: BTreeMap::from([
                (enabled_def.id.clone(), enabled_def),
                (disabled_def.id.clone(), disabled_def),
            ]),
        };

        let root = Path::new("/workspace");
        let generated = GeneratedOutputs::load(root, Some(&config), None, false);
        assert!(generated.matches(root, &root.join("lib/model.g.dart"), "app"));
        assert!(!generated.matches(root, &root.join("lib/rules.meta.txt"), "app"));
    }

    #[test]
    fn watch_batch_record_handles_renames_multi_path_config_and_filtered_conflicts() {
        let (_dir, workspace) =
            crate::test_support::TempDir::workspace("watch-batch-record", "app").unwrap();
        let root = workspace.root.clone();
        let paths = WatchPaths::new(&workspace, BTreeSet::new());
        let generated = GeneratedOutputs {
            source_patterns: vec![".final".into()],
            ..Default::default()
        };
        let existing = root.join("lib/existing.dart");
        let renamed_to = root.join("lib/new.dart");
        let committed = root.join("lib/committed.final");
        let conflict = root.join("lib/conflict.final");
        fs::write(&existing, "// existing").unwrap();
        fs::write(&renamed_to, "// new").unwrap();
        fs::write(&committed, "generated").unwrap();
        fs::write(&conflict, "external").unwrap();

        let mut state = GraphState::default();
        state
            .output_locations
            .insert("app|lib/committed.final".into(), false);
        state.actions.insert(
            "producer".into(),
            crate::graph::ActionState {
                outputs: vec!["app|lib/committed.final".into()],
                output_digests: [(
                    "app|lib/committed.final".into(),
                    crate::digest::digest_bytes(b"generated"),
                )]
                .into(),
                ..Default::default()
            },
        );
        let context = EventContext {
            workspace: &paths,
            generated_outputs: &generated,
            selected_config: Some("build.alt.yaml"),
            previous_state: Some(&state),
            last_build_succeeded: true,
            filtered: true,
        };

        let mut batch = WatchBatch::default();
        assert!(
            !batch.record(
                &context,
                &Event::new(EventKind::Modify(ModifyKind::Any))
                    .add_path(root.join(".dart_tool/noise.tmp")),
            )
        );
        assert!(
            !batch.record(
                &context,
                &Event::new(EventKind::Access(notify::event::AccessKind::Any))
                    .add_path(existing.clone()),
            )
        );
        assert!(!batch.record(
            &context,
            &Event::new(EventKind::Modify(ModifyKind::Any)).add_path(committed.clone()),
        ));
        assert_eq!(batch, WatchBatch::default());

        assert!(
            batch.record(
                &context,
                &Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
                    .add_path(root.join("lib/./old.dart"))
                    .add_path(root.join("lib/../lib/new.dart")),
            )
        );
        assert!(!batch.configuration_changed);
        assert_eq!(
            batch.changes.paths,
            BTreeSet::from([root.join("lib/old.dart"), renamed_to.clone()])
        );
        assert_eq!(
            batch.changes.added_paths,
            BTreeSet::from([renamed_to.clone()])
        );

        assert!(
            batch.record(
                &context,
                &Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Any)))
                    .add_path(root.join("lib/./existing.dart"))
                    .add_path(root.join("lib/missing.dart"))
                    .add_path(root.join("lib")),
            )
        );
        assert!(!batch.configuration_changed);
        assert!(batch.changes.paths.contains(&existing));
        assert!(batch.changes.paths.contains(&root.join("lib/missing.dart")));
        assert!(batch.changes.paths.contains(&root.join("lib")));
        assert_eq!(
            batch.changes.added_paths,
            BTreeSet::from([renamed_to.clone(), existing.clone()])
        );

        // Undemanded filtered output collision and externally edited committed output.
        assert!(
            batch.record(
                &context,
                &Event::new(EventKind::Create(notify::event::CreateKind::File))
                    .add_path(root.join("lib/./conflict.final")),
            )
        );
        fs::write(&committed, "external conflict").unwrap();
        assert!(batch.record(
            &context,
            &Event::new(EventKind::Modify(ModifyKind::Any)).add_path(committed.clone()),
        ));
        assert!(batch.changes.paths.contains(&conflict));
        assert!(batch.changes.paths.contains(&committed));
        assert_eq!(
            batch.changes.added_paths,
            BTreeSet::from([renamed_to, existing, conflict])
        );

        // Multi-path event containing a selected config flips configuration_changed,
        // and later non-configuration events preserve that flag.
        assert!(
            batch.record(
                &context,
                &Event::new(EventKind::Modify(ModifyKind::Any))
                    .add_path(root.join("lib/other.dart"))
                    .add_path(root.join("./build.alt.yaml")),
            )
        );
        assert!(batch.configuration_changed);
        assert!(batch.changes.paths.contains(&root.join("lib/other.dart")));
        assert!(batch.changes.paths.contains(&root.join("build.alt.yaml")));

        assert!(batch.record(
            &context,
            &Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.join("lib/after.dart")),
        ));
        assert!(batch.configuration_changed);
        assert!(batch.changes.paths.contains(&root.join("lib/after.dart")));
    }

    #[test]
    fn irrelevant_events_and_debounce_errors_do_not_extend_quiet_deadline() {
        use std::cell::Cell;
        use std::collections::VecDeque;

        let (_dir, workspace) =
            crate::test_support::TempDir::workspace("watch-quiet-deadline", "app").unwrap();
        let root = workspace.root.clone();
        let paths = WatchPaths::new(&workspace, BTreeSet::new());
        let generated = GeneratedOutputs {
            source_patterns: vec![".final".into()],
            ..Default::default()
        };
        let committed = root.join("lib/committed.final");
        fs::write(&committed, "generated").unwrap();
        let mut state = GraphState::default();
        state
            .output_locations
            .insert("app|lib/committed.final".into(), false);
        state.actions.insert(
            "producer".into(),
            crate::graph::ActionState {
                outputs: vec!["app|lib/committed.final".into()],
                output_digests: [(
                    "app|lib/committed.final".into(),
                    crate::digest::digest_bytes(b"generated"),
                )]
                .into(),
                ..Default::default()
            },
        );
        let context = EventContext {
            workspace: &paths,
            generated_outputs: &generated,
            selected_config: None,
            previous_state: Some(&state),
            last_build_succeeded: true,
            filtered: true,
        };

        let now = Cell::new(Instant::now());
        let mut initial = VecDeque::from([
            Ok(Event::new(EventKind::Modify(ModifyKind::Any))
                .add_path(root.join(".dart_tool/ignored.txt"))),
            Ok(Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.join("lib/a.dart"))),
        ]);
        let mut debounced = VecDeque::from([
            (
                Duration::from_millis(10),
                Ok(Ok(Event::new(EventKind::Modify(ModifyKind::Any))
                    .add_path(root.join(".dart_tool/aot.dill")))),
            ),
            (
                Duration::from_millis(2),
                Ok(Ok(
                    Event::new(EventKind::Modify(ModifyKind::Any)).add_path(committed)
                )),
            ),
            (
                Duration::from_millis(1),
                Ok(Err(notify::Error::generic("transient watcher error"))),
            ),
            (
                Duration::from_millis(2),
                Err(mpsc::RecvTimeoutError::Timeout),
            ),
        ]);
        let mut observed_timeouts = Vec::new();
        let batch = wait_for_relevant_event_with(
            &context,
            None,
            || now.get(),
            || initial.pop_front().ok_or(mpsc::RecvError),
            |timeout| {
                observed_timeouts.push(timeout);
                let (elapsed, outcome) = debounced.pop_front().unwrap();
                now.set(now.get() + elapsed);
                outcome
            },
        )
        .unwrap();

        assert_eq!(
            observed_timeouts,
            vec![
                Duration::from_millis(15),
                Duration::from_millis(5),
                Duration::from_millis(3),
                Duration::from_millis(2),
            ]
        );
        assert!(!batch.configuration_changed);
        assert_eq!(
            batch.changes.paths,
            BTreeSet::from([root.join("lib/a.dart")])
        );
        assert!(batch.changes.added_paths.is_empty());
    }

    #[test]
    fn debounce_coalesces_burst_restores_longer_window_and_caps_at_deadline() {
        use std::cell::Cell;
        use std::collections::VecDeque;

        let (_dir, workspace) =
            crate::test_support::TempDir::workspace("watch-debounce-burst", "app").unwrap();
        let root = workspace.root.clone();
        let paths = WatchPaths::new(&workspace, BTreeSet::new());
        let generated = GeneratedOutputs {
            source_patterns: vec![".final".into()],
            ..Default::default()
        };
        let existing = root.join("lib/existing.dart");
        let conflict = root.join("lib/conflict.final");
        fs::write(&existing, "// existing").unwrap();
        fs::write(&conflict, "external").unwrap();
        let state = GraphState::default();
        let context = EventContext {
            workspace: &paths,
            generated_outputs: &generated,
            selected_config: None,
            previous_state: Some(&state),
            last_build_succeeded: true,
            filtered: true,
        };

        let now = Cell::new(Instant::now());
        let mut initial = VecDeque::from([Ok(
            Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.join("lib/a.dart"))
        )]);
        let mut debounced = VecDeque::from([
            (
                Duration::from_millis(10),
                Ok(Ok(Event::new(EventKind::Modify(ModifyKind::Name(
                    RenameMode::Both,
                )))
                .add_path(root.join("lib/./old.dart"))
                .add_path(root.join("lib/new.dart")))),
            ),
            (
                Duration::from_millis(40),
                Ok(Ok(Event::new(EventKind::Modify(ModifyKind::Any))
                    .add_path(root.join(".dart_tool/ignored.tmp")))),
            ),
            (
                Duration::from_millis(60),
                Ok(Ok(Event::new(EventKind::Modify(ModifyKind::Name(
                    RenameMode::Any,
                )))
                .add_path(root.join("lib/./existing.dart"))
                .add_path(root.join("lib/missing.dart"))
                .add_path(root.join("build.yaml")))),
            ),
            (
                Duration::from_millis(50),
                Ok(Ok(Event::new(EventKind::Create(
                    notify::event::CreateKind::File,
                ))
                .add_path(conflict.clone()))),
            ),
            (
                Duration::from_millis(200),
                Err(mpsc::RecvTimeoutError::Timeout),
            ),
        ]);
        let mut observed_timeouts = Vec::new();
        let batch = wait_for_relevant_event_with(
            &context,
            None,
            || now.get(),
            || initial.pop_front().ok_or(mpsc::RecvError),
            |timeout| {
                observed_timeouts.push(timeout);
                let (elapsed, outcome) = debounced.pop_front().unwrap();
                now.set(now.get() + elapsed);
                outcome
            },
        )
        .unwrap();

        assert_eq!(
            observed_timeouts,
            vec![
                Duration::from_millis(15),
                Duration::from_millis(200),
                Duration::from_millis(160),
                Duration::from_millis(200),
                Duration::from_millis(200),
            ]
        );
        assert!(batch.configuration_changed);
        assert_eq!(
            batch.changes.paths,
            BTreeSet::from([
                root.join("lib/a.dart"),
                root.join("lib/old.dart"),
                root.join("lib/new.dart"),
                existing.clone(),
                root.join("lib/missing.dart"),
                root.join("build.yaml"),
                conflict.clone(),
            ])
        );
        assert_eq!(
            batch.changes.added_paths,
            BTreeSet::from([root.join("lib/new.dart"), existing, conflict])
        );

        // Sustained relevant bursts stop at the absolute deadline.
        let now = Cell::new(Instant::now());
        let mut initial = VecDeque::from([Ok(
            Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.join("lib/a.dart"))
        )]);
        let mut steps = 0usize;
        let capped = wait_for_relevant_event_with(
            &context,
            Some(50),
            || now.get(),
            || initial.pop_front().ok_or(mpsc::RecvError),
            |_| {
                steps += 1;
                now.set(now.get() + Duration::from_secs(1));
                Ok(Ok(Event::new(EventKind::Modify(ModifyKind::Any))
                    .add_path(root.join("lib/a.dart"))))
            },
        )
        .unwrap();
        assert_eq!(steps, 2);
        assert_eq!(
            capped.changes.paths,
            BTreeSet::from([root.join("lib/a.dart")])
        );
    }

    #[test]
    fn wait_for_relevant_event_propagates_initial_errors_and_ignores_debounce_errors() {
        let (_dir, workspace) =
            crate::test_support::TempDir::workspace("watch-channel-errors", "app").unwrap();
        let root = workspace.root.clone();
        let paths = WatchPaths::new(&workspace, BTreeSet::new());
        let generated = GeneratedOutputs::default();
        let context = EventContext {
            workspace: &paths,
            generated_outputs: &generated,
            selected_config: None,
            previous_state: None,
            last_build_succeeded: true,
            filtered: false,
        };

        let (sender, receiver) = mpsc::channel();
        sender
            .send(Err(notify::Error::generic("initial watcher failure")))
            .unwrap();
        assert!(wait_for_relevant_event(&receiver, &context, Some(20)).is_err());

        let (sender, receiver) = mpsc::channel();
        drop(sender);
        assert!(wait_for_relevant_event(&receiver, &context, Some(20)).is_err());

        let (sender, receiver) = mpsc::channel();
        sender
            .send(Ok(
                Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.join("lib/a.dart"))
            ))
            .unwrap();
        sender
            .send(Err(notify::Error::generic("ignored debounce error")))
            .unwrap();
        sender
            .send(Ok(Event::new(EventKind::Modify(ModifyKind::Name(
                RenameMode::Both,
            )))
            .add_path(root.join("lib/./old.dart"))
            .add_path(root.join("lib/new.dart"))))
            .unwrap();
        drop(sender);
        let batch = wait_for_relevant_event(&receiver, &context, Some(50)).unwrap();
        assert!(!batch.configuration_changed);
        assert_eq!(
            batch.changes.paths,
            BTreeSet::from([
                root.join("lib/a.dart"),
                root.join("lib/old.dart"),
                root.join("lib/new.dart"),
            ])
        );
        assert_eq!(
            batch.changes.added_paths,
            BTreeSet::from([root.join("lib/new.dart")])
        );
    }
}
