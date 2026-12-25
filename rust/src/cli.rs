use std::env;
use std::io;
use std::path::PathBuf;
pub(crate) struct Options {
    pub(crate) command: String,
    pub(crate) root: PathBuf,
    pub(crate) dart_binary: Option<String>,
    pub(crate) worker: Option<String>,
    /// Builders opted into API-signature early cutoff (ADR 0056), as
    /// normalized builder keys. Validated against the configured builders
    /// at plan time; an empty set keeps every builder content-keyed.
    pub(crate) api_cutoff: std::collections::BTreeSet<String>,
    pub(crate) interval_ms: Option<u64>,
    pub(crate) jobs: usize,
    pub(crate) background: bool,
    pub(crate) show_help: bool,
    pub(crate) show_version: bool,
    pub(crate) build_arguments: Vec<String>,
    /// Parsed once at the native entry point; raw arguments remain for Dart's
    /// official configuration resolver and detached prewarm invocations.
    pub(crate) settings: BuildSettings,
    /// Validated by workspace discovery under all output-package locks.
    pub(crate) workspace_output_packages: std::collections::BTreeMap<String, PathBuf>,
    /// Package the command was invoked from. Stock normalizes root-relative
    /// `--define :builder` keys against it, which differs from the workspace
    /// root package when invoked from a member. Set by workspace discovery;
    /// the detached prewarm child receives it as an internal argument
    /// because its root is already the workspace root.
    pub(crate) current_package: Option<String>,
}

