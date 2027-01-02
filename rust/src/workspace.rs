pub(crate) use bra_core::glob::{
    asset_matches_glob, glob_candidates, is_discoverable_file, lower_bound,
};
pub use bra_core::glob::{glob_literal_prefix, matches_glob};
pub(crate) use bra_core::path_util::{canonicalize, percent_decode_strict, resolve_uri};
pub(crate) use bra_model::asset_sources::{AssetSources, PackageSources, matches_asset_sources};

use crate::builder::BuildTo;
use crate::digest::digest_bytes;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

#[derive(Debug, Clone, Copy, Default)]
pub struct WorkspaceReadMetrics {
    pub asset_read_cache_hits: u64,
    pub asset_read_cache_misses: u64,
}

type FindAssetsCache = HashMap<String, HashMap<String, Arc<[String]>>>;
type PackageManifestFiles = [Option<Vec<u8>>; 2];
type PackageManifestResults = Vec<io::Result<PackageManifestFiles>>;

/// Build-scoped asset enumeration and glob caches. `clear_asset_caches` swaps
/// the outer `Arc` under a single short lock so in-flight scans started before
/// a clear can only populate the unreachable prior cache instance.
#[derive(Debug, Default)]
struct BuildAssetCaches {
    asset_index: RwLock<HashMap<String, Arc<[String]>>>,
    package_scan_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    find_assets_cache: RwLock<FindAssetsCache>,
}

impl BuildAssetCaches {
    fn get_or_init_package_index(
        &self,
        package: &str,
        scan: impl FnOnce() -> io::Result<Vec<String>>,
    ) -> io::Result<Arc<[String]>> {
        if let Some(assets) = self
            .asset_index
            .read()
            .map_err(|_| io::Error::other("asset index lock is poisoned"))?
            .get(package)
        {
            return Ok(Arc::clone(assets));
        }

        let scan_lock = {
            let mut locks = self
                .package_scan_locks
                .lock()
                .map_err(|_| io::Error::other("package scan lock table is poisoned"))?;
            if let Some(lock) = locks.get(package) {
                Arc::clone(lock)
            } else {
                let lock = Arc::new(Mutex::new(()));
                locks.insert(package.to_owned(), Arc::clone(&lock));
                lock
            }
        };
        let _scan_guard = scan_lock
            .lock()
            .map_err(|_| io::Error::other("package scan mutex is poisoned"))?;

        if let Some(assets) = self
            .asset_index
            .read()
            .map_err(|_| io::Error::other("asset index lock is poisoned"))?
            .get(package)
        {
            return Ok(Arc::clone(assets));
        }

        let mut assets = scan()?;
        assets.sort();
        assets.dedup();
        let assets: Arc<[String]> = Arc::from(assets);
        self.asset_index
            .write()
            .map_err(|_| io::Error::other("asset index lock is poisoned"))?
            .insert(package.to_owned(), Arc::clone(&assets));
        Ok(assets)
    }
}

