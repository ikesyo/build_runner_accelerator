# Architecture Decision Records

These ADRs record durable compatibility, correctness, protocol, performance,
and distribution decisions. They are a release baseline, not a commit history.
Implementation details belong in source comments, the worker protocol, or
focused guides.

Add or replace an ADR when a compatibility or architectural boundary changes.
Benchmarks and mechanical refactors do not need one.

## Decisions

| ADR | Decision |
| --- | --- |
| [0001](0001-architecture-and-compatibility-boundary.md) | Rust frontend, Dart worker, and compatibility boundary |
| [0002](0002-incremental-state-and-transactional-commit.md) | Incremental state, dependency tracking, and transactional commits |
| [0003](0003-worker-ipc-and-lifecycle.md) | Worker IPC, binary capabilities, and lifecycle |
| [0004](0004-generic-manifest-and-target-semantics.md) | Generic manifest path and target semantics |
| [0005](0005-performance-and-validation-policy.md) | Performance policy, worker parallelism, and validation |
| [0006](0006-distribution-and-release-artifacts.md) | Public package, launcher, and native release artifacts |
| [0007](0007-sdk-and-dependency-compatibility-window.md) | Supported Dart SDK and dependency compatibility window |
| [0008](0008-runtime-expected-output-mappings.md) | Runtime expected-output mappings and conservative fallback |
| [0009](0009-shared-analyzer-byte-store.md) | Shared analyzer byte store across workers and builds |
| [0010](0010-path-based-asset-reads.md) | Path-based asset reads |
| [0011](0011-analysis-prewarm-in-aot-prewarm.md) | Analysis prewarm; command renamed to prewarm by ADR 0030 |
| [0012](0012-machine-wide-cache.md) | Machine-wide cache for worker AOT and analyzer byte store |
| [0013](0013-part-directive-prefilter.md) | part directive pre-filter |
| [0014](0014-manifest-probe-caching-and-compile-overlap.md) | Factory-probe caching and compile overlap |
| [0015](0015-manifest-generator-kernel-cache.md) | Compiled manifest generator cache and source fallback |
| [0016](0016-early-worker-catalog.md) | Builder selection before cold generator compilation |
| [0017](0017-manifest-window-analysis-prewarm.md) | Manifest-window analysis prewarm and SDK summary auto-prewarm |
| [0018](0018-cross-workspace-cold-start-sharing.md) | Cross-workspace kernel reuse and shared SDK summary lock |
| [0019](0019-directive-deps-parse-cache.md) | Content-keyed directive-deps cache |
| [0020](0020-batch-dep-read-resolve.md) | Batched dependency reads for the cycle walk |
| [0021](0021-packed-shared-cache-stores.md) | Packed shared stores and digest-keyed dep lookups |
| [0022](0022-packed-cache-write-and-migration-lifecycle.md) | Packed writes and legacy-entry cleanup |
| [0023](0023-manifest-trigger-parser-isolation.md) | Trigger parser isolation; worker loading/command superseded by 0079 |
| [0024](0024-cold-analysis-single-flight.md) | Single-flight cold analysis |
| [0025](0025-packed-cache-publication-without-fsync.md) | Packed cache publication policy |
| [0026](0026-byte-store-publication-index.md) | Byte-store publication index |
| [0027](0027-reset-overlay-blob-transport.md) | Overlay blob transport |
| [0028](0028-setup-time-prewarm-command.md) | Setup-time prewarm and single-flight AOT compiles |
| [0029](0029-cli-routing-and-fallback.md) | Historical CLI routing and fallback; superseded by 0036 |
| [0030](0030-compatibility-cleanup-and-disposable-state.md) | Compatibility cleanup and disposable state |
| [0031](0031-native-build-settings.md) | Native configuration and settings invalidation |
| [0032](0032-native-build-filter-demand-and-output-state.md) | Filter demand and output state; fallback superseded by 0036 |
| [0033](0033-filtered-demand-scheduler.md) | Parallel filtered demand coordination and lazy worker startup |
| [0034](0034-native-output-policies.md) | Output verification and retained digests; fallback superseded by 0036 |
| [0035](0035-package-source-identity.md) | Package source sets, nested asset identities and watch boundary |
| [0036](0036-native-only-execution.md) | Native-only execution and removal of stock fallback |
| [0037](0037-resident-watch-graph.md) | Resident committed graph ownership and disk recovery in native watch |
| [0038](0038-optional-post-process-demand.md) | Optional primary-input materialization and post-process actions without demand |
| [0039](0039-virtual-primary-inputs.md) | Virtual primary identities, suffix mappings, unreadable asset visibility, and graph invalidation |
| [0040](0040-interrupted-commit-recovery.md) | Undo journal and repeatable recovery of interrupted output publication |
| [0041](0041-public-1x-compatibility.md) | Public 1.x interfaces, guarantees and internal implementation boundary |
| [0042](0042-runner-resolver-compatibility.md) | Isolated runner resolver backport and single-release compatibility window |
| [0043](0043-shared-library-parts.md) | Native shared-library phases, source edits and incremental resolver consumers |
| [0044](0044-bounded-shared-cache-generations.md) | Bounded shared cache generations and leased reclamation |
| [0045](0045-pub-workspace-builds.md) | Pub workspace output scope, locks and state separation |
| [0046](0046-workspace-action-scheduler.md) | Adaptive input dispatch, workspace readiness, state reuse and global worker budget |
| [0047](0047-experimental-compile-isolation.md) | Opt-in compiler dependency isolation and cache separation |
| [0048](0048-build-telemetry.md) | Bounded opt-in OpenTelemetry build spans and worker timing bridge |
| [0049](0049-adaptive-lease-work-target.md) | Proportional leases with action-time straggler protection |
| [0050](0050-bounded-batch-result-transport.md) | Frame-safe oversized batch responses without shrinking execution leases |
| [0051](0051-blocked-assets-lease-reuse.md) | Per-worker reuse of batch visibility hints across adaptive leases |
| [0052](0052-batch-shared-fields.md) | Batch-level shared request fields for uniform leases |
| [0053](0053-asset-id-interning.md) | Session asset-id interning for batch and resolver-reset messages |
| [0054](0054-frontend-asset-digests.md) | Frontend asset digests for worker cache keying |
| [0055](0055-rust-workspace-discovery.md) | Workspace discovery in the frontend |
| [0056](0056-api-signature-early-cutoff.md) | API-signature early cutoff for resolver reads |
| [0057](0057-phase-visible-asset-listing-glob-cache.md) | Phase-visible package asset listing and worker-local glob cache |
| [0058](0058-lightweight-package-switch.md) | Lightweight package switches that retain connection transport state |
| [0059](0059-analyzer-driver-reuse-on-package-switch.md) | Analyzer driver reuse across healthy `set_package` switches, resets, and clean restarts |
| [0060](0060-per-worker-delta-resolver-reset.md) | Per-worker delta resolver resets on the workspace path |
| [0061](0061-two-stage-api-cutoff-for-generated-parts.md) | Builder-boundary API cutoff for generated parts |
| [0062](0062-workspace-package-switch-state.md) | Same-build workspace worker state preservation on package switches |
| [0063](0063-workspace-two-stage-api-cutoff.md) | Two-stage API cutoff in unfiltered native Pub workspace builds |
| [0064](0064-workspace-normal-phase-dag.md) | Experimental cross-phase DAG scheduling for workspace normal phases |
| [0065](0065-quint-model-based-testing.md) | Quint and model-based testing for stateful protocols, with mise-pinned tool versions |
| [0066](0066-closure-aware-analysis-single-flight.md) | Closure-aware single-flight cold analysis by default |
| [0067](0067-initial-snapshot-stamps.md) | File stamps for initial snapshot digest reuse |
| [0068](0068-packed-store-word-checksum.md) | Packed store 64-bit word checksum, direct value reads, and format namespace bump |
| [0069](0069-analyzer-driver-change-filtering-and-batching.md) | Analyzer driver change filtering, batched invalidation, and fail-closed poison recovery |
| [0070](0070-api-cutoff-structural-cost-gate.md) | Structural pre-gate for API-signature early cutoff |
| [0071](0071-trigger-preskip-prefilter.md) | Rust trigger pre-skip pre-filter |
| [0072](0072-workspace-kernel-first-and-helper-lock-boundary.md) | Workspace kernel-first startup and background helper lock boundary |
| [0073](0073-process-pool-expansion.md) | Demand-based streaming expansion for process workers |
| [0074](0074-watch-quiet-window.md) | Default wait for single Dart edits |
| [0075](0075-worker-aot-inlining.md) | Bound AOT worker inlining |
| [0076](0076-workspace-watch.md) | Watch a fixed Pub workspace across incremental builds |
| [0077](0077-output-and-macos-file-stamp-reuse.md) | File-stamp reuse for output checks, post-commit scans, and macOS APFS |
| [0078](0078-workspace-pool-expansion.md) | Demand-gated workspace pool expansion and Resolver participation cap |
| [0079](0079-manifest-trigger-input-transport.md) | Pass loaded trigger inputs to the isolated trigger worker |
| [0080](0080-shared-startup-lock-warm-pass.md) | Shared startup lock for warm worker parallelization |

The worker wire contract is in [protocol v1](../../protocol/v1.md). Release
artifacts and launcher behavior are in
[launcher-and-release.md](../launcher-and-release.md).