impl Options {
    pub(crate) fn parse(args: impl Iterator<Item = String>) -> io::Result<Self> {
        let mut args = args;
        let mut command = "build".to_owned();
        let mut command_seen = false;
        let mut root = env::current_dir()?;
        let mut dart_binary = None;
        let mut worker = None;
        let mut api_cutoff = std::collections::BTreeSet::new();
        let mut interval_ms = None;
        // Use a conservative placeholder until the command and filter options
        // are known. Unfiltered work gets the machine-based default below.
        let mut jobs = 1;
        let mut jobs_explicit = false;
        let mut background = false;
        let mut show_help = false;
        let mut show_version = false;
        let mut build_arguments = Vec::new();
        let mut current_package = None;
        while let Some(argument) = args.next() {
            if argument == "--mode" || argument.starts_with("--mode=") {
                return Err(io::Error::other(
                    "--mode was removed in 0.14.0; remove it to use native execution, or run dart run build_runner directly",
                ));
            }
            let (name, inline) = argument
                .split_once('=')
                .map_or((argument.as_str(), None), |(name, value)| {
                    (name, Some(value))
                });
            if matches!(
                name,
                "--root"
                    | "--dart"
                    | "--worker"
                    | "--interval-ms"
                    | "--jobs"
                    | "--api-cutoff"
                    | "--current-package"
            ) {
                let value = inline
                    .map(str::to_owned)
                    .or_else(|| args.next())
                    .filter(|value| !value.is_empty() && !value.starts_with('-'))
                    .ok_or_else(|| io::Error::other(format!("{name} needs a value")))?;
                match name {
                    "--root" => root = PathBuf::from(value),
                    "--dart" => dart_binary = Some(value),
                    "--worker" => worker = Some(value),
                    "--current-package" => current_package = Some(value),
                    "--api-cutoff" => {
                        api_cutoff.insert(normalize_builder_key(&value));
                    }
                    "--jobs" => {
                        jobs = value
                            .parse()
                            .map_err(|_| io::Error::other("--jobs must be a positive integer"))?;
                        if jobs == 0 {
                            return Err(io::Error::other("--jobs must be greater than zero"));
                        }
                        jobs_explicit = true;
                    }
                    "--interval-ms" => {
                        let interval = value.parse().map_err(|_| {
                            io::Error::other("--interval-ms must be a positive integer")
                        })?;
                        if interval == 0 {
                            return Err(io::Error::other(
                                "--interval-ms must be greater than zero",
                            ));
                        }
                        interval_ms = Some(interval);
                    }
                    _ => unreachable!(),
                }
                continue;
            }
            if !command_seen && !argument.starts_with('-') {
                if !build_arguments.is_empty() {
                    return Err(io::Error::other("Build arguments must follow the command"));
                }
                command = argument;
                command_seen = true;
                continue;
            }
            match argument.as_str() {
                "--background" => background = true,
                "--help" | "-h" => show_help = true,
                "--version" => show_version = true,
                "--" => {
                    build_arguments.push(argument);
                    let rest: Vec<String> = args.by_ref().collect();
                    build_arguments.extend(rest);
                }
                _ => {
                    build_arguments.push(argument.clone());
                    if build_option_takes_value(&argument)
                        && let Some(value) = args.next()
                    {
                        build_arguments.push(value);
                    }
                }
            }
        }
        if command == "aot-prewarm" {
            return Err(io::Error::other("aot-prewarm was removed; use prewarm"));
        }
        if background && command != "prewarm" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("--background is only supported with prewarm: {command}"),
            ));
        }
        if !api_cutoff.is_empty() && !matches!(command.as_str(), "build" | "watch") {
            return Err(io::Error::other(
                "--api-cutoff is only supported with build and watch",
            ));
        }
        if show_help && !matches!(command.as_str(), "build" | "watch" | "prewarm") {
            return Err(io::Error::other(format!("Unsupported command: {command}")));
        }
        let settings = match BuildSettings::parse(&build_arguments) {
            Ok(settings) => settings,
            // Help/version do not execute a build and tolerate build arguments.
            Err(_) if show_help || show_version => BuildSettings::default(),
            Err(error) => return Err(error),
        };
        if settings.force_aot && settings.force_jit {
            return Err(io::Error::other(
                "Only one of --force-aot and --force-jit may be used",
            ));
        }
        if settings.workspace
            && (!matches!(command.as_str(), "build" | "watch" | "prewarm")
                || settings.only_check
                || settings.keep_modified_outputs
                || !settings.build_filters.is_empty())
        {
            return Err(io::Error::other(
                "--workspace currently supports build, watch and prewarm without filters or output policies",
            ));
        }
        let filtered_command =
            matches!(command.as_str(), "build" | "watch") && !settings.build_filters.is_empty();
        if !jobs_explicit && !filtered_command {
            // Worker processes each carry a full analyzer instance (~1 GiB on
            // large workspaces), so unfiltered default parallelism follows
            // machine CPUs capped by available memory where detectable.
            jobs = default_worker_count();
        }
        Ok(Self {
            root,
            dart_binary,
            worker,
            api_cutoff,
            interval_ms,
            jobs,
            background,
            show_help,
            show_version,
            build_arguments,
            settings,
            workspace_output_packages: std::collections::BTreeMap::new(),
            current_package,
            command,
        })
    }

    pub(crate) fn native_supported(&self) -> bool {
        let settings = &self.settings;
        matches!(
            self.command.as_str(),
            "build" | "watch" | "prewarm" | "--help" | "-h" | "--version"
        ) && (self.command == "build" || (!settings.only_check && !settings.keep_modified_outputs))
            && (matches!(self.command.as_str(), "build" | "watch")
                || (!settings.deletion_flag && settings.build_filters.is_empty()))
    }
}

/// Normalizes a builder key the way `--define` spells it: `pkg|name`
/// becomes `pkg:name`, and a bare `name` becomes `name:name`.
fn normalize_builder_key(key: &str) -> String {
    let mut normalized = key.replacen('|', ":", 1);
    if !normalized.contains(':') {
        normalized = format!("{normalized}:{normalized}");
    }
    normalized
}

fn build_option_takes_value(argument: &str) -> bool {
    matches!(
        argument,
        "--build-filter" | "--config" | "-c" | "--define" | "--enable-experiment"
    )
}

/// Lexical capability check only. Dart/build_config owns normalized overrides
/// and configuration parsing. Build arguments retain their original spelling and values.
#[derive(Default)]
pub(crate) struct BuildSettings {
    pub(crate) workspace: bool,
    pub(crate) only_check: bool,
    pub(crate) keep_modified_outputs: bool,
    /// Implicit pre-2.16 policy; does not select the explicit demand-only mode.
    pub(crate) legacy_keep_modified_outputs: bool,
    pub(crate) release: bool,
    pub(crate) defines: Vec<String>,
    pub(crate) experiments: Vec<String>,
    pub(crate) config: Option<String>,
    pub(crate) build_filters: Vec<crate::build_filter::BuildFilter>,
    pub(crate) force_aot: bool,
    pub(crate) force_jit: bool,
    deletion_flag: bool,
}