#[derive(Debug, Clone)]
pub struct Workspace {
    pub root: PathBuf,
    pub root_package: String,
    pub_root: PathBuf,
    packages: BTreeMap<String, PathBuf>,
    compiler_packages: BTreeMap<String, PathBuf>,
    sources: Arc<OnceLock<Arc<AssetSources>>>,
    external_packages: Arc<OnceLock<Arc<BTreeSet<String>>>>,
    package_config_identity: String,
    package_config_contents: Arc<String>,
    compiler_config_path: PathBuf,
    compiler_config_contents: Arc<String>,
    asset_caches: Arc<RwLock<Arc<BuildAssetCaches>>>,
    // Lookup-only cache: iteration order is never observed, so a hash
    // map serves the per-build read sharing better than an ordered map.
    asset_read_cache: Arc<Mutex<HashMap<String, Arc<Vec<u8>>>>>,
    asset_read_cache_hits: Arc<AtomicU64>,
    asset_read_cache_misses: Arc<AtomicU64>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PackageConfigFile {
    #[serde(rename = "buildRunnerAcceleratorCompileIsolation", default)]
    compile_isolation: Option<String>,
    #[serde(rename = "configVersion")]
    config_version: Option<u32>,
    packages: Vec<PackageConfigEntry>,
    // Validate unknown metadata as JSON values too. Ignoring it would accept
    // invalid surrogates/out-of-range numbers rejected by the previous DOM pass.
    #[serde(flatten)]
    _extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct PackageConfigEntry {
    name: String,
    #[serde(rename = "rootUri")]
    root_uri: String,
    #[serde(rename = "packageUri", default)]
    package_uri: String,
    #[serde(rename = "languageVersion", default)]
    language_version: String,
    #[serde(flatten)]
    _extra: BTreeMap<String, serde_json::Value>,
}

impl PackageConfigFile {
    pub(crate) fn runner_root(&self, config_dir: &Path) -> Option<PathBuf> {
        self.packages
            .iter()
            .find(|entry| entry.name == "build_runner")
            .map(|entry| resolve_uri(config_dir, &entry.root_uri))
    }
}

impl Workspace {
    /// Begin a preparation unit. Reload at dependency/configuration boundaries
    /// (including watch cycles); pass this Workspace to compiler preparation
    /// within the unit so the runner copy is prepared and fully validated once.
    pub fn load(root: PathBuf) -> io::Result<Self> {
        let root = canonicalize(root)?;
        let root_package = package_name(&root.join("pubspec.yaml"))?;
        let prepared = crate::runner_compatibility::prepare(&root)?;
        let compiler_config = prepared
            .compiler
            .as_ref()
            .map(|(config, _)| config)
            .unwrap_or(&prepared.original);
        let package_config_identity = stable_package_config_identity(compiler_config);
        let config_dir = prepared
            .path
            .parent()
            .ok_or_else(|| io::Error::other("package_config.json has no parent"))?;

        // A compile-only backport must not change builder-visible dependency
        // bytes, source enumeration, or package paths.
        let original_path = prepared.pub_root.join(".dart_tool/package_config.json");
        let mut packages = BTreeMap::new();
        for entry in &prepared.original.packages {
            packages.insert(
                entry.name.clone(),
                resolve_uri(original_path.parent().unwrap(), &entry.root_uri),
            );
        }
        packages.insert(root_package.clone(), root.clone());
        let mut compiler_packages = BTreeMap::new();
        let original_contents = Arc::new(prepared.contents);
        let (parsed, compiler_contents) = match prepared.compiler {
            Some((config, contents)) => (config, Arc::new(contents)),
            None => (prepared.original, Arc::clone(&original_contents)),
        };
        for entry in parsed.packages {
            compiler_packages.insert(entry.name, resolve_uri(config_dir, &entry.root_uri));
        }
        compiler_packages.insert(root_package.clone(), root.clone());

        Ok(Self {
            root,
            root_package,
            pub_root: prepared.pub_root,
            packages,
            compiler_packages,
            sources: Arc::new(OnceLock::new()),
            external_packages: Arc::new(OnceLock::new()),
            package_config_identity,
            package_config_contents: original_contents,
            compiler_config_path: prepared.path,
            compiler_config_contents: compiler_contents,
            asset_caches: Arc::new(RwLock::new(Arc::new(BuildAssetCaches::default()))),
            asset_read_cache: Arc::new(Mutex::new(HashMap::new())),
            asset_read_cache_hits: Arc::new(AtomicU64::new(0)),
            asset_read_cache_misses: Arc::new(AtomicU64::new(0)),
        })
    }

    pub(crate) fn pub_resolution_root(&self) -> &Path {
        &self.pub_root
    }

    /// Reuse this read for graph identity while rejecting a stale resolution.
    /// Keep the original text, not another digest or parsed copy, for comparison.
    pub(crate) fn read_package_config(&self) -> io::Result<Vec<u8>> {
        let bytes = fs::read(self.pub_root.join(".dart_tool/package_config.json"))?;
        if bytes != self.package_config_contents.as_bytes() {
            return Err(io::Error::other(
                "package_config.json changed after workspace preparation; rerun after dependency resolution finishes",
            ));
        }
        Ok(bytes)
    }

    /// Captured compiler selection; do not reselect a mutable global file when
    /// compiling an artifact under this Workspace's identity.
    pub(crate) fn compiler_package_config(&self) -> (&Path, &str) {
        (
            &self.compiler_config_path,
            self.compiler_config_contents.as_str(),
        )
    }

    pub fn builder_manifest_fingerprint(&self) -> io::Result<String> {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"build-runner-accelerator-manifest-v4\0");
        hasher.update(self.package_config_identity.as_bytes());
        hasher.update(&[0]);
        match fs::read(self.pub_root.join("pubspec.lock")) {
            Ok(contents) => {
                hasher.update(&normalize_text_bytes(&contents));
                hasher.update(&[0xfe]);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        // Pub's roots and direct dependency graph can change while the
        // package configuration and lockfile remain byte-identical. Those
        // roots determine the workspace output packages and builder scope.
        match fs::read(self.pub_root.join(".dart_tool/package_graph.json")) {
            Ok(contents) => {
                hasher.update(&[1]);
                hasher.update(&normalize_text_bytes(&contents));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                hasher.update(&[0]);
            }
            Err(error) => return Err(error),
        }
        hasher.update(&[0xfd]);
        const PARALLEL_THRESHOLD: usize = 16;
        const MAX_WORKERS: usize = 8;
        let workers = if self.packages.len() < PARALLEL_THRESHOLD {
            1
        } else {
            std::thread::available_parallelism()
                .map(|count| count.get())
                .unwrap_or(1)
                .clamp(1, MAX_WORKERS)
                .min(self.packages.len())
        };
        if workers <= 1 {
            for (package, root) in &self.packages {
                hash_package_manifest_entry(&mut hasher, package, &read_package_manifests(root)?);
            }
        } else {
            let packages: Vec<(&str, &Path)> = self
                .packages
                .iter()
                .map(|(package, root)| (package.as_str(), root.as_path()))
                .collect();
            let chunk_size = packages.len().div_ceil(workers);
            let chunks: Vec<&[(&str, &Path)]> = packages.chunks(chunk_size).collect();
            let results: Vec<PackageManifestResults> = std::thread::scope(|scope| {
                enum ChunkOutcome<'scope> {
                    Spawned(std::thread::ScopedJoinHandle<'scope, PackageManifestResults>),
                    Inline(PackageManifestResults),
                }
                let mut outcomes = Vec::with_capacity(chunks.len());
                for chunk in chunks {
                    let spawned = std::thread::Builder::new().spawn_scoped(scope, move || {
                        chunk
                            .iter()
                            .map(|(_, root)| read_package_manifests(root))
                            .collect()
                    });
                    match spawned {
                        Ok(handle) => outcomes.push(ChunkOutcome::Spawned(handle)),
                        Err(_) => {
                            let inline = chunk
                                .iter()
                                .map(|(_, root)| read_package_manifests(root))
                                .collect();
                            outcomes.push(ChunkOutcome::Inline(inline));
                        }
                    }
                }
                outcomes
                    .into_iter()
                    .map(|outcome| match outcome {
                        ChunkOutcome::Spawned(handle) => {
                            handle.join().expect("manifest fingerprint worker panicked")
                        }
                        ChunkOutcome::Inline(entries) => entries,
                    })
                    .collect()
            });
            for ((package, _), files) in packages.iter().zip(results.into_iter().flatten()) {
                hash_package_manifest_entry(&mut hasher, package, &files?);
            }
        }
        Ok(crate::digest::format_blake3(&hasher.finalize()))
    }

    pub(crate) fn package_config_identity(&self) -> &str {
        &self.package_config_identity
    }

    /// Convert an absolute compiler dependency path into a machine-independent
    /// identity so AOT metadata can be restored on another CI runner.
    pub(crate) fn logical_dependency_key(&self, path: &Path) -> Option<String> {
        let path = canonicalize(path).ok()?;
        if let Ok(relative) = path.strip_prefix(&self.root) {
            // Compatibility package roots are workspace-local setup state, but
            // their compiler identity must survive a workspace relocation.
            if !relative.starts_with(".dart_tool/build_runner_accelerator/runner-compat")
                && !relative.starts_with(".dart_tool/build_runner_accelerator/compile-isolation")
            {
                return Some(format!("workspace:{}", normalized_relative_path(relative)));
            }
        }

        let mut best = None;
        for (package, package_root) in &self.compiler_packages {
            let Ok(package_root) = canonicalize(package_root) else {
                continue;
            };
            let Ok(relative) = path.strip_prefix(&package_root) else {
                continue;
            };
            let depth = package_root.components().count();
            let key = format!("package:{package}:{}", normalized_relative_path(relative));
            if best
                .as_ref()
                .is_none_or(|(best_depth, _)| depth > *best_depth)
            {
                best = Some((depth, key));
            }
        }
        best.map(|(_, key)| key)
    }

    /// Resolve an identity emitted by [`logical_dependency_key`] against the
    /// current workspace and package roots.
    pub(crate) fn resolve_logical_dependency(&self, key: &str) -> Option<PathBuf> {
        if let Some(relative) = key.strip_prefix("workspace:") {
            return safe_relative_path(&self.root, relative);
        }
        let rest = key.strip_prefix("package:")?;
        let (package, relative) = rest.split_once(':')?;
        let root = self.compiler_packages.get(package)?;
        safe_relative_path(root, relative)
    }

    pub fn package_root(&self, package: &str) -> io::Result<&Path> {
        self.packages
            .get(package)
            .map(PathBuf::as_path)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("unknown package: {package}"),
                )
            })
    }

    pub(crate) fn packages(&self) -> impl Iterator<Item = (&str, &Path)> {
        self.packages
            .iter()
            .map(|(package, root)| (package.as_str(), root.as_path()))
    }

