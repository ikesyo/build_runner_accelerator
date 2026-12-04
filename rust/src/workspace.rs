use crate::builder::BuildTo;
use crate::digest::digest_bytes;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub(crate) struct SourcePatterns {
    include: Vec<String>,
    exclude: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub(crate) struct PackageSources {
    targets: Vec<SourcePatterns>,
    public_assets: Option<Vec<String>>,
}

pub(crate) type AssetSources = BTreeMap<String, PackageSources>;

pub(crate) fn matches_asset_sources(
    sources: Option<&AssetSources>,
    package: &str,
    path: &str,
) -> bool {
    sources.is_none_or(|sources| {
        sources
            .get(package)
            .is_some_and(|sources| sources.matches(path))
    })
}

impl PackageSources {
    fn may_include_under(&self, prefix: &str) -> bool {
        let may_match = |pattern: &String| {
            let literal = glob_literal_prefix(pattern);
            literal.starts_with(prefix) || prefix.starts_with(literal)
        };
        self.public_assets
            .as_ref()
            .is_none_or(|patterns| patterns.iter().any(may_match))
            && self.targets.iter().any(|target| {
                target.include.iter().any(may_match)
                    && !target.exclude.iter().any(|pattern| {
                        matches!(pattern.as_str(), "**" | "**/*")
                            || pattern.strip_suffix("/**").is_some_and(|directory| {
                                let mut ancestor = prefix.trim_end_matches('/');
                                loop {
                                    if matches_glob(directory, ancestor) {
                                        return true;
                                    }
                                    let Some((parent, _)) = ancestor.rsplit_once('/') else {
                                        return false;
                                    };
                                    ancestor = parent;
                                }
                            })
                    })
            })
    }

    fn matches(&self, path: &str) -> bool {
        if !is_discoverable_file(path) {
            return false;
        }
        self.public_assets
            .as_ref()
            .is_none_or(|patterns| patterns.iter().any(|pattern| matches_glob(pattern, path)))
            && self.targets.iter().any(|target| {
                target
                    .include
                    .iter()
                    .any(|pattern| matches_glob(pattern, path))
                    && !target
                        .exclude
                        .iter()
                        .any(|pattern| matches_glob(pattern, path))
            })
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct WorkspaceReadMetrics {
    pub asset_read_cache_hits: u64,
    pub asset_read_cache_misses: u64,
}

type FindAssetsCache = BTreeMap<(String, String), Vec<String>>;

#[derive(Debug, Clone)]
pub struct Workspace {
    pub root: PathBuf,
    pub root_package: String,
    pub_root: PathBuf,
    packages: BTreeMap<String, PathBuf>,
    compiler_packages: BTreeMap<String, PathBuf>,
    sources: Arc<OnceLock<Arc<AssetSources>>>,
    package_config_identity: String,
    package_config_contents: Arc<String>,
    compiler_config_path: PathBuf,
    compiler_config_contents: Arc<String>,
    asset_index: Arc<Mutex<BTreeMap<String, Arc<Vec<String>>>>>,
    find_assets_cache: Arc<Mutex<FindAssetsCache>>,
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
            package_config_identity,
            package_config_contents: original_contents,
            compiler_config_path: prepared.path,
            compiler_config_contents: compiler_contents,
            asset_index: Arc::new(Mutex::new(BTreeMap::new())),
            find_assets_cache: Arc::new(Mutex::new(BTreeMap::new())),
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
        let mut bytes = b"build-runner-accelerator-manifest-v4\0".to_vec();
        bytes.extend_from_slice(self.package_config_identity.as_bytes());
        bytes.push(0);
        match fs::read(self.pub_root.join("pubspec.lock")) {
            Ok(contents) => {
                bytes.extend_from_slice(&normalize_text_bytes(&contents));
                bytes.push(0xfe);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        // Pub's roots and direct dependency graph can change while the
        // package configuration and lockfile remain byte-identical. Those
        // roots determine the workspace output packages and builder scope.
        match fs::read(self.pub_root.join(".dart_tool/package_graph.json")) {
            Ok(contents) => {
                bytes.push(1);
                bytes.extend_from_slice(&normalize_text_bytes(&contents));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => bytes.push(0),
            Err(error) => return Err(error),
        }
        bytes.push(0xfd);
        for (package, root) in &self.packages {
            bytes.extend_from_slice(package.as_bytes());
            bytes.push(0);
            // Pubspecs determine direct dependencies, including each output
            // package's dev dependencies. They can change before pub writes
            // an updated package graph or lockfile.
            for name in ["build.yaml", "pubspec.yaml"] {
                match fs::read(root.join(name)) {
                    Ok(contents) => {
                        bytes.push(1);
                        bytes.extend_from_slice(&normalize_text_bytes(&contents));
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => bytes.push(0),
                    Err(error) => return Err(error),
                }
                bytes.push(0xff);
            }
        }
        Ok(digest_bytes(&bytes))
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

    pub fn read_asset(&self, asset: &str) -> io::Result<Vec<u8>> {
        fs::read(self.source_path_for_asset(asset)?)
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

    pub fn read_asset_or_cache(&self, asset: &str) -> io::Result<Vec<u8>> {
        Ok(self.read_asset_or_cache_shared(asset)?.as_ref().clone())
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
        match self.read_asset(asset) {
            Ok(bytes) => self.cache_read_bytes(asset, bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.cache_read_bytes(asset, fs::read(self.cache_path_for_asset(asset)?)?)
            }
            Err(error) => Err(error),
        }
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

    pub fn find_assets(&self, package: &str, pattern: &str) -> io::Result<Vec<String>> {
        let cache_key = (package.to_owned(), pattern.to_owned());
        if let Some(assets) = self
            .find_assets_cache
            .lock()
            .map_err(|_| io::Error::other("find assets cache mutex is poisoned"))?
            .get(&cache_key)
        {
            return Ok(assets.clone());
        }

        let assets = self.package_asset_index(package)?;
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
        result.sort();
        result.dedup();
        self.find_assets_cache
            .lock()
            .map_err(|_| io::Error::other("find assets cache mutex is poisoned"))?
            .insert(cache_key, result.clone());
        Ok(result)
    }

    /// Clear the per-build index after Rust commits new generated/cache files.
    ///
    /// Worker requests during a build only observe filesystem state from before
    /// the commit plus the explicit overlay, so reusing the index is safe until
    /// the commit boundary.
    pub fn clear_asset_caches(&self) -> io::Result<()> {
        self.asset_index
            .lock()
            .map_err(|_| io::Error::other("asset index mutex is poisoned"))?
            .clear();
        self.find_assets_cache
            .lock()
            .map_err(|_| io::Error::other("find assets cache mutex is poisoned"))?
            .clear();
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

    fn package_asset_index(&self, package: &str) -> io::Result<Arc<Vec<String>>> {
        let mut index = self
            .asset_index
            .lock()
            .map_err(|_| io::Error::other("asset index mutex is poisoned"))?;
        if let Some(assets) = index.get(package) {
            return Ok(Arc::clone(assets));
        }

        let mut assets = self
            .list_package_assets(package)?
            .into_iter()
            .map(|(asset, _)| asset)
            .collect::<Vec<_>>();
        assets.sort();
        assets.dedup();
        let assets = Arc::new(assets);
        index.insert(package.to_owned(), Arc::clone(&assets));
        Ok(assets)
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

fn normalize_text_bytes(contents: &[u8]) -> Vec<u8> {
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
    normalized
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

/// Canonical paths cross the Rust/Dart boundary. Dart rejects Windows verbatim
/// prefixes, so preserve symlink resolution with ordinary DOS/UNC spellings.
pub(crate) fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    let path = fs::canonicalize(path)?;
    #[cfg(windows)]
    let path = dart_windows_path(path);
    Ok(path)
}

#[cfg(windows)]
fn dart_windows_path(path: PathBuf) -> PathBuf {
    use std::ffi::OsString;
    use std::path::{Component, Prefix};
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return path;
    };
    let mut ordinary = match prefix.kind() {
        Prefix::VerbatimDisk(drive) => OsString::from(format!("{}:", char::from(drive))),
        Prefix::VerbatimUNC(server, share) => {
            let mut value = OsString::from(r"\\");
            value.push(server);
            value.push(r"\");
            value.push(share);
            value
        }
        _ => return path,
    };
    ordinary.push(components.as_path().as_os_str());
    PathBuf::from(ordinary)
}

pub(crate) fn resolve_uri(base: &Path, uri: &str) -> PathBuf {
    let decoded = percent_decode(uri);
    let path = match decoded.strip_prefix("file://") {
        // A file URI's /C:/ path is not a Windows filesystem path. Leaving the
        // slash in place makes dependency configuration reads fail with OS 123.
        Some(path) if cfg!(windows) => windows_file_uri_path(path),
        Some(path) => path,
        None => &decoded,
    };
    let path = PathBuf::from(path);
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}

fn windows_file_uri_path(path: &str) -> &str {
    path.strip_prefix('/')
        .filter(|rest| {
            let bytes = rest.as_bytes();
            bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
        })
        .unwrap_or(path)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn percent_decode_strict(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = hex_digit(*bytes.get(index + 1)?)?;
            let low = hex_digit(*bytes.get(index + 2)?)?;
            out.push(high * 16 + low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut result = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_digit(bytes[index + 1]), hex_digit(bytes[index + 2]))
        {
            result.push(high * 16 + low);
            index += 3;
            continue;
        }
        result.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&result).into_owned()
}

fn lower_bound(values: &[String], target: &str) -> usize {
    let mut low = 0;
    let mut high = values.len();
    while low < high {
        let middle = low + (high - low) / 2;
        if values[middle].as_str() < target {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    low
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

fn is_discoverable_file(path: &str) -> bool {
    !path
        .rsplit('/')
        .next()
        .is_some_and(|name| name.starts_with("._"))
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

pub fn matches_glob(pattern: &str, path: &str) -> bool {
    if !path.starts_with(glob_literal_prefix(pattern)) {
        return false;
    }
    if pattern
        .split('/')
        .any(|segment| segment != "**" && segment.contains("**"))
    {
        let (prefix, suffix) = pattern.split_once("**").expect("recursive wildcard");
        if !prefix.contains(['*', '?']) && !suffix.contains(['*', '?']) {
            return path.len() >= prefix.len() + suffix.len()
                && path.starts_with(prefix)
                && path.ends_with(suffix);
        }
        return matches_recursive_glob(pattern, path);
    }
    if pattern.contains('?') && path.chars().any(|character| character.len_utf16() > 1) {
        return matches_recursive_glob(pattern, path);
    }
    if !pattern.contains("**") {
        return matches_non_recursive_glob(pattern, path);
    }
    let pattern_segments: Vec<&str> = pattern.split('/').collect();
    let path_segments: Vec<&str> = path.split('/').collect();
    glob_segments(&pattern_segments, &path_segments)
}

fn matches_recursive_glob(pattern: &str, path: &str) -> bool {
    const STAR: u16 = b'*' as u16;
    const SLASH: u16 = b'/' as u16;
    const QUESTION: u16 = b'?' as u16;
    // Dart globs count UTF-16 units. Two rolling rows bound memory to path length.
    let pattern: Vec<_> = pattern.encode_utf16().collect();
    let path: Vec<_> = path.encode_utf16().collect();
    let mut previous = vec![false; path.len() + 1];
    let mut current = vec![false; path.len() + 1];
    previous[0] = true;
    let mut index = 0;
    while index < pattern.len() {
        current.fill(false);
        let token = pattern[index];
        if token == STAR {
            let recursive = pattern.get(index + 1) == Some(&STAR);
            let directory = recursive
                && (index == 0 || pattern[index - 1] == SLASH)
                && pattern.get(index + 2) == Some(&SLASH);
            if directory {
                let mut reachable = false;
                for end in 0..=path.len() {
                    reachable |= previous[end];
                    current[end] =
                        previous[end] || (end > 0 && path[end - 1] == SLASH && reachable);
                }
                index += 3;
            } else {
                current[0] = previous[0];
                for end in 1..=path.len() {
                    current[end] = previous[end]
                        || (current[end - 1] && (recursive || path[end - 1] != SLASH));
                }
                index += if recursive { 2 } else { 1 };
            }
        } else {
            for end in 1..=path.len() {
                current[end] = previous[end - 1]
                    && if token == QUESTION {
                        path[end - 1] != SLASH
                    } else {
                        token == path[end - 1]
                    };
            }
            index += 1;
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[path.len()]
}

pub fn glob_literal_prefix(pattern: &str) -> &str {
    let wildcard = pattern.find(['*', '?']).unwrap_or(pattern.len());
    &pattern[..wildcard]
}

/// Restrict logical asset keys to the package and literal glob prefix before
/// applying the glob or phase visibility rules. The ordered map is already
/// the current overlay/optional-output index; no cached view can become stale.
pub(crate) fn glob_candidates<'a, V>(
    assets: &'a BTreeMap<String, V>,
    package: &str,
    pattern: &str,
) -> impl Iterator<Item = &'a String> {
    let prefix = format!("{package}|{}", glob_literal_prefix(pattern));
    assets
        .range(prefix.clone()..)
        .map(|(asset, _)| asset)
        .take_while(move |asset| asset.starts_with(&prefix))
}

/// Matches a logical `package|path` asset id against a package and path glob.
pub(crate) fn asset_matches_glob(asset: &str, package: &str, pattern: &str) -> bool {
    asset.split_once('|').is_some_and(|(asset_package, path)| {
        asset_package == package && matches_glob(pattern, path)
    })
}

fn matches_non_recursive_glob(pattern: &str, path: &str) -> bool {
    let mut pattern_segments = pattern.split('/');
    let mut path_segments = path.split('/');
    loop {
        match (pattern_segments.next(), path_segments.next()) {
            (None, None) => return true,
            (Some(pattern), Some(path)) if segment_matches(pattern, path) => {}
            _ => return false,
        }
    }
}

fn glob_segments(pattern: &[&str], path: &[&str]) -> bool {
    if pattern.is_empty() {
        return path.is_empty();
    }
    if pattern[0] == "**" {
        return glob_segments(&pattern[1..], path)
            || (!path.is_empty() && glob_segments(pattern, &path[1..]));
    }
    !path.is_empty()
        && segment_matches(pattern[0], path[0])
        && glob_segments(&pattern[1..], &path[1..])
}

fn segment_matches(pattern: &str, value: &str) -> bool {
    if !pattern
        .as_bytes()
        .iter()
        .any(|byte| matches!(byte, b'*' | b'?'))
    {
        return pattern == value;
    }

    let mut pattern_index = 0;
    let mut value_index = 0;
    let mut star_pattern_index = None;
    let mut star_value_index = 0;

    while value_index < value.len() {
        let pattern_char = pattern[pattern_index..].chars().next();
        let value_char = value[value_index..]
            .chars()
            .next()
            .expect("value_index must be a character boundary");
        let mut matched = false;

        if let Some(pattern_char) = pattern_char {
            match pattern_char {
                '*' => {
                    star_pattern_index = Some(pattern_index + pattern_char.len_utf8());
                    star_value_index = value_index;
                    pattern_index += pattern_char.len_utf8();
                    matched = true;
                }
                '?' => {
                    pattern_index += pattern_char.len_utf8();
                    value_index += value_char.len_utf8();
                    matched = true;
                }
                character if character == value_char => {
                    pattern_index += pattern_char.len_utf8();
                    value_index += value_char.len_utf8();
                    matched = true;
                }
                _ => {}
            }
        }

        if matched {
            continue;
        }

        let Some(star_pattern_index) = star_pattern_index else {
            return false;
        };
        if star_value_index >= value.len() {
            return false;
        }
        let star_char = value[star_value_index..]
            .chars()
            .next()
            .expect("star_value_index must be a character boundary");
        star_value_index += star_char.len_utf8();
        value_index = star_value_index;
        pattern_index = star_pattern_index;
    }

    while let Some(pattern_char) = pattern[pattern_index..].chars().next() {
        if pattern_char != '*' {
            return false;
        }
        pattern_index += pattern_char.len_utf8();
    }
    true
}

#[cfg(test)]
mod tests {
    use super::{
        asset_matches_glob, collect_files, glob_candidates, glob_literal_prefix, lower_bound,
        matches_glob,
    };
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP_DIR: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "build-runner-accelerator-workspace-test-{}-{}",
                std::process::id(),
                NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir_all(&path).expect("create test temp directory");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn canonical_package_paths_are_usable_by_both_runtimes() {
        let temp = TempDir::new();
        let path = super::canonicalize(temp.path()).unwrap();
        assert!(path.is_absolute());
        assert!(path.is_dir());
        #[cfg(windows)]
        assert!(!path.as_os_str().to_string_lossy().starts_with(r"\\?\"));
    }

    #[test]
    fn preparation_preserves_json_validation_for_known_and_unknown_fields() {
        let temp = TempDir::new();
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
        let temp = TempDir::new();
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
        let temp = TempDir::new();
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

    #[cfg(windows)]
    #[test]
    fn dart_paths_remove_only_dos_and_unc_verbatim_prefixes() {
        for (native, dart) in [
            (
                r"\\?\C:\package space\worker.dart",
                r"C:\package space\worker.dart",
            ),
            (
                r"\\?\UNC\server\share\worker.dart",
                r"\\server\share\worker.dart",
            ),
            (r"C:\package\worker.dart", r"C:\package\worker.dart"),
        ] {
            assert_eq!(
                super::dart_windows_path(PathBuf::from(native)),
                PathBuf::from(dart)
            );
        }
    }

    #[test]
    fn file_uri_windows_drive_prefix_is_not_part_of_the_path() {
        assert_eq!(
            super::windows_file_uri_path("/C:/pub-cache/pkg/"),
            "C:/pub-cache/pkg/"
        );
        assert_eq!(
            super::windows_file_uri_path("/d:/package space/"),
            "d:/package space/"
        );
        for path in ["/tmp/pkg/", "/", "/C", "C:/pkg/"] {
            assert_eq!(super::windows_file_uri_path(path), path);
        }
    }

    #[test]
    fn package_file_uris_resolve_to_native_absolute_paths() {
        let temp = TempDir::new();
        let expected = temp.path().join("package space");
        let uri_path = expected
            .to_string_lossy()
            .replace('\\', "/")
            .replace(' ', "%20");
        let uri = format!("file://{}{uri_path}", if cfg!(windows) { "/" } else { "" });
        assert_eq!(super::resolve_uri(temp.path(), &uri), expected);
        assert_eq!(
            super::resolve_uri(temp.path(), "relative%20package/"),
            temp.path().join("relative package")
        );
    }

    #[test]
    fn watch_overlap_check_respects_subtree_exclusions() {
        let sources: super::PackageSources = serde_json::from_value(serde_json::json!({
            "targets": [{"include": ["**"], "exclude": ["dep/**"]}],
            "public_assets": null,
        }))
        .unwrap();
        assert!(!sources.may_include_under("dep/"));
        assert!(!sources.may_include_under("dep/nested/"));
        assert!(sources.may_include_under("dependency/"));
        let public: super::PackageSources = serde_json::from_value(serde_json::json!({
            "targets": [{"include": ["**"], "exclude": []}],
            "public_assets": ["lib/**"],
        }))
        .unwrap();
        assert!(!public.may_include_under("dep/"));
        assert!(public.may_include_under("lib/dep/"));
        assert!(public.matches("lib/.visible.txt"));
        assert!(!public.matches("lib/._ignored.txt"));
        let hidden: super::PackageSources = serde_json::from_value(serde_json::json!({
            "targets": [{"include": ["**"], "exclude": ["**/.dart_tool/**"]}],
            "public_assets": null,
        }))
        .unwrap();
        assert!(!hidden.may_include_under(".dart_tool/build/"));
        assert!(!hidden.may_include_under("dep/.dart_tool/build/"));
        assert!(hidden.may_include_under("lib/.visible/"));
    }

    #[test]
    fn ordered_glob_candidates_preserve_exhaustive_results() {
        let mut assets = BTreeMap::from([
            ("app|lib/model.json.g.part".to_owned(), ()),
            ("app|lib/model_other.g.part".to_owned(), ()),
            ("app|lib/sub/model.json.g.part".to_owned(), ()),
            ("app|lib/modèle.json.g.part".to_owned(), ()),
            ("app|web/model.dart".to_owned(), ()),
            ("app2|lib/model.json.g.part".to_owned(), ()),
            ("other|lib/model.json.g.part".to_owned(), ()),
        ]);
        // Include an overlay update after a previous search: the range must
        // observe the current map rather than a separately cached index.
        for pattern in [
            "lib/model.*.g.part",
            "**/*.g.part",
            "lib/??*.g.part",
            "lib/modèle.*",
            "web/model.dart",
            "missing*",
        ] {
            for package in ["app", "app2", "other", "absent"] {
                let exhaustive = assets
                    .keys()
                    .filter(|asset| {
                        let (asset_package, path) = asset.split_once('|').unwrap();
                        asset_package == package && matches_glob(pattern, path)
                    })
                    .collect::<Vec<_>>();
                let indexed = glob_candidates(&assets, package, pattern)
                    .filter(|asset| matches_glob(pattern, asset.split_once('|').unwrap().1))
                    .collect::<Vec<_>>();
                assert_eq!(indexed, exhaustive, "{package}: {pattern}");
            }
        }
        let before = glob_candidates(&assets, "app", "lib/model.*.g.part").count();
        assets.insert("app|lib/model.second.g.part".to_owned(), ());
        assert_eq!(
            glob_candidates(&assets, "app", "lib/model.*.g.part").count(),
            before + 1
        );
        assets.remove("app|lib/model.json.g.part");
        assert_eq!(
            glob_candidates(&assets, "app", "lib/model.*.g.part").count(),
            before
        );
        assert_eq!(glob_candidates(&assets, "app", "**").count(), 5);
    }

    #[test]
    fn asset_matches_glob_checks_package_path_and_separator() {
        assert!(asset_matches_glob(
            "app|lib/src/model.dart",
            "app",
            "lib/**/*.dart"
        ));
        assert!(!asset_matches_glob(
            "other|lib/src/model.dart",
            "app",
            "lib/**/*.dart"
        ));
        assert!(!asset_matches_glob(
            "app|lib/src/model.txt",
            "app",
            "lib/**/*.dart"
        ));
        assert!(!asset_matches_glob("lib/src/model.dart", "app", "**"));
        assert!(asset_matches_glob("app|lib/a|b.dart", "app", "lib/*.dart"));
    }

    #[test]
    fn glob_supports_recursive_and_single_segment_wildcards() {
        assert!(matches_glob("lib/**.dart", "lib/src/model.dart"));
        assert!(matches_glob("lib/**.dart", "lib/model.dart"));
        assert!(!matches_glob("lib/**.dart", "lib/src/model.txt"));
        assert!(matches_glob("lib/**/a**.dart", "lib/a.dart"));
        assert!(matches_glob("lib/**/a**.dart", "lib/src/a/b.dart"));
        assert!(matches_glob("lib/**/a*b**.dart", "lib/aabb/c/ab.dart"));
        assert!(matches_glob("lib/a**/b.dart", "lib/abc/d/b.dart"));
        assert!(!matches_glob("lib/a**/b.dart", "lib/b.dart"));
        assert!(!matches_glob("lib/***/b.dart", "lib/b.dart"));
        assert!(!matches_glob("lib/?.dart", "lib/😀.dart"));
        assert!(matches_glob("lib/??.dart", "lib/😀.dart"));
        assert!(matches_glob("lib/**/*.dart", "lib/model.dart"));
        assert!(matches_glob("lib/**/*.dart", "lib/src/model.dart"));
        assert!(matches_glob("lib/*.dart", "lib/model.dart"));
        assert!(!matches_glob("lib/*.dart", "lib/src/model.dart"));
        assert!(matches_glob("lib/??.dart", "lib/ab.dart"));
        assert!(!matches_glob("lib/??.dart", "lib/a.dart"));
        assert!(matches_glob("lib/model_*.g.part", "lib/model_001.g.part"));
        assert!(matches_glob("lib/*.*.part", "lib/modèle.generated.part"));
        assert!(matches_glob("lib/*a*b*", "lib/aaabbb"));
        assert!(matches_glob("lib/*.dart", "lib/.dart"));
        assert!(!matches_glob("lib/model_*.g.part", "lib/model_001.g.dart"));
        assert!(matches_glob("lib/**/model.dart", "lib/src/deep/model.dart"));
        assert!(matches_glob("lib/**/model.dart", "lib/model.dart"));
        assert_eq!(glob_literal_prefix("lib/model_*.g.part"), "lib/model_");
        assert_eq!(glob_literal_prefix("**/*.dart"), "");

        let values = vec!["a|one".to_owned(), "b|two".to_owned(), "b|three".to_owned()];
        assert_eq!(lower_bound(&values, "a|one"), 0);
        assert_eq!(lower_bound(&values, "b|two"), 1);
        assert_eq!(lower_bound(&values, "c|none"), 3);
    }

    #[test]
    fn package_scan_prunes_out_of_source_paths_and_symlinks() {
        let temp = TempDir::new();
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
}