impl BuildSettings {
    pub(crate) fn keeps_modified_outputs(&self) -> bool {
        self.keep_modified_outputs || self.legacy_keep_modified_outputs
    }

    pub(crate) fn parse(arguments: &[String]) -> io::Result<Self> {
        let mut expanded = Vec::new();
        let mut original = arguments.iter();
        while let Some(argument) = original.next() {
            if matches!(
                argument.as_str(),
                "--config" | "-c" | "--define" | "--build-filter" | "--enable-experiment"
            ) {
                expanded.push(argument.clone());
                if let Some(value) = original.next() {
                    expanded.push(value.clone());
                }
            } else if argument.starts_with("-c")
                && argument.len() > 2
                && !argument.contains(['\n', '\r'])
            {
                expanded.push(format!("--config={}", &argument[2..]));
            } else if argument.starts_with('-')
                && argument.len() > 1
                && argument[1..].chars().all(|flag| matches!(flag, 'r' | 'd'))
            {
                expanded.extend(argument[1..].chars().map(|flag| format!("-{flag}")));
            } else {
                expanded.push(argument.clone());
            }
        }
        let mut settings = Self::default();
        let mut args = expanded.iter();
        let mut pairs = std::collections::BTreeSet::new();
        while let Some(argument) = args.next() {
            match argument.as_str() {
                "--workspace" => settings.workspace = true,
                "--only-check" => settings.only_check = true,
                "--keep-modified-outputs" => settings.keep_modified_outputs = true,
                "--release" | "-r" => settings.release = true,
                "--no-release" => settings.release = false,
                "-d" | "--delete-conflicting-outputs" => settings.deletion_flag = true,
                "--force-aot" => settings.force_aot = true,
                "--force-jit" => settings.force_jit = true,
                _ => {
                    if argument.contains('=') && argument.contains(['\n', '\r']) {
                        return Err(io::Error::other("Unsupported inline option spelling"));
                    }
                    let (name, inline) = argument
                        .split_once('=')
                        .map_or((argument.as_str(), None), |(name, value)| {
                            (name, Some(value))
                        });
                    if !matches!(
                        name,
                        "--define" | "--config" | "-c" | "--build-filter" | "--enable-experiment"
                    ) || (name == "-c" && inline.is_some())
                    {
                        return Err(io::Error::other(format!(
                            "Unsupported native argument: {argument}"
                        )));
                    }
                    let value = inline
                        .or_else(|| args.next().map(String::as_str))
                        .ok_or_else(|| io::Error::other(format!("{name} requires a value")))?;
                    if name == "--build-filter" {
                        for filter in value.split(',') {
                            settings
                                .build_filters
                                .push(crate::build_filter::BuildFilter::parse(filter)?);
                        }
                    } else if name == "--enable-experiment" {
                        if value.split(',').any(str::is_empty) {
                            return Err(io::Error::other("Empty experiment name"));
                        }
                        settings
                            .experiments
                            .extend(value.split(',').map(str::to_owned));
                    } else if name == "--define" {
                        if value.split('=').count() < 3 {
                            return Err(io::Error::other(
                                "Expected --define <builder>=<option>=<value>",
                            ));
                        }
                        let parts: Vec<_> = value.split('=').collect();
                        let mut key = parts[0].replacen('|', ":", 1);
                        let root_relative = key.starts_with(':');
                        if !key.contains(':') {
                            key = format!("{key}:{key}");
                        }
                        if !pairs.insert((root_relative, key, parts[1].to_owned())) {
                            return Err(io::Error::other("Duplicate --define"));
                        }
                        settings.defines.push(value.to_owned());
                    } else {
                        settings.config = Some(value.to_owned());
                    }
                }
            }
        }
        if settings.only_check && settings.keep_modified_outputs {
            return Err(io::Error::other(
                "Cannot specify both --only-check and --keep-modified-outputs",
            ));
        }
        settings.config_path()?;
        Ok(settings)
    }