    /// Returns the package names whose resolved root lies strictly within
    /// the pub cache's hosted or git trees, where pub addresses entries by
    /// version or commit. Returns an empty set when the pub cache location
    /// cannot be determined, failing closed so mutable path/local
    /// dependencies are never treated as immutable external packages. A
    /// checkout that merely sits inside the cache directory (a `path:`
    /// override, a workspace under a custom `PUB_CACHE`) does not qualify:
    /// only the hosted/git layout is evidence of pub resolution.
    pub(crate) fn external_packages(&self) -> Arc<BTreeSet<String>> {
        Arc::clone(self.external_packages.get_or_init(|| {
            Arc::new(self.packages_within_pub_cache(pub_cache_directory().as_deref()))
        }))
    }

    fn packages_within_pub_cache(&self, pub_cache: Option<&Path>) -> BTreeSet<String> {
        let Some(pub_cache) = pub_cache.and_then(|cache| canonicalize(cache).ok()) else {
            return BTreeSet::new();
        };
        let trees = [pub_cache.join("hosted"), pub_cache.join("git")];
        self.packages
            .iter()
            .filter(|(_, root)| {
                canonicalize(root)
                    .is_ok_and(|root| trees.iter().any(|tree| path_is_within(tree, &root)))
            })
            .map(|(package, _)| package.clone())
            .collect()
    }

    pub fn package_roots(&self) -> Vec<PathBuf> {
        let mut roots = self.packages.values().cloned().collect::<Vec<_>>();
        roots.sort();
        roots.dedup();
        roots
    }

    pub fn path_for_asset(&self, asset: &str) -> io::Result<PathBuf> {
        let (package, path) = split_asset(asset)?;
        let root = self.package_root(package)?;
        validate_relative_path(path)?;
        Ok(root.join(path))
    }

    pub(crate) fn configure_sources(&self, sources: Option<&Arc<AssetSources>>) {
        if let Some(sources) = sources {
            self.sources.get_or_init(|| Arc::clone(sources));
        }
    }

    pub(crate) fn asset_sources(&self) -> Option<&Arc<AssetSources>> {
        self.sources.get()
    }

    pub(crate) fn includes_build_implementation_sources(&self) -> bool {
        self.sources
            .get()
            .and_then(|sources| sources.get(&self.root_package))
            .is_some_and(|sources| {
                sources.may_include_under(".dart_tool/build/")
                    || sources.may_include_under(".dart_tool/build_runner_accelerator/")
            })
    }

    pub(crate) fn overlapping_watch_sources(&self) -> io::Result<Option<String>> {
        let Some(sources) = self.sources.get() else {
            return Ok(None);
        };
        let roots = sources
            .keys()
            .map(|package| Ok((package, canonicalize(self.package_root(package)?)?)))
            .collect::<io::Result<Vec<_>>>()?;
        for (parent, root) in &roots {
            for (child, nested) in &roots {
                if parent == child {
                    continue;
                }
                let Ok(relative) = nested.strip_prefix(root) else {
                    continue;
                };
                let relative = normalized_relative_path(relative);
                let prefix = if relative.is_empty() {
                    relative
                } else {
                    format!("{relative}/")
                };
                if sources[*parent].may_include_under(&prefix) {
                    return Ok(Some(format!(
                        "watch source sets may overlap packages {parent} and {child}; stock updates only the deepest package identity"
                    )));
                }
            }
        }
        Ok(None)
    }

