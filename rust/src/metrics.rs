use crate::builder::{BuilderKind, RustBuildConfig};
use crate::graph::GraphState;
use crate::plan::BuildSpec;
use crate::snapshot::Snapshot;
use crate::worker::PoolMetrics;
use crate::workspace::WorkspaceReadMetrics;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt::Display;
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MetricsMode {
    Off,
    Summary,
    Full,
}

fn parse_mode(value: Option<&str>) -> MetricsMode {
    match value {
        Some("1") => MetricsMode::Full,
        Some("summary") => MetricsMode::Summary,
        _ => MetricsMode::Off,
    }
}

fn metrics_mode() -> MetricsMode {
    static MODE: OnceLock<MetricsMode> = OnceLock::new();
    *MODE.get_or_init(|| parse_mode(env::var("BUILD_RUNNER_ACCELERATOR_METRICS").ok().as_deref()))
}

pub(crate) fn summary_enabled() -> bool {
    metrics_mode() != MetricsMode::Off
}

pub(crate) fn full_enabled() -> bool {
    metrics_mode() == MetricsMode::Full
}

/// Enables the pre-worker plan diagnostics used to investigate unexpectedly
/// large action graphs. The plan-only mode implies metrics so one environment
/// variable is sufficient when reproducing a large workspace.
pub(crate) fn plan_metrics_enabled() -> bool {
    full_enabled() || plan_only_enabled()
}

pub(crate) fn plan_only_enabled() -> bool {
    env::var("BUILD_RUNNER_ACCELERATOR_PLAN_ONLY")
        .map(|value| value == "1")
        .unwrap_or(false)
}

pub(crate) fn print_plan_stage(stage: &str, details: impl Display) {
    print_plan_stage_with_rss(stage, process_rss_kb(), details);
}

fn print_plan_stage_with_rss(stage: &str, rss_kb: u64, details: impl Display) {
    eprintln!("Rust plan metrics: stage={stage} rss_kb={rss_kb} {details}");
}

/// Print a compact breakdown without cloning any BuildSpec-owned strings.
/// This is intentionally called before worker setup: the large-workspace
/// investigation must still produce useful output when action execution never
/// starts.
pub(crate) fn print_plan_spec_metrics(stage: &str, specs: &[BuildSpec], config: &RustBuildConfig) {
    let rss_kb = process_rss_kb();
    let mut scopes = BTreeMap::<(&str, &str, &str, u32, bool, bool), usize>::new();
    let mut action_keys = BTreeSet::<(&str, &str, &str)>::new();
    let mut builder_inputs = BTreeSet::<(&str, &str, &str)>::new();
    let mut outputs = BTreeSet::<&str>::new();
    let mut required_input_definitions = BTreeSet::<&str>::new();
    let mut output_edges = 0;
    let mut normal_specs = 0;
    let mut post_process_specs = 0;
    let mut optional_specs = 0;
    let mut required_input_specs = 0;
    let mut duplicate_action_keys = 0;
    let mut duplicate_builder_inputs = 0;

    for spec in specs {
        let is_post_process = spec.instance.builder.kind == BuilderKind::PostProcess;
        if is_post_process {
            post_process_specs += 1;
        } else {
            normal_specs += 1;
        }
        if spec.instance.builder.is_optional {
            optional_specs += 1;
        }
        if !spec.instance.builder.required_input_suffixes.is_empty() {
            required_input_specs += 1;
            required_input_definitions.insert(spec.instance.builder.id.as_str());
        }
        output_edges += spec.outputs.len();
        outputs.extend(spec.outputs.iter().map(String::as_str));

        let action_key = (
            spec.instance.target.as_str(),
            spec.instance.instance_key.as_str(),
            spec.input.as_str(),
        );
        if !action_keys.insert(action_key) {
            duplicate_action_keys += 1;
        }
        let builder_input = (
            spec.instance.builder.id.as_str(),
            spec.instance.package.as_str(),
            spec.input.as_str(),
        );
        if !builder_inputs.insert(builder_input) {
            duplicate_builder_inputs += 1;
        }

        let scope = (
            spec.instance.package.as_str(),
            spec.instance.target.as_str(),
            spec.instance.builder.id.as_str(),
            spec.instance.phase,
            is_post_process,
            spec.instance.builder.is_optional,
        );
        *scopes.entry(scope).or_default() += 1;
    }

    print_plan_stage_with_rss(
        stage,
        rss_kb,
        format_args!(
            "specs={} normal_specs={} post_process_specs={} optional_specs={} required_input_specs={} required_input_definitions={} output_edges={} unique_outputs={} duplicate_action_keys={} duplicate_builder_inputs={}",
            specs.len(),
            normal_specs,
            post_process_specs,
            optional_specs,
            required_input_specs,
            required_input_definitions.len(),
            output_edges,
            outputs.len(),
            duplicate_action_keys,
            duplicate_builder_inputs,
        ),
    );

    for ((package, target, builder, phase, is_post_process, is_optional), count) in scopes {
        let required_inputs = config
            .definition(builder)
            .map(|definition| definition.required_input_suffixes.len())
            .unwrap_or(0);
        eprintln!(
            "Rust plan breakdown: stage={stage} package={package} target={target} builder={builder} phase={phase} kind={} optional={is_optional} required_inputs={required_inputs} specs={count}",
            if is_post_process {
                "post_process"
            } else {
                "normal"
            },
        );
    }
}