    /// Mirrors AssetId's POSIX normalization, independent of the host OS.
    pub(crate) fn config_path(&self) -> io::Result<Option<String>> {
        let Some(key) = &self.config else {
            return Ok(None);
        };
        let raw = format!("build.{key}.yaml").replace('\\', "/");
        let mut segments = Vec::new();
        for segment in raw.split('/') {
            match segment {
                "" | "." => {}
                ".." => {
                    if segments.pop().is_none() {
                        return Err(io::Error::other("Config asset must be within the package"));
                    }
                }
                _ => segments.push(segment),
            }
        }
        Ok(Some(segments.join("/")))
    }
}

/// The default worker count: logical CPUs capped by available memory at
/// roughly one worker per GiB, since each Dart worker carries a full
/// analyzer instance (~1 GiB while a cold byte store is first filled).
fn default_worker_count() -> usize {
    let cpus = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1);
    match available_memory_gib() {
        Some(memory) => {
            let gib = memory.soft_gib.min(memory.hard_gib.unwrap_or(f64::MAX));
            let capped = worker_count_for(cpus, memory.soft_gib, memory.hard_gib);
            if capped < cpus {
                eprintln!(
                    "Rust defaulting --jobs to {capped} ({gib:.1} GiB available; pass --jobs to override)"
                );
            }
            capped
        }
        // No availability probe on this platform: keep the parallelism default.
        None => cpus,
    }
}

/// Available-memory reading: the host's instantaneous availability (soft)
/// plus, when present, headroom under a hard cgroup memory limit. Only
/// the soft reading may be overridden by the worker floor; the hard
/// headroom caps the result separately, even when it is not the smaller
/// of the two readings.
struct AvailableMemory {
    soft_gib: f64,
    hard_gib: Option<f64>,
}

/// Memory-capped worker count with a floor of two (or the CPU count when
/// smaller) for soft availability readings. Host available memory is an
/// instantaneous reading: transient pressure from page-cache reclaim or an
/// unrelated process must not serialize the whole build onto one worker,
/// and two workers is also the floor the resolver batch cap assumes. The
/// ~1 GiB per-worker peak only occurs while a cold byte store is first
/// filled. Hard cgroup headroom gets no floor and caps the floored count
/// separately: exceeding it risks OOM kills even when the host reading
/// alone would allow the floor.
fn worker_count_for(cpus: usize, soft_gib: f64, hard_gib: Option<f64>) -> usize {
    if !soft_gib.is_finite() || soft_gib < 0.0 {
        return 1;
    }
    let soft_count = cpus.min((soft_gib as usize).max(2.min(cpus)));
    match hard_gib {
        Some(hard_gib) if hard_gib.is_finite() && hard_gib >= 0.0 => {
            soft_count.min((hard_gib as usize).max(1))
        }
        Some(_) => 1,
        None => soft_count,
    }
}

/// Available memory in GiB: Linux `MemAvailable` bounded by the process's
/// cgroup memory limit (a container can see the host's MemAvailable while
/// being limited to much less). Unlimited/unreadable cgroups fall back to
/// `MemAvailable` alone.
#[cfg(target_os = "linux")]
fn available_memory_gib() -> Option<AvailableMemory> {
    let contents = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = contents
        .lines()
        .find(|line| line.starts_with("MemAvailable:"))?;
    let kb: f64 = line
        .strip_prefix("MemAvailable:")?
        .trim()
        .strip_suffix("kB")?
        .trim()
        .parse()
        .ok()?;
    Some(AvailableMemory {
        soft_gib: kb / 1_048_576.0,
        hard_gib: cgroup_available_memory_gib(),
    })
}

/// Remaining memory under the process's cgroup limit (v2 or v1), or None
/// when the cgroup is unlimited/unreadable.
#[cfg(target_os = "linux")]
fn cgroup_available_memory_gib() -> Option<f64> {
    let (limit_file, current_file) = cgroup_memory_files()?;
    let limit = std::fs::read_to_string(limit_file).ok()?;
    let current = std::fs::read_to_string(current_file).ok()?;
    cgroup_available_bytes(&limit, &current).map(|bytes| bytes as f64 / 1_073_741_824.0)
}