    pub(crate) fn source_path_for_asset(&self, asset: &str) -> io::Result<PathBuf> {
        let (package, path) = split_asset(asset)?;
        if !self.is_source_path(package, path) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("asset not found: {asset}"),
            ));
        }
        self.path_for_asset(asset)
    }

    pub(crate) fn is_source_path(&self, package: &str, path: &str) -> bool {
        matches_asset_sources(self.sources.get().map(Arc::as_ref), package, path)
    }

    pub(crate) fn input_restrictions(&self) -> BTreeMap<String, Vec<String>> {
        self.sources
            .get()
            .into_iter()
            .flat_map(|sources| sources.iter())
            .filter_map(|(package, sources)| {
                sources
                    .public_assets
                    .as_ref()
                    .map(|patterns| (package.clone(), patterns.clone()))
            })
            .collect()
    }

    pub fn cache_path_for_asset(&self, asset: &str) -> io::Result<PathBuf> {
        let (package, path) = split_asset(asset)?;
        validate_relative_path(path)?;
        Ok(self
            .root
            .join(".dart_tool/build_runner_accelerator/cache")
            .join(package)
            .join(path))
    }

    /// Apply source visibility before probing either location. Only absence
    /// permits a cache fallback, including a dangling source symlink.
    pub(crate) fn read_source_or_cache<T>(
        &self,
        asset: &str,
        mut read: impl FnMut(&Path) -> io::Result<T>,
    ) -> io::Result<T> {
        match self
            .source_path_for_asset(asset)
            .and_then(|path| read(&path))
        {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                read(&self.cache_path_for_asset(asset)?)
            }
            result => result,
        }
    }

    /// Read an asset once per Workspace build and share the bytes across workers.
    ///
    /// The cache is deliberately scoped to this Workspace instance. A new
    /// Workspace is loaded for every build, and watch iterations therefore do
    /// not reuse bytes from a previous filesystem state.
    pub fn read_asset_or_cache_shared(&self, asset: &str) -> io::Result<Arc<Vec<u8>>> {
        if let Some(bytes) = self
            .asset_read_cache
            .lock()
            .map_err(|_| io::Error::other("asset read cache mutex is poisoned"))?
            .get(asset)
        {
            self.asset_read_cache_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(Arc::clone(bytes));
        }

        self.asset_read_cache_misses.fetch_add(1, Ordering::Relaxed);
        let bytes = self.read_source_or_cache(asset, |path| fs::read(path))?;
        self.cache_read_bytes(asset, bytes)
    }

    pub fn read_metrics(&self) -> WorkspaceReadMetrics {
        WorkspaceReadMetrics {
            asset_read_cache_hits: self.asset_read_cache_hits.load(Ordering::Relaxed),
            asset_read_cache_misses: self.asset_read_cache_misses.load(Ordering::Relaxed),
        }
    }

    pub fn asset_exists_or_cache(&self, asset: &str) -> io::Result<bool> {
        Ok(self.path_for_asset(asset)?.is_file() || self.cache_path_for_asset(asset)?.is_file())
    }

    pub fn asset_exists_at(&self, asset: &str, build_to: BuildTo) -> io::Result<bool> {
        let path = match build_to {
            BuildTo::Cache => self.cache_path_for_asset(asset)?,
            BuildTo::Source => self.path_for_asset(asset)?,
        };
        Ok(path.is_file())
    }

    pub fn list_package_assets(&self, package: &str) -> io::Result<Vec<(String, PathBuf)>> {
        let root = self.package_root(package)?.to_path_buf();
        let mut files = Vec::new();
        let sources = if let Some(sources) = self.sources.get() {
            let Some(sources) = sources.get(package) else {
                return Ok(Vec::new());
            };
            Some(sources)
        } else {
            None
        };
        collect_files(&root, &root, sources, &mut files)?;
        files.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(files
            .into_iter()
            .map(|(path, absolute)| (format!("{package}|{path}"), absolute))
            .collect())
    }

    fn current_asset_caches(&self) -> io::Result<Arc<BuildAssetCaches>> {
        self.asset_caches
            .read()
            .map(|guard| Arc::clone(&guard))
            .map_err(|_| io::Error::other("asset caches lock is poisoned"))
    }

    pub fn find_assets(&self, package: &str, pattern: &str) -> io::Result<Arc<[String]>> {
        let caches = self.current_asset_caches()?;
        if pattern == "**" {
            return self.package_asset_index_in(&caches, package);
        }
        if let Some(assets) = caches
            .find_assets_cache
            .read()
            .map_err(|_| io::Error::other("find assets cache lock is poisoned"))?
            .get(package)
            .and_then(|patterns| patterns.get(pattern))
        {
            return Ok(Arc::clone(assets));
        }

        let assets = self.package_asset_index_in(&caches, package)?;
        let literal_prefix = glob_literal_prefix(pattern);
        let mut result = Vec::new();
        if literal_prefix.is_empty() {
            for asset in assets.iter() {
                let Some((_, path)) = asset.split_once('|') else {
                    continue;
                };
                if matches_glob(pattern, path) {
                    result.push(asset.clone());
                }
            }
        } else {
            let asset_prefix = format!("{package}|{literal_prefix}");
            let start = lower_bound(&assets, &asset_prefix);
            for asset in assets[start..]
                .iter()
                .take_while(|asset| asset.starts_with(&asset_prefix))
            {
                let Some((_, path)) = asset.split_once('|') else {
                    continue;
                };
                if matches_glob(pattern, path) {
                    result.push(asset.clone());
                }
            }
        }
        debug_assert!(result.windows(2).all(|pair| pair[0] < pair[1]));
        let result: Arc<[String]> = Arc::from(result);
        let mut cache = caches
            .find_assets_cache
            .write()
            .map_err(|_| io::Error::other("find assets cache lock is poisoned"))?;
        let entry = cache
            .entry(package.to_owned())
            .or_default()
            .entry(pattern.to_owned())
            .or_insert_with(|| Arc::clone(&result));
        Ok(Arc::clone(entry))
    }

    /// Clear the per-build index after Rust commits new generated/cache files.
    ///
    /// Worker requests during a build only observe filesystem state from before
    /// the commit plus the explicit overlay, so reusing the index is safe until
    /// the commit boundary.
    pub fn clear_asset_caches(&self) -> io::Result<()> {
        let fresh = Arc::new(BuildAssetCaches::default());
        let old = {
            let mut caches = self
                .asset_caches
                .write()
                .map_err(|_| io::Error::other("asset caches lock is poisoned"))?;
            std::mem::replace(&mut *caches, fresh)
        };
        drop(old);
        self.asset_read_cache
            .lock()
            .map_err(|_| io::Error::other("asset read cache mutex is poisoned"))?
            .clear();
        Ok(())
    }

    fn cache_read_bytes(&self, asset: &str, bytes: Vec<u8>) -> io::Result<Arc<Vec<u8>>> {
        let bytes = Arc::new(bytes);
        let mut cache = self
            .asset_read_cache
            .lock()
            .map_err(|_| io::Error::other("asset read cache mutex is poisoned"))?;
        if let Some(existing) = cache.get(asset) {
            return Ok(Arc::clone(existing));
        }
        cache.insert(asset.to_owned(), Arc::clone(&bytes));
        Ok(bytes)
    }

    fn package_asset_index_in(
        &self,
        caches: &BuildAssetCaches,
        package: &str,
    ) -> io::Result<Arc<[String]>> {
        caches.get_or_init_package_index(package, || {
            Ok(self
                .list_package_assets(package)?
                .into_iter()
                .map(|(asset, _)| asset)
                .collect())
        })
    }

    pub(crate) fn list_cached_package_assets(
        &self,
        package: &str,
    ) -> io::Result<Vec<(String, PathBuf)>> {
        let cache_root = self
            .root
            .join(".dart_tool/build_runner_accelerator/cache")
            .join(package);
        if !cache_root.is_dir() {
            return Ok(Vec::new());
        }
        let mut files = Vec::new();
        collect_files(&cache_root, &cache_root, None, &mut files)?;
        Ok(files
            .into_iter()
            .map(|(path, absolute)| (format!("{package}|{path}"), absolute))
            .collect())
    }
}

impl bra_telemetry::WorkspaceReadSource for Workspace {
    fn read_metrics(&self) -> bra_telemetry::WorkspaceReadMetrics {
        let metrics = Workspace::read_metrics(self);
        bra_telemetry::WorkspaceReadMetrics {
            asset_read_cache_hits: metrics.asset_read_cache_hits,
            asset_read_cache_misses: metrics.asset_read_cache_misses,
        }
    }
}

impl bra_worker::WorkerWorkspace for Workspace {
    fn root(&self) -> &Path {
        &self.root
    }

    fn root_package(&self) -> &str {
        &self.root_package
    }

    fn input_restrictions(&self) -> BTreeMap<String, Vec<String>> {
        Workspace::input_restrictions(self)
    }

    fn find_assets(&self, package: &str, pattern: &str) -> io::Result<Arc<[String]>> {
        Workspace::find_assets(self, package, pattern)
    }

    fn asset_exists_at(&self, asset: &str, build_to: BuildTo) -> io::Result<bool> {
        Workspace::asset_exists_at(self, asset, build_to)
    }

    fn cache_path_for_asset(&self, asset: &str) -> io::Result<PathBuf> {
        Workspace::cache_path_for_asset(self, asset)
    }

    fn path_for_asset(&self, asset: &str) -> io::Result<PathBuf> {
        Workspace::path_for_asset(self, asset)
    }

    fn source_path_for_asset(&self, asset: &str) -> io::Result<PathBuf> {
        Workspace::source_path_for_asset(self, asset)
    }
}

impl bra_worker::WorkerRuntime for Workspace {
    fn resolve_worker_artifact(
        &self,
        dart_binary: &str,
        worker_executable: &str,
        auto: bool,
    ) -> io::Result<bra_model::worker_artifact::WorkerArtifact> {
        crate::worker_kernel::resolve_worker_artifact(self, dart_binary, worker_executable, auto)
    }

    fn pinned_worker_artifact_is_current(
        &self,
        dart_binary: &str,
        worker_executable: &str,
        artifact: &bra_model::worker_artifact::WorkerArtifact,
    ) -> io::Result<bool> {
        crate::worker_kernel::pinned_worker_artifact_is_current(
            self,
            dart_binary,
            worker_executable,
            artifact,
        )
    }

    fn background_worker_aot_if_ready(
        &self,
        dart_binary: &str,
        worker_executable: &str,
    ) -> io::Result<Option<PathBuf>> {
        crate::worker_kernel::background_worker_aot_if_ready(self, dart_binary, worker_executable)
    }

    fn package_config(&self) -> io::Result<PathBuf> {
        crate::runner_compatibility::package_config(&self.root)
    }
}