pub(crate) fn print_graph_action_metrics(state: &GraphState) {
    let rss_kb = process_rss_kb();
    let mut builder_inputs = BTreeSet::<(&str, &str)>::new();
    let mut statuses = BTreeMap::<&str, usize>::new();
    let mut duplicate_builder_inputs = 0;
    for action in state.actions.values() {
        if !builder_inputs.insert((action.builder.as_str(), action.input.as_str())) {
            duplicate_builder_inputs += 1;
        }
        *statuses.entry(action.status.as_str()).or_default() += 1;
    }
    print_plan_stage_with_rss(
        "graph-actions",
        rss_kb,
        format_args!(
            "actions={} unique_builder_inputs={} duplicate_builder_inputs={} statuses={:?}",
            state.actions.len(),
            builder_inputs.len(),
            duplicate_builder_inputs,
            statuses,
        ),
    );
}

#[cfg(target_os = "linux")]
fn process_rss_kb() -> u64 {
    let Ok(status) = fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|value| value.split_whitespace().next())
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

#[cfg(not(target_os = "linux"))]
fn process_rss_kb() -> u64 {
    0
}

#[derive(Clone, Copy, Default)]
pub(crate) struct SchedulerMetrics {
    pub normal_barrier_idle_slot_us: u64,
}

pub(crate) fn print_scheduler_metrics(metrics: SchedulerMetrics) {
    eprintln!(
        "Rust scheduler metrics: workspace_normal_barrier_idle_slot_us={}",
        metrics.normal_barrier_idle_slot_us
    );
}

pub(crate) fn print_pool_metrics(metrics: PoolMetrics, full: bool) {
    eprintln!("{}", format_pool_metrics(metrics, full));
}

fn format_pool_metrics(metrics: PoolMetrics, full: bool) -> String {
    let json_size = if full {
        format!(
            " build_result_json_bytes={}",
            metrics.client.build_result_json_bytes
        )
    } else {
        String::new()
    };
    format!(
        "Rust metrics: workers_active={} worker_starts_total={} worker_initializes_total={} worker_package_switches_total={} worker_resets_total={} resolver_resets_total={} worker_start_us={} worker_initialize_us={} worker_package_switch_us={} worker_reset_us={} resolver_reset_us={} build_us={} asset_rpc_us={} ipc_frames_sent={} ipc_frames_received={} ipc_bytes_sent={} ipc_bytes_received={} build_result_frames={} build_result_bytes={}{json_size} batch_pre_encoded={} batch_pre_encode_us={} asset_requests={} read_requests={} read_bytes={} binary_read_responses={} path_read_responses={} can_read_requests={} find_assets_requests={} find_assets_results={} list_visible_assets_requests={} list_visible_assets_results={} resolve_assets_requests={} resolve_assets_results={} workspace_reset_full_overlay_entries={} workspace_reset_full_deleted_entries={} workspace_reset_full_overlay_bytes={} workspace_reset_delta_puts={} workspace_reset_delta_deletes={} workspace_reset_delta_releases={} workspace_reset_blob_bytes_written={} workspace_reset_blob_files_written={}",
        metrics.active_workers,
        metrics.worker_starts,
        metrics.worker_initializes,
        metrics.worker_package_switches,
        metrics.worker_resets,
        metrics.resolver_resets,
        metrics.client.worker_start_us,
        metrics.client.worker_initialize_us,
        metrics.client.worker_package_switch_us,
        metrics.client.worker_reset_us,
        metrics.client.resolver_reset_us,
        metrics.client.build_us,
        metrics.client.asset_rpc_us,
        metrics.client.ipc_frames_sent,
        metrics.client.ipc_frames_received,
        metrics.client.ipc_bytes_sent,
        metrics.client.ipc_bytes_received,
        metrics.client.build_result_frames,
        metrics.client.build_result_bytes,
        metrics.client.batch_pre_encoded,
        metrics.client.batch_pre_encode_us,
        metrics.client.asset_requests,
        metrics.client.read_requests,
        metrics.client.read_bytes,
        metrics.client.binary_read_responses,
        metrics.client.path_read_responses,
        metrics.client.can_read_requests,
        metrics.client.find_assets_requests,
        metrics.client.find_assets_results,
        metrics.client.list_visible_assets_requests,
        metrics.client.list_visible_assets_results,
        metrics.client.resolve_assets_requests,
        metrics.client.resolve_assets_results,
        metrics.workspace_reset.full_overlay_entries,
        metrics.workspace_reset.full_deleted_entries,
        metrics.workspace_reset.full_overlay_bytes,
        metrics.workspace_reset.delta_puts,
        metrics.workspace_reset.delta_deletes,
        metrics.workspace_reset.delta_releases,
        metrics.workspace_reset.blob_bytes_written,
        metrics.workspace_reset.blob_files_written,
    )
}