/// Locates this process's cgroup memory limit/usage files, for both the
/// v2 unified hierarchy (`memory.max`/`memory.current`) and v1
/// (`memory.limit_in_bytes`/`memory.usage_in_bytes`).
#[cfg(target_os = "linux")]
fn cgroup_memory_files() -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").ok();
    for line in cgroup.lines() {
        let mut fields = line.splitn(3, ':');
        let Some(controllers) = fields.nth(1) else {
            continue;
        };
        let path = fields.next().unwrap_or("");
        if controllers.is_empty() {
            // v2 unified hierarchy ("0::/path").
            let Some(dir) = cgroup_dir(
                path,
                "cgroup2",
                None,
                mountinfo.as_deref(),
                "/sys/fs/cgroup",
            ) else {
                continue;
            };
            return Some((dir.join("memory.max"), dir.join("memory.current")));
        }
        if controllers.split(',').any(|c| c == "memory") {
            let Some(dir) = cgroup_dir(
                path,
                "cgroup",
                Some("memory"),
                mountinfo.as_deref(),
                "/sys/fs/cgroup/memory",
            ) else {
                continue;
            };
            return Some((
                dir.join("memory.limit_in_bytes"),
                dir.join("memory.usage_in_bytes"),
            ));
        }
    }
    None
}

/// Maps a cgroup path from /proc/self/cgroup onto the mount point
/// /proc/self/mountinfo reports for the hierarchy of `fstype` (v1 mounts are
/// further matched by `controller` in their super options). Falls back to
/// the conventional sysfs location when mountinfo is unavailable or lacks
/// the mount; a mount under which the path cannot be expressed yields None
/// — appending blindly would read the hierarchy root instead of the
/// process's cgroup.
#[cfg(target_os = "linux")]
fn cgroup_dir(
    path: &str,
    fstype: &str,
    controller: Option<&str>,
    mountinfo: Option<&str>,
    fallback: &str,
) -> Option<std::path::PathBuf> {
    if let Some(info) = mountinfo
        && let Some((root, point)) = cgroup_mount(info, fstype, controller)
    {
        return cgroup_dir_for(root, point, path);
    }
    Some(std::path::PathBuf::from(fallback).join(path.trim_start_matches('/')))
}

/// Finds the (root, mount point) of the cgroup hierarchy of `fstype` in
/// /proc/self/mountinfo text; v1 mounts match only when `controller` appears
/// in their super options.
#[cfg(any(target_os = "linux", test))]
fn cgroup_mount<'a>(
    mountinfo: &'a str,
    fstype: &str,
    controller: Option<&str>,
) -> Option<(&'a str, &'a str)> {
    for line in mountinfo.lines() {
        let Some((before, after)) = line.split_once(" - ") else {
            continue;
        };
        let pre: Vec<&str> = before.split_whitespace().collect();
        let (Some(&root), Some(&point)) = (pre.get(3), pre.get(4)) else {
            continue;
        };
        let mut post = after.split_whitespace();
        let (Some(fs), Some(_source), Some(super_options)) =
            (post.next(), post.next(), post.next())
        else {
            continue;
        };
        if fs != fstype {
            continue;
        }
        if let Some(want) = controller
            && !super_options.split(',').any(|opt| opt == want)
        {
            continue;
        }
        return Some((root, point));
    }
    None
}

/// Maps a cgroup path from /proc/self/cgroup to a directory under the
/// hierarchy's mount point, given the mount's root. Returns None when the
/// path cannot be expressed under that root — the process's cgroup is then
/// not visible inside the mount, and no files exist to read.
#[cfg(any(target_os = "linux", test))]
fn cgroup_dir_for(
    mount_root: &str,
    mount_point: &str,
    cgroup_path: &str,
) -> Option<std::path::PathBuf> {
    let relative = if mount_root == "/" {
        cgroup_path
    } else if cgroup_path == mount_root {
        "/"
    } else {
        cgroup_path.strip_prefix(&format!("{mount_root}/"))?
    };
    Some(std::path::PathBuf::from(mount_point).join(relative.trim_start_matches('/')))
}