fn stable_package_config_identity(config: &PackageConfigFile) -> String {
    let mut entries = config
        .packages
        .iter()
        .map(|entry| {
            format!(
                "{}\0{}\0{}\0",
                entry.name, entry.package_uri, entry.language_version
            )
        })
        .collect::<Vec<_>>();
    entries.sort();

    let mut bytes = b"package-config-v2\0".to_vec();
    if let Some(identity) = &config.compile_isolation {
        bytes.extend_from_slice(b"experimental-compile-isolation\0");
        bytes.extend_from_slice(identity.as_bytes());
        bytes.push(0);
    }
    if let Some(version) = config.config_version {
        bytes.extend_from_slice(version.to_string().as_bytes());
    }
    bytes.push(0);
    for entry in entries {
        bytes.extend_from_slice(entry.as_bytes());
    }
    digest_bytes(&bytes)
}

fn read_package_manifests(root: &Path) -> io::Result<PackageManifestFiles> {
    // Pubspecs determine direct dependencies, including each output
    // package's dev dependencies. They can change before pub writes
    // an updated package graph or lockfile.
    let read_one = |name: &str| match fs::read(root.join(name)) {
        Ok(contents) => Ok(Some(normalize_text_bytes(&contents).into_owned())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    };
    Ok([read_one("build.yaml")?, read_one("pubspec.yaml")?])
}

fn hash_package_manifest_entry(
    hasher: &mut blake3::Hasher,
    package: &str,
    files: &PackageManifestFiles,
) {
    hasher.update(package.as_bytes());
    hasher.update(&[0]);
    for contents in files {
        match contents {
            Some(contents) => {
                hasher.update(&[1]);
                hasher.update(contents);
            }
            None => {
                hasher.update(&[0]);
            }
        }
        hasher.update(&[0xff]);
    }
}

fn normalize_text_bytes(contents: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    if !contents.contains(&b'\r') {
        return std::borrow::Cow::Borrowed(contents);
    }
    let mut normalized = Vec::with_capacity(contents.len());
    let mut index = 0;
    while index < contents.len() {
        if contents[index] == b'\r' {
            normalized.push(b'\n');
            if contents.get(index + 1) == Some(&b'\n') {
                index += 1;
            }
        } else {
            normalized.push(contents[index]);
        }
        index += 1;
    }
    std::borrow::Cow::Owned(normalized)
}

fn normalized_relative_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn safe_relative_path(root: &Path, relative: &str) -> Option<PathBuf> {
    let relative = Path::new(relative);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| component == std::path::Component::ParentDir)
    {
        return None;
    }
    Some(root.join(relative))
}

/// Parses a pubspec as YAML and returns its first document (`BadValue`
/// for an empty file). Pubspec reads go through a real parser so scalars
/// follow the same YAML semantics as the Dart side (comments, anchors,
/// block scalars, document-level indentation), not a line scan.
pub(crate) fn pubspec_yaml(path: &Path) -> io::Result<yaml_rust2::Yaml> {
    let contents = fs::read_to_string(path)?;
    let docs = yaml_rust2::YamlLoader::load_from_str(&contents).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("could not parse {} as YAML: {error}", path.display()),
        )
    })?;
    Ok(docs
        .into_iter()
        .next()
        .unwrap_or(yaml_rust2::Yaml::BadValue))
}

pub(crate) fn package_name(path: &Path) -> io::Result<String> {
    // A pubspec YAML rejects is an error, not a line-scan fallback: the
    // stock Dart path rejects it before loading the package graph, and the
    // workspace opt-in check fails on the same file, so accepting it here
    // would let single-package discovery succeed where the workspace path
    // stops. The line scan remains only for a pubspec that parsed but
    // whose name is not a plain string.
    let root = pubspec_yaml(path)?;
    if let Some(name) = root["name"].as_str()
        && !name.is_empty()
    {
        return Ok(name.to_owned());
    }
    let contents = fs::read_to_string(path)?;
    for line in contents.lines() {
        let trimmed = line.trim();
        if let Some(value) = trimmed.strip_prefix("name:") {
            let value = value.trim();
            // A quoted scalar ends at its closing quote; a plain scalar
            // ends before a trailing comment (`name: ws_a # comment`).
            let value =
                if let Some(rest) = value.strip_prefix('"').or_else(|| value.strip_prefix('\'')) {
                    rest.split(['"', '\'']).next().unwrap_or("")
                } else {
                    let end = value
                        .char_indices()
                        .find(|(index, c)| {
                            *c == '#' && value[..*index].ends_with(|p: char| p.is_whitespace())
                        })
                        .map(|(index, _)| index)
                        .unwrap_or(value.len());
                    value[..end].trim_end()
                };
            if !value.is_empty() {
                return Ok(value.to_owned());
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("could not find package name in {}", path.display()),
    ))
}

fn collect_files(
    root: &Path,
    current: &Path,
    sources: Option<&PackageSources>,
    result: &mut Vec<(String, PathBuf)>,
) -> io::Result<()> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        // Do not follow links out of a package root (or recurse through a link
        // back into the package). Package assets are discovered from real
        // directory entries only.
        if file_type.is_symlink() {
            continue;
        }
        let relative = normalized_relative_path(path.strip_prefix(root).map_err(io::Error::other)?);
        if file_type.is_dir() {
            if sources.is_none_or(|sources| sources.may_include_under(&format!("{relative}/"))) {
                collect_files(root, &path, sources, result)?;
            }
        } else if file_type.is_file()
            && sources.map_or_else(
                || is_discoverable_file(&relative),
                |sources| sources.matches(&relative),
            )
        {
            result.push((relative, path));
        }
    }
    Ok(())
}

fn split_asset(asset: &str) -> io::Result<(&str, &str)> {
    asset.split_once('|').ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid AssetId: {asset}"),
        )
    })
}

fn validate_relative_path(path: &str) -> io::Result<()> {
    let path = Path::new(path);
    if path.is_absolute()
        || path
            .components()
            .any(|component| component == std::path::Component::ParentDir)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("asset path escapes package: {path:?}"),
        ));
    }
    Ok(())
}

/// Resolves the pub cache root using the same precedence as Dart tools and
/// `lib/src/manifest/probe_cache.dart`: `PUB_CACHE`, then `LOCALAPPDATA/Pub/Cache`
/// on Windows, or `HOME/.pub-cache` elsewhere.
fn pub_cache_directory() -> Option<PathBuf> {
    pub_cache_directory_from(
        std::env::var_os("PUB_CACHE"),
        std::env::var_os("LOCALAPPDATA"),
        std::env::var_os("HOME"),
    )
}

fn pub_cache_directory_from(
    pub_cache: Option<std::ffi::OsString>,
    local_app_data: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    if let Some(override_dir) = pub_cache.filter(|value| !value.is_empty()) {
        let path = PathBuf::from(override_dir);
        // A relative PUB_CACHE resolves against the invocation directory,
        // which need not be where pub get resolved it (e.g. --root builds
        // launched elsewhere); fail closed rather than check the wrong tree.
        return path.is_absolute().then_some(path);
    }
    if cfg!(windows) {
        local_app_data
            .filter(|value| !value.is_empty())
            .map(|value| PathBuf::from(value).join("Pub").join("Cache"))
    } else {
        home.filter(|value| !value.is_empty())
            .map(|value| PathBuf::from(value).join(".pub-cache"))
    }
}