pub(crate) fn print_workspace_read_metrics(metrics: WorkspaceReadMetrics) {
    eprintln!(
        "Rust workspace metrics: asset_read_cache_hits={} asset_read_cache_misses={}",
        metrics.asset_read_cache_hits, metrics.asset_read_cache_misses,
    );
}

#[derive(Debug, Default)]
pub(crate) struct FilesystemMetrics {
    pub(crate) initial_scan_us: u128,
    pub(crate) initial_scan_assets: usize,
    pub(crate) initial_scan_bytes: u64,
    pub(crate) initial_generated_us: u128,
    pub(crate) initial_dependencies_us: u128,
    pub(crate) initial_globs_us: u128,
    pub(crate) dirty_check_us: u128,
    pub(crate) post_scan_us: u128,
    pub(crate) post_assets_us: u128,
}

pub(crate) fn snapshot_summary(snapshot: &Snapshot) -> (usize, u64) {
    (
        snapshot.len(),
        snapshot.values().map(|asset| asset.size).sum(),
    )
}

pub(crate) fn print_filesystem_metrics(metrics: &FilesystemMetrics) {
    eprintln!(
        "Rust filesystem metrics: initial_scan_us={} initial_scan_assets={} initial_scan_bytes={} initial_generated_us={} initial_dependencies_us={} initial_globs_us={} dirty_check_us={} post_scan_us={} post_assets_us={}",
        metrics.initial_scan_us,
        metrics.initial_scan_assets,
        metrics.initial_scan_bytes,
        metrics.initial_generated_us,
        metrics.initial_dependencies_us,
        metrics.initial_globs_us,
        metrics.dirty_check_us,
        metrics.post_scan_us,
        metrics.post_assets_us,
    );
}

pub(crate) fn graph_file_size(path: &Path) -> u64 {
    fs::metadata(path)
        .map(|metadata| metadata.len())
        .unwrap_or(0)
}

pub(crate) fn print_graph_metrics(
    load_us: u128,
    save_us: u128,
    load_bytes: u64,
    save_bytes: u64,
    save_skipped: bool,
) {
    eprintln!(
        "Rust graph metrics: load_us={} save_us={} load_bytes={} save_bytes={} save_skipped={}",
        load_us, save_us, load_bytes, save_bytes, save_skipped
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_exact_metrics_modes() {
        for value in [
            None,
            Some(""),
            Some("0"),
            Some("SUMMARY"),
            Some("2"),
            Some("garbage"),
        ] {
            assert_eq!(parse_mode(value), MetricsMode::Off);
        }
        assert_eq!(parse_mode(Some("1")), MetricsMode::Full);
        assert_eq!(parse_mode(Some("summary")), MetricsMode::Summary);
    }

    #[test]
    fn summary_omits_only_hypothetical_json_bytes() {
        let mut metrics = PoolMetrics::default();
        metrics.client.build_result_bytes = 17;
        metrics.client.build_result_json_bytes = 31;
        let full = format_pool_metrics(metrics, true);
        assert!(
            full.contains(" build_result_bytes=17 build_result_json_bytes=31 batch_pre_encoded=")
        );
        assert_eq!(
            format_pool_metrics(metrics, false),
            full.replace(" build_result_json_bytes=31", "")
        );
    }
}