/// Effective headroom from a cgroup limit/usage pair. `max` and the v1
/// PAGE_COUNTER_MAX sentinel mean "unlimited" → None (caller falls back to
/// the host's MemAvailable).
#[cfg(any(target_os = "linux", test))]
fn cgroup_available_bytes(limit: &str, current: &str) -> Option<u64> {
    let limit = limit.trim();
    if limit == "max" {
        return None;
    }
    let limit: u64 = limit.parse().ok()?;
    if limit >= 1 << 60 {
        return None;
    }
    let current: u64 = current.trim().parse().ok()?;
    Some(limit.saturating_sub(current))
}

/// macOS has no MemAvailable-style counter; estimate it from `vm_stat`
/// (present on every macOS install) as free + inactive + speculative pages —
/// the pages that can back new allocations without swapping.
#[cfg(target_os = "macos")]
fn available_memory_gib() -> Option<AvailableMemory> {
    // Invoked by absolute path so a compromised PATH cannot substitute the binary.
    let output = std::process::Command::new("/usr/bin/vm_stat")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_vm_stat_available_gib(&String::from_utf8_lossy(&output.stdout)).map(|soft_gib| {
        AvailableMemory {
            soft_gib,
            hard_gib: None,
        }
    })
}

/// Parses `vm_stat` output into an available-memory estimate in GiB.
#[cfg(any(target_os = "macos", test))]
fn parse_vm_stat_available_gib(text: &str) -> Option<f64> {
    let page_size = text
        .lines()
        .next()
        .and_then(|line| line.rsplit("page size of ").next())
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse::<f64>().ok())
        .unwrap_or(16384.0);
    let mut pages = 0.0;
    for stat in ["Pages free:", "Pages inactive:", "Pages speculative:"] {
        let value: f64 = text
            .lines()
            .find(|line| line.starts_with(stat))
            .and_then(|line| line[stat.len()..].trim().trim_end_matches('.').parse().ok())?;
        pages += value;
    }
    Some(pages * page_size / 1_073_741_824.0)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn available_memory_gib() -> Option<AvailableMemory> {
    None
}

#[cfg(test)]
mod tests {
    use super::{
        cgroup_available_bytes, cgroup_dir_for, cgroup_mount, parse_vm_stat_available_gib,
        worker_count_for,
    };

    #[test]
    fn worker_count_caps_by_memory_with_a_floor_of_two() {
        // Transient low availability must not serialize the build.
        assert_eq!(worker_count_for(4, 0.3, None), 2);
        assert_eq!(worker_count_for(8, 1.9, None), 2);
        // The memory cap still applies above the floor.
        assert_eq!(worker_count_for(8, 3.9, None), 3);
        assert_eq!(worker_count_for(4, 16.0, None), 4);
        // Single-CPU machines stay at one worker.
        assert_eq!(worker_count_for(1, 0.3, None), 1);
        assert_eq!(worker_count_for(2, 0.3, None), 2);
        // Hard cgroup headroom caps separately, even when the soft
        // reading is lower and the floor would otherwise apply.
        assert_eq!(worker_count_for(4, 0.5, Some(1.5)), 1);
        assert_eq!(worker_count_for(2, 1.4, Some(1.4)), 1);
        assert_eq!(worker_count_for(4, 0.3, Some(0.3)), 1);
        assert_eq!(worker_count_for(8, 3.9, Some(3.9)), 3);
        assert_eq!(worker_count_for(4, 0.3, Some(8.0)), 2);
        assert_eq!(worker_count_for(4, 16.0, Some(2.5)), 2);
        // Malformed probe values fall back to one worker.
        assert_eq!(worker_count_for(4, f64::NAN, None), 1);
        assert_eq!(worker_count_for(4, f64::INFINITY, None), 1);
        assert_eq!(worker_count_for(4, -1.0, None), 1);
        assert_eq!(worker_count_for(4, 16.0, Some(f64::NAN)), 1);
    }