fn path_is_within(parent: &Path, candidate: &Path) -> bool {
    candidate != parent && candidate.starts_with(parent)
}

#[cfg(test)]
mod tests {
    use super::collect_files;
    use crate::test_support::TempDir;
    use std::fs;

    fn temp_dir() -> TempDir {
        TempDir::new("workspace-test")
    }

    #[test]
    fn canonical_package_paths_are_usable_by_both_runtimes() {
        let temp = temp_dir();
        let path = super::canonicalize(temp.path()).unwrap();
        assert!(path.is_absolute());
        assert!(path.is_dir());
        #[cfg(windows)]
        assert!(!path.as_os_str().to_string_lossy().starts_with(r"\\?\"));
    }

    #[test]
    fn preparation_preserves_json_validation_for_known_and_unknown_fields() {
        let temp = temp_dir();
        let tool = temp.path().join(".dart_tool");
        fs::create_dir_all(&tool).unwrap();
        fs::write(temp.path().join("pubspec.yaml"), "name: app\n").unwrap();
        let config = tool.join("package_config.json");
        for (json, valid) in [
            (r#"{"packages":[],"packages":[]}"#, false),
            (
                r#"{"packages":[],"configVersion":2,"configVersion":2}"#,
                false,
            ),
            (
                r#"{"packages":[{"name":"app","name":"app","rootUri":"../"}]}"#,
                false,
            ),
            (
                r#"{"packages":[{"name":"app","rootUri":"../","rootUri":"../"}]}"#,
                false,
            ),
            (r#"{"packages":[],"metadata":"\uD800"}"#, false),
            (r#"{"packages":[],"metadata":1e999}"#, false),
            (
                r#"{"packages":[{"name":"app","rootUri":"../","metadata":{"text":"\uD800"}}]}"#,
                false,
            ),
            (
                r#"{"packages":[{"name":"app","rootUri":"../","metadata":[1e999]}]}"#,
                false,
            ),
            (
                r#"{"packages":[],"metadata":{"b":1,"a":[true,null,"日本語",1e308]}}"#,
                true,
            ),
            (r#"{"packages":[],"metadata":1,"metadata":2}"#, true),
            (
                r#"{"packages":[{"name":"app","rootUri":"../","metadata":{"z":2,"a":1}}]}"#,
                true,
            ),
        ] {
            fs::write(&config, json).unwrap();
            assert_eq!(
                super::Workspace::load(temp.path().to_path_buf()).is_ok(),
                valid,
                "{json}",
            );
        }
        fs::write(&config, b"{\"packages\":[],\"metadata\":\"\xff\"}").unwrap();
        assert!(super::Workspace::load(temp.path().to_path_buf()).is_err());
    }

    #[test]
    fn ordinary_resolution_reuses_both_views_but_reloads_at_preparation_boundaries() {
        let temp = temp_dir();
        let tool = temp.path().join(".dart_tool");
        fs::create_dir_all(&tool).unwrap();
        fs::write(temp.path().join("pubspec.yaml"), "name: app\n").unwrap();
        let config = tool.join("package_config.json");
        for (directory, language) in [("first", "3.11"), ("second", "3.13")] {
            fs::create_dir_all(temp.path().join(directory)).unwrap();
            fs::write(
                &config,
                format!(
                    r#"{{"configVersion":2,"packages":[{{"name":"dep","rootUri":"../{directory}/","packageUri":"lib/","languageVersion":"{language}"}}]}}"#
                ),
            )
            .unwrap();
            let workspace = super::Workspace::load(temp.path().to_path_buf()).unwrap();
            assert_eq!(workspace.packages, workspace.compiler_packages);
            assert_eq!(
                super::canonicalize(&workspace.packages["dep"]).unwrap(),
                super::canonicalize(temp.path().join(directory)).unwrap()
            );
            let parsed = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
            assert_eq!(
                workspace.package_config_identity(),
                super::stable_package_config_identity(&parsed)
            );
        }
    }

    #[test]
    fn manifest_fingerprint_tracks_pub_workspace_graph_changes() {
        let temp = temp_dir();
        let tool = temp.path().join(".dart_tool");
        fs::create_dir_all(&tool).unwrap();
        fs::create_dir_all(temp.path().join("dep")).unwrap();
        fs::write(temp.path().join("pubspec.yaml"), "name: app\n").unwrap();
        fs::write(temp.path().join("dep/pubspec.yaml"), "name: dep\n").unwrap();
        fs::write(
            tool.join("package_config.json"),
            r#"{"configVersion":2,"packages":[{"name":"app","rootUri":"../"},{"name":"dep","rootUri":"../dep/"}]}"#,
        )
        .unwrap();
        let workspace = super::Workspace::load(temp.path().to_path_buf()).unwrap();
        let missing = workspace.builder_manifest_fingerprint().unwrap();
        let graph = tool.join("package_graph.json");
        fs::write(&graph, r#"{"roots":["app"]}"#).unwrap();
        let initial = workspace.builder_manifest_fingerprint().unwrap();
        assert_ne!(missing, initial);
        assert_eq!(initial, workspace.builder_manifest_fingerprint().unwrap());
        fs::write(&graph, r#"{"roots":["app","member"]}"#).unwrap();
        let changed_graph = workspace.builder_manifest_fingerprint().unwrap();
        assert_ne!(initial, changed_graph);
        fs::write(
            temp.path().join("pubspec.yaml"),
            "name: app\ndev_dependencies:\n  generator: any\n",
        )
        .unwrap();
        assert_ne!(
            changed_graph,
            workspace.builder_manifest_fingerprint().unwrap()
        );
        let changed_root = workspace.builder_manifest_fingerprint().unwrap();
        fs::write(
            temp.path().join("dep/pubspec.yaml"),
            "name: dep\ndependencies:\n  generator: any\n",
        )
        .unwrap();
        assert_ne!(
            changed_root,
            workspace.builder_manifest_fingerprint().unwrap()
        );
    }

    #[test]
    fn manifest_fingerprint_parallel_matches_serial_oracle() {
        let temp = temp_dir();
        let tool = temp.path().join(".dart_tool");
        fs::create_dir_all(&tool).unwrap();
        fs::write(temp.path().join("pubspec.lock"), "packages:\r\n  app:\r").unwrap();
        fs::write(tool.join("package_graph.json"), r#"{"roots":["app"]}"#).unwrap();

        let mut packages_json = Vec::new();
        for index in 0..24 {
            let name = format!("pkg_{index:02}");
            let dir = if index == 0 {
                temp.path().to_path_buf()
            } else {
                let path = temp.path().join(&name);
                fs::create_dir_all(&path).unwrap();
                path
            };
            // Mix present/missing build.yaml and pubspec.yaml, CRLF, and lone CR.
            if index == 0 || index % 3 != 0 {
                fs::write(
                    dir.join("pubspec.yaml"),
                    format!("name: {name}\r\nversion: 1.0.{index}\r"),
                )
                .unwrap();
            }
            if index % 2 == 0 {
                fs::write(dir.join("build.yaml"), "targets:\n  $default: {}\n").unwrap();
            }
            let root_uri = if index == 0 {
                "../".to_owned()
            } else {
                format!("../{name}/")
            };
            packages_json.push(format!(r#"{{"name":"{name}","rootUri":"{root_uri}"}}"#));
        }
        fs::write(
            tool.join("package_config.json"),
            format!(
                r#"{{"configVersion":2,"packages":[{}]}}"#,
                packages_json.join(",")
            ),
        )
        .unwrap();

        let workspace = super::Workspace::load(temp.path().to_path_buf()).unwrap();
        assert!(workspace.packages.len() >= 16);

        let mut expected = b"build-runner-accelerator-manifest-v4\0".to_vec();
        expected.extend_from_slice(workspace.package_config_identity.as_bytes());
        expected.push(0);
        expected.extend_from_slice(&super::normalize_text_bytes(
            &fs::read(workspace.pub_root.join("pubspec.lock")).unwrap(),
        ));
        expected.push(0xfe);
        expected.push(1);
        expected.extend_from_slice(&super::normalize_text_bytes(
            &fs::read(workspace.pub_root.join(".dart_tool/package_graph.json")).unwrap(),
        ));
        expected.push(0xfd);
        for (package, root) in &workspace.packages {
            expected.extend_from_slice(package.as_bytes());
            expected.push(0);
            for name in ["build.yaml", "pubspec.yaml"] {
                match fs::read(root.join(name)) {
                    Ok(contents) => {
                        expected.push(1);
                        expected.extend_from_slice(&super::normalize_text_bytes(&contents));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => expected.push(0),
                    Err(error) => panic!("unexpected error reading {name}: {error}"),
                }
                expected.push(0xff);
            }
        }
        let oracle = crate::digest::digest_bytes(&expected);
        assert_eq!(workspace.builder_manifest_fingerprint().unwrap(), oracle);
    }

    #[test]
    fn package_scan_prunes_out_of_source_paths_and_symlinks() {
        let temp = temp_dir();
        let root = temp.path().join("workspace");
        let sdk = temp.path().join("flutter-sdk");
        fs::create_dir_all(root.join("lib")).expect("create workspace lib");
        fs::create_dir_all(sdk.join("packages/flutter/lib")).expect("create Flutter SDK fixture");
        fs::write(root.join("lib/visible.dart"), "void main() {}").expect("write visible source");
        fs::write(sdk.join("packages/flutter/lib/sdk.dart"), "class Sdk {}")
            .expect("write SDK source");
        fs::write(root.join(".gitignore"), "build/\n").expect("write hidden file");

        fs::create_dir_all(root.join(".fvm")).expect("create fvm directory");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&sdk, root.join(".fvm/flutter_sdk"))
            .expect("create fvm SDK symlink");
        #[cfg(not(unix))]
        {
            fs::create_dir_all(root.join(".fvm/flutter_sdk"))
                .expect("create fvm SDK fixture directory");
            fs::write(root.join(".fvm/flutter_sdk/sdk.dart"), "class Sdk {}")
                .expect("write hidden SDK source");
        }

        #[cfg(unix)]
        std::os::unix::fs::symlink(&sdk, root.join("linked-sdk"))
            .expect("create non-hidden SDK symlink");

        fs::write(root.join("lib/.visible.dart"), "class Hidden {}").unwrap();
        let sources: super::PackageSources = serde_json::from_value(serde_json::json!({
            "targets": [{"include": ["lib/**"], "exclude": []}],
            "public_assets": null,
        }))
        .unwrap();
        let mut files = Vec::new();
        collect_files(&root, &root, Some(&sources), &mut files).expect("scan package files");
        let mut paths = files
            .into_iter()
            .map(|(relative, _)| relative)
            .collect::<Vec<_>>();
        paths.sort();
        assert_eq!(paths, vec!["lib/.visible.dart", "lib/visible.dart"]);
    }

    #[test]
    fn pub_cache_directory_follows_dart_precedence() {
        use std::ffi::OsString;
        use std::path::PathBuf;

        // A drive-less `/custom/cache` is not absolute on Windows.
        let absolute_override = if cfg!(windows) {
            "C:\\custom\\cache"
        } else {
            "/custom/cache"
        };
        assert_eq!(
            super::pub_cache_directory_from(
                Some(OsString::from(absolute_override)),
                Some(OsString::from("/local")),
                Some(OsString::from("/home/user")),
            ),
            Some(PathBuf::from(absolute_override))
        );
        // A relative PUB_CACHE fails closed: it would resolve against the
        // invocation directory, not necessarily where pub get resolved it.
        assert_eq!(
            super::pub_cache_directory_from(
                Some(OsString::from("relative/cache")),
                None,
                Some(OsString::from("/home/user")),
            ),
            None
        );
        // Empty PUB_CACHE falls back to platform default.
        let fallback = super::pub_cache_directory_from(
            Some(OsString::from("")),
            Some(OsString::from("/local")),
            Some(OsString::from("/home/user")),
        );
        if cfg!(windows) {
            assert_eq!(
                fallback,
                Some(PathBuf::from("/local").join("Pub").join("Cache"))
            );
        } else {
            assert_eq!(
                fallback,
                Some(PathBuf::from("/home/user").join(".pub-cache"))
            );
        }
        // Unresolvable pub cache returns None (fail-closed).
        assert_eq!(super::pub_cache_directory_from(None, None, None), None);
    }

    #[test]
    fn external_packages_matches_only_hosted_and_git_trees() {
        use std::collections::BTreeSet;

        let temp = temp_dir();
        let app_root = temp.path().join("app");
        let tool = app_root.join(".dart_tool");
        let pub_cache = temp.path().join("pub-cache");
        let hosted_pkg = pub_cache.join("hosted/pub.dev/hosted_pkg-1.0.0");
        let git_pkg = pub_cache.join("git/cache/git_pkg-abc123");
        // A checkout that merely sits inside the cache (path: override or a
        // workspace under a custom PUB_CACHE) is mutable and must not match.
        let checkout_in_cache = pub_cache.join("checkouts/local_pkg");
        let sibling_cache_pkg = temp.path().join("pub-cache-extra/sibling_pkg");
        let local_path_dep = temp.path().join("local_dep");
        for dir in [
            &tool,
            &hosted_pkg,
            &git_pkg,
            &checkout_in_cache,
            &sibling_cache_pkg,
            &local_path_dep,
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(app_root.join("pubspec.yaml"), "name: app\n").unwrap();

        // Percent-encode fixture paths (a literal `%41` in TMPDIR must
        // not decode to a different directory when the config loads).
        let file_uri = crate::runner_compatibility::file_uri;
        // A hosted root that does not exist on disk cannot be canonicalized
        // and fails closed.
        let ghost_hosted = pub_cache.join("hosted/pub.dev/ghost_pkg-1.0.0");
        fs::write(
            tool.join("package_config.json"),
            serde_json::json!({
                "configVersion": 2,
                "packages": [
                    {"name": "app", "rootUri": "../"},
                    {"name": "hosted_pkg", "rootUri": file_uri(&hosted_pkg)},
                    {"name": "git_pkg", "rootUri": file_uri(&git_pkg)},
                    {"name": "checkout_in_cache", "rootUri": file_uri(&checkout_in_cache)},
                    {"name": "sibling_pkg", "rootUri": file_uri(&sibling_cache_pkg)},
                    {"name": "local_dep", "rootUri": file_uri(&local_path_dep)},
                    {"name": "cache_root_pkg", "rootUri": file_uri(&pub_cache)},
                    {"name": "ghost_hosted", "rootUri": file_uri(&ghost_hosted)},
                ]
            })
            .to_string(),
        )
        .unwrap();

        let workspace = super::Workspace::load(app_root).unwrap();
        assert!(workspace.packages_within_pub_cache(None).is_empty());
        assert_eq!(
            workspace.packages_within_pub_cache(Some(&pub_cache)),
            BTreeSet::from(["git_pkg".to_string(), "hosted_pkg".to_string()])
        );
        // A pub cache that does not exist fails closed.
        assert!(
            workspace
                .packages_within_pub_cache(Some(&temp.path().join("missing-cache")))
                .is_empty()
        );

        // Cached external_packages shares the same Arc across repeated calls
        // and cloned Workspace handles.
        let first = workspace.external_packages();
        let cloned = workspace.clone();
        let second = cloned.external_packages();
        assert!(std::sync::Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn build_asset_caches_deduplicate_same_package_scans_without_blocking_other_packages() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier, Condvar, Mutex};
        use std::time::Duration;

        let caches = super::BuildAssetCaches::default();
        // Pre-seed package B so we can assert warm reads don't block on cold A.
        let seeded_b = caches
            .get_or_init_package_index("pkg_b", || Ok(vec!["pkg_b|lib/b.dart".to_owned()]))
            .unwrap();

        let scans_a = AtomicUsize::new(0);
        let workers = 8;
        let entry_barrier = Barrier::new(workers);
        let scan_entered = (Mutex::new(false), Condvar::new());
        let release_scan = (Mutex::new(false), Condvar::new());

        let (results_a, hit_b, cold_c) = std::thread::scope(|scope| {
            let handles_a: Vec<_> = (0..workers)
                .map(|_| {
                    scope.spawn(|| {
                        entry_barrier.wait();
                        caches
                            .get_or_init_package_index("pkg_a", || {
                                scans_a.fetch_add(1, Ordering::SeqCst);
                                {
                                    let mut entered = scan_entered.0.lock().unwrap();
                                    *entered = true;
                                    scan_entered.1.notify_all();
                                }
                                let mut released = release_scan.0.lock().unwrap();
                                while !*released {
                                    released = release_scan.1.wait(released).unwrap();
                                }
                                Ok(vec![
                                    "pkg_a|lib/z.dart".to_owned(),
                                    "pkg_a|lib/a.dart".to_owned(),
                                ])
                            })
                            .unwrap()
                    })
                })
                .collect();

            {
                let mut entered = scan_entered.0.lock().unwrap();
                while !*entered {
                    entered = scan_entered.1.wait(entered).unwrap();
                }
            }
            // While pkg_a is actively scanning, warm reads for pkg_b and cold
            // scans for pkg_c must complete immediately without blocking.
            let hit_b = caches
                .get_or_init_package_index("pkg_b", || panic!("pkg_b must hit cache"))
                .unwrap();
            let cold_c = caches
                .get_or_init_package_index("pkg_c", || Ok(vec!["pkg_c|lib/c.dart".to_owned()]))
                .unwrap();

            std::thread::sleep(Duration::from_millis(20));
            {
                let mut released = release_scan.0.lock().unwrap();
                *released = true;
                release_scan.1.notify_all();
            }

            let results_a: Vec<_> = handles_a.into_iter().map(|h| h.join().unwrap()).collect();
            (results_a, hit_b, cold_c)
        });

        assert_eq!(scans_a.load(Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(&seeded_b, &hit_b));
        assert_eq!(&*cold_c, &["pkg_c|lib/c.dart"]);
        let first_a = &results_a[0];
        assert_eq!(&**first_a, &["pkg_a|lib/a.dart", "pkg_a|lib/z.dart"]);
        assert!(results_a.iter().all(|entry| Arc::ptr_eq(first_a, entry)));
    }

    #[test]
    fn find_assets_starstar_shortcut_cache_clear_isolation_and_not_found() {
        use std::sync::Arc;

        let temp = temp_dir();
        let app_root = temp.path().join("app");
        fs::create_dir_all(app_root.join(".dart_tool")).unwrap();
        fs::create_dir_all(app_root.join("lib")).unwrap();
        fs::write(app_root.join("pubspec.yaml"), "name: app\n").unwrap();
        fs::write(app_root.join("lib/a.dart"), "// a").unwrap();
        fs::write(
            app_root.join(".dart_tool/package_config.json"),
            serde_json::json!({
                "configVersion": 2,
                "packages": [{"name": "app", "rootUri": "../"}]
            })
            .to_string(),
        )
        .unwrap();

        let workspace = super::Workspace::load(app_root.clone()).unwrap();
        let all_first = workspace.find_assets("app", "**").unwrap();
        let all_second = workspace.find_assets("app", "**").unwrap();
        assert!(Arc::ptr_eq(&all_first, &all_second));
        assert_eq!(
            &*all_first,
            &[
                "app|.dart_tool/package_config.json",
                "app|lib/a.dart",
                "app|pubspec.yaml",
            ]
        );

        let dart_first = workspace.find_assets("app", "lib/*.dart").unwrap();
        let dart_second = workspace.find_assets("app", "lib/*.dart").unwrap();
        assert!(Arc::ptr_eq(&dart_first, &dart_second));
        assert_eq!(&*dart_first, &["app|lib/a.dart"]);

        // Unknown package preserves ErrorKind::NotFound for both ** and globs.
        assert_eq!(
            workspace.find_assets("missing", "**").unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        assert_eq!(
            workspace
                .find_assets("missing", "lib/*.dart")
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );

        // Clearing replaces the build-scoped cache Arc so an in-flight scan
        // holding the old cache cannot repopulate the new one.
        let old_caches = workspace.current_asset_caches().unwrap();
        fs::write(app_root.join("lib/b.dart"), "// b").unwrap();
        workspace.clear_asset_caches().unwrap();
        let _ = old_caches
            .get_or_init_package_index("stale", || Ok(vec!["stale|lib/old.dart".to_owned()]))
            .unwrap();
        let refreshed = workspace.find_assets("app", "**").unwrap();
        assert!(!Arc::ptr_eq(&all_first, &refreshed));
        assert_eq!(
            &*refreshed,
            &[
                "app|.dart_tool/package_config.json",
                "app|lib/a.dart",
                "app|lib/b.dart",
                "app|pubspec.yaml",
            ]
        );
        assert!(
            !workspace
                .current_asset_caches()
                .unwrap()
                .asset_index
                .read()
                .unwrap()
                .contains_key("stale")
        );
    }
}