    #[test]
    fn shared_cli_contract() {
        let cases: serde_json::Value =
            serde_json::from_str(include_str!("../../test/data/cli_contract.json")).unwrap();
        for case in cases.as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let arguments = case["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_owned());
            let parsed = super::Options::parse(arguments);
            let accepted = parsed
                .as_ref()
                .is_ok_and(|o| o.show_help || o.show_version || o.native_supported());
            assert_eq!(accepted, case["accepted"].as_bool().unwrap(), "{name}");
            if !accepted {
                continue;
            }
            let options = parsed.unwrap();
            assert_eq!(options.show_help, case["help"], "{name}");
            assert_eq!(options.show_version, case["version"], "{name}");
            if options.show_help || options.show_version {
                continue;
            }
            assert_eq!(
                serde_json::json!(options.build_arguments),
                case["build_arguments"],
                "{name}"
            );
            let settings = options.settings;
            if matches!(
                name,
                "build --workspace"
                    | "watch --workspace"
                    | "prewarm --workspace"
                    | "prewarm --background --workspace"
            ) {
                assert!(settings.workspace);
            }
            let config_path = settings.config_path().unwrap();
            let actual = serde_json::json!({
                "config": settings.config, "config_path": config_path, "release": settings.release,
                "defines": settings.defines, "filters": settings.build_filters.len(),
                "experiments": settings.experiments,
                "only_check": settings.only_check,
                "keep_modified_outputs": settings.keep_modified_outputs,
                "deletion": settings.deletion_flag,
                "force_aot": settings.force_aot, "force_jit": settings.force_jit,
            });
            assert_eq!(actual, case["settings"], "{name}");
        }
    }

    #[test]
    fn invalid_settings_report_the_cause_at_entry() {
        for (argument, message) in [
            ("--unknown", "Unsupported native argument"),
            (
                "--build-filter=lib/[ab].g.dart",
                "Unsupported native build filter",
            ),
            ("--define=a=b", "Expected --define"),
        ] {
            let error = super::Options::parse(["build", argument].into_iter().map(str::to_owned))
                .err()
                .unwrap();
            assert!(error.to_string().contains(message), "{error}");
        }
    }

    #[test]
    fn api_cutoff_collects_normalized_builder_keys() {
        let options = super::Options::parse(
            [
                "build",
                "--api-cutoff",
                "json_serializable",
                "--api-cutoff=source_gen|combining_builder",
                "--api-cutoff",
                "json_serializable:json_serializable",
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .unwrap();
        assert_eq!(
            options.api_cutoff,
            [
                "json_serializable:json_serializable".to_owned(),
                "source_gen:combining_builder".to_owned(),
            ]
            .into_iter()
            .collect()
        );
        // The flag is consumed by the frontend, never forwarded as a
        // build argument.
        assert!(options.build_arguments.is_empty());
        // Prewarm never plans, so it must not silently accept the flag.
        assert!(
            super::Options::parse(
                ["prewarm", "--api-cutoff=app:factory"]
                    .into_iter()
                    .map(str::to_owned)
            )
            .is_err()
        );
        let plain = super::Options::parse(["build"].into_iter().map(str::to_owned)).unwrap();
        assert!(plain.api_cutoff.is_empty());
        assert!(
            super::Options::parse(["build", "--api-cutoff"].into_iter().map(str::to_owned))
                .is_err()
        );
    }

    #[test]
    fn supported_build_filter_vector_and_command_boundary() {
        for command in ["build", "watch"] {
            let options = super::Options::parse(
                [
                    command,
                    "--build-filter",
                    "lib/a,lib/b",
                    "--build-filter=package:app*/**",
                    "--force-jit",
                ]
                .into_iter()
                .map(str::to_owned),
            )
            .unwrap();
            assert!(options.native_supported());
            assert_eq!(options.settings.build_filters.len(), 3);
        }
        let options = super::Options::parse(
            ["prewarm", "--build-filter=lib/**"]
                .into_iter()
                .map(str::to_owned),
        )
        .unwrap();
        assert!(!options.native_supported());
    }

    #[test]
    fn filtered_jobs_default_to_one_but_honor_explicit_values() {
        for command in ["build", "watch"] {
            let default = super::Options::parse(
                [command, "--build-filter=lib/a.final,lib/b.final"]
                    .into_iter()
                    .map(str::to_owned),
            )
            .unwrap();
            assert_eq!(default.jobs, 1, "{command}");

            let explicit = super::Options::parse(
                [
                    command,
                    "--build-filter=lib/a.final,lib/b.final",
                    "--jobs=4",
                ]
                .into_iter()
                .map(str::to_owned),
            )
            .unwrap();
            assert_eq!(explicit.jobs, 4, "{command}");
        }

        let unfiltered =
            super::Options::parse(["build", "--jobs=3"].into_iter().map(str::to_owned)).unwrap();
        assert_eq!(unfiltered.jobs, 3);
        let prewarm =
            super::Options::parse(["prewarm", "--jobs=2"].into_iter().map(str::to_owned)).unwrap();
        assert_eq!(prewarm.jobs, 2);
    }

    #[test]
    fn background_is_scoped_to_prewarm() {
        assert!(
            super::Options::parse(["prewarm", "--background"].into_iter().map(str::to_owned))
                .unwrap()
                .background
        );
        assert!(
            !super::Options::parse(["prewarm"].into_iter().map(str::to_owned))
                .unwrap()
                .background
        );
        assert!(
            super::Options::parse(["build", "--background"].into_iter().map(str::to_owned))
                .is_err()
        );
    }

    #[test]
    fn cgroup_memory_detection_parses_mounts_paths_and_headroom() {
        // Path mapping relative to mount root.
        assert_eq!(
            cgroup_dir_for("/", "/sys/fs/cgroup", "/docker/abc"),
            Some(std::path::PathBuf::from("/sys/fs/cgroup/docker/abc"))
        );
        assert_eq!(
            cgroup_dir_for("/docker/abc", "/sys/fs/cgroup", "/docker/abc"),
            Some(std::path::PathBuf::from("/sys/fs/cgroup"))
        );
        assert_eq!(
            cgroup_dir_for("/docker", "/sys/fs/cgroup", "/docker/abc/x"),
            Some(std::path::PathBuf::from("/sys/fs/cgroup/abc/x"))
        );
        assert_eq!(
            cgroup_dir_for("/kubepods", "/sys/fs/cgroup", "/docker/abc"),
            None
        );
        assert_eq!(
            cgroup_dir_for("/docker/ab", "/sys/fs/cgroup", "/docker/abc"),
            None
        );

        // Mount selection for v2 and v1 memory controller.
        let mountinfo = "\
35 27 0:31 / /sys/fs/cgroup ro,nosuid,nodev,noexec shared:9 - cgroup2 cgroup2 rw,nsdelegate
29 27 0:25 /docker/x /sys/fs/cgroup/memory rw,nosuid,nodev,noexec shared:7 - cgroup cgroup rw,memory
";
        assert_eq!(
            cgroup_mount(mountinfo, "cgroup2", None),
            Some(("/", "/sys/fs/cgroup"))
        );
        assert_eq!(
            cgroup_mount(mountinfo, "cgroup", Some("memory")),
            Some(("/docker/x", "/sys/fs/cgroup/memory"))
        );
        assert_eq!(cgroup_mount(mountinfo, "cgroup", Some("cpu")), None);

        // Headroom calculation and clamping.
        assert_eq!(cgroup_available_bytes("max", "0"), None);
        assert_eq!(cgroup_available_bytes("9223372036854771712", "0"), None);
        let gib = 1u64 << 30;
        assert_eq!(
            cgroup_available_bytes("4294967296", &(gib + gib / 2).to_string()),
            Some(2 * gib + gib / 2)
        );
        assert_eq!(cgroup_available_bytes("1024", "4096"), Some(0));
        assert_eq!(cgroup_available_bytes("not-a-number", "0"), None);
    }

    #[test]
    fn vm_stat_parse_counts_reusable_pages_and_rejects_missing_stats() {
        // `vm_stat` output shape (Apple Silicon page size = 16384).
        let text = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n\
                    Pages free:                              100000.\n\
                    Pages active:                           400000.\n\
                    Pages inactive:                         200000.\n\
                    Pages speculative:                       50000.\n\
                    Pages occupied by compressor:                 0.\n";
        let gib = parse_vm_stat_available_gib(text).unwrap();
        // (100000 + 200000 + 50000) * 16384 bytes = 5.35 GiB
        assert!((gib - 5.35).abs() < 0.01, "unexpected estimate: {gib}");
        assert!(parse_vm_stat_available_gib("no stats").is_none());
    }
}
