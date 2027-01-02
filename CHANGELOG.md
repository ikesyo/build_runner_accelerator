# Changelog

## [v0.24.1](https://github.com/ikesyo/build_runner_accelerator/compare/v0.24.0...v0.24.1) - 2027-01-02

### Performance
- perf: rebalance CI lanes and split background prewarm by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/389
- perf: parallelize independent commit writes and deletions by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/393
- perf: reuse file stamps for output checks, post-commit scans, and macOS APFS by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/396
- perf: reuse healthy analysis driver on reset and clean restart by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/397
- perf(worker): remove phase-transition waste in drain, caches, and delta encoding by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/398
- perf: remove post-process baseline and blocked-hint thrashing by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/399
- perf(worker): demand-gated workspace pool expansion with resolver participation cap by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/400
- perf: reduce launcher and manifest-generation startup cost by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/402
- perf: eliminate duplicated planning and startup work by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/403
- perf: cut redundant API cutoff work in worker and frontend by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/404
- perf(rust): optimize IPC decode, Asset RPC, and reset overlay hot paths by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/405
- perf(gate): pass warm workers under a shared startup lock by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/406
### Other Changes
- refactor: unify initial and debounced watch event recording by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/391
- refactor: unify commit deletion path resolution by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/392
- refactor: share internal release downloader request/response codec by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/394

## [v0.24.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.23.0...v0.24.0) - 2026-12-25

### Features
- feat: support named configs and --define in workspace builds by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/366
- feat: support watch in Pub workspaces by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/378
### Bug Fixes
- fix(cutoff): backfill missing source fingerprints in workspace builds by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/365
- fix: isolate recovery fixtures across concurrent tests by @justin-jobvalley in https://github.com/ikesyo/build_runner_accelerator/pull/367
### Performance
- perf: avoid parsing declarations on cold dependency walks by @justin-jobvalley in https://github.com/ikesyo/build_runner_accelerator/pull/370
- perf: distinguish worker AOT compilation and cache installation in wall traces by @justin-jobvalley in https://github.com/ikesyo/build_runner_accelerator/pull/368
- perf: reuse known source digests for tracked dependencies at commit by @justin-jobvalley in https://github.com/ikesyo/build_runner_accelerator/pull/371
- perf: retain decoded dependency records within a worker by @justin-jobvalley in https://github.com/ikesyo/build_runner_accelerator/pull/374
- perf: seed directive cache keys from verified resolver snapshots by @justin-jobvalley in https://github.com/ikesyo/build_runner_accelerator/pull/375
- perf: compute relative probe source paths once per file by @justin-jobvalley in https://github.com/ikesyo/build_runner_accelerator/pull/376
- perf: bound worker AOT inlining to reduce compilation time by @justin-jobvalley in https://github.com/ikesyo/build_runner_accelerator/pull/373
- perf: shorten the default watch wait for a single Dart edit by @justin-jobvalley in https://github.com/ikesyo/build_runner_accelerator/pull/372
### Dependency Updates
- chore(deps): update rust crate libc to v0.2.192 by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/377
- chore(deps): update dart-lang/setup-dart action to v1.9.0 by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/385
- chore(deps): update songmu/tagpr action to v1.22.1 by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/384
- chore(deps): update rust to v1.100.1 by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/181
- chore(deps): update dependency ubuntu to v26 by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/386
- chore(deps): update dependency npm:@informalsystems/quint to v0.35.1 by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/387
- chore(deps): update node.js to v26 by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/306
### Other Changes
- refactor: share action preparation between schedulers by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/361
- refactor: share pool acquisition and setup by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/363
- refactor: share result validation predicates by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/364
- refactor: park workspace dispatch workers for reuse by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/369
- chore(ci): move GitHub Actions updates from Dependabot to Renovate by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/383

## [v0.23.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.22.0...v0.23.0) - 2026-12-17

### Features
- feat: notice when the API cutoff is blocked by generated assets by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/327
- feat: extend the API cutoff to assembled shared parts by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/328
- feat: break down missing cutoff evidence in metrics by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/334
- feat: include observation provenance in workspace DAG guard rejections by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/344
- feat: break down generated-asset cutoff exclusions by blocker by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/349
- feat: support build triggers in workspace builds by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/353
### Bug Fixes
- fix: pre-download the Quint Rust evaluator in CI by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/310
- fix: floor the default --jobs at two for soft memory readings by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/329
- fix: allow disabled build triggers in workspace builds by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/352
- fix: support build_runner 2.17.2 shared-part reads by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/360
### Performance
- perf(build): add a release-local profile for faster local rebuilds by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/311
- perf: memoize ancestor walks across seeds in dirty expansion by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/313
- perf: make OpenTelemetry an optional default feature by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/314
- perf: reuse the JIT worker kernel for manifest probes by @justin-jobvalley in https://github.com/ikesyo/build_runner_accelerator/pull/317
- perf: compute each dep load's content digest once and share it by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/326
- perf: cut package switch cost by caching views and memoizing the empty digest delta by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/330
- perf: memoize blocked-assets lists per visibility by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/331
- perf: cache parsed AssetIds for batch blocked-assets hints by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/332
- perf: walk sorted hidden list in baseline capture by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/333
- Wait for cold analysis only when the owner covers the closure by @justin-jobvalley in https://github.com/ikesyo/build_runner_accelerator/pull/324
- perf: query closure conditional assets and fold pub-cache external units in api cutoff by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/335
- perf: settle same-phase api cutoff obligations and adopt baseline edges by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/336
- perf: skip directive baseline check when graph entry is missing by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/337
- perf: limit planning candidate scan to the builder package by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/338
- perf: drop the in-memory byte-store cache layer by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/341
- perf: reuse recorded digests in the initial snapshot via file stamps by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/340
- perf: word checksum and direct reads for packed stores by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/342
- perf: rebalance CI lanes to target 5–6 minute PR checks by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/343
- perf: reuse SDK summary fingerprints across worker processes by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/345
- perf: skip baseline revalidation when journal candidates are hidden by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/346
- perf: batch driver change invalidation on phase reset by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/347
- perf: share dirty expansion walks across deferred obligations by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/348
- perf: gate API cutoff preflight on structural cost by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/350
- perf: support prewarm --workspace for Pub workspaces by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/351
- perf: pre-skip provably untriggered actions in Rust by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/354
- perf: start workspace builds on kernel while AOT compiles in background by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/355
- perf(worker): expand process workers adaptively based on measured demand by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/359
### Dependency Updates
- chore(deps): update rust crate serde_json to v1.0.157 by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/308
- chore(deps): update rust crate serde to v1.0.230 by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/320
- chore(deps): update node.js to v24.24.0 by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/325
### Documentation
- docs: note lockfile sync before timing dart run in benchmarks by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/339
### Other Changes
- refactor: split the Rust frontend into a Cargo workspace by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/315
- refactor: extract bra-model crate and move pure helpers into bra-core by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/318
- refactor: fold wall and telemetry into bra-telemetry behind an otel feature by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/319
- test: cover the force-jit early kernel fallback and refresh stale docs by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/321
- refactor: extract bra-worker crate from the worker module by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/322
- refactor: share part and trigger prefilter decisions across build paths by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/356

## [v0.22.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.21.0...v0.22.0) - 2026-12-06

### Features
- feat: settle API cutoff decisions for generated parts after their producers run by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/270
### Bug Fixes
- fix: give two process-spawning tests a 2-minute timeout by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/276
- fix(dart): key worker builder caches by (builder ID, instanceKey) by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/291
- fix: reset dep-load drain phase on a preserved package switch by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/296
### Performance
- perf(ci): add per-script lane timings and rebalance parallel lanes by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/271
- perf(ci): split monolithic correctness groups and rebalance lanes by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/273
- perf(ci): cache the built frontend binary to shorten job setup by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/274
- perf: widen CI parallel groups to six lanes and rebalance the longest jobs by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/275
- perf: aggregate Dart test suites into generated entry points in CI by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/277
- perf(ci): rebalance integration-core lanes and split the prewarm check by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/278
- perf(ci): run shared-part AOT on the linux-x64 native leg instead of macOS by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/279
- perf: reuse build-start sources in the commit snapshot by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/280
- perf: retain worker state across workspace package switches by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/283
- perf: extend two-stage API cutoff to workspace builds by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/284
- perf: schedule workspace normal phases as a DAG by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/285
- perf: add cache and cycle graph summaries to summary metrics mode by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/293
- perf: add wall trace spans for API cutoff preflight and boundary checks by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/295
- perf: skip the API cutoff stability proof when every candidate is provably blocked by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/297
- perf(cutoff): share one SCC reachability index across both stability proofs by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/309
### Dependency Updates
- chore(deps): update rust crate memchr to v2.8.4 by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/305
- chore(deps): update rust crate anyhow to v1.0.105 by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/302
### Other Changes
- refactor: introduce AssetRpcContext by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/281
- refactor: split Dart worker reset and manifest probe by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/282
- refactor: reduce codebase size across fixtures, internal IPC v1, and Rust core by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/286
- refactor(rust): unify DemandCtx, typed builder enums, and execution/pool helpers by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/287
- refactor(dart): Wave 4 Dart production simplification (-1,085 lines) by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/288
- refactor: consolidate verification scripts and Rust/Dart test harnesses (Wave 1c + 5) by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/289
- refactor(rust): split long frontend, planning, validation, and cutoff functions by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/292
- feat(scripts): add synthetic benchmark project generators by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/294
- test: slim down Rust unit tests by merging redundant cases by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/298
- ci: slim integration test scripts (phase 1) by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/299
- ci: slim integration test scripts (phase 2) by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/300
- test: Quint model-based testing for commit recovery by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/301
- test: merge the grouped correctness suites (integration test slimming phase 3) by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/307
- test: Quint model-based testing for API cutoff by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/304

## [v0.21.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.20.0...v0.21.0) - 2026-12-01

### Performance
- perf: share forward closures and borrow keys in cutoff assess and evaluate by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/235
- perf: avoid shifting buffered IPC frames by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/210
- perf: coalesce IPC frame writes and reuse Rust framing buffers by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/243
- perf: avoid copying owned asset reads and serialize asset responses directly by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/245
- perf: reduce asset_request RPC round trips with batch prefetch and can_read paths by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/247
- perf: cache phase-visible package assets for local glob evaluation by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/248
- perf: zero-allocation pure Dart BLAKE3 by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/249
- perf: parallelize scan_packages with scoped threads by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/250
- perf: encode blob-store records into single pre-sized buffers by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/251
- perf: enable thin LTO and strip symbols in release profile by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/252
- perf: use a hash map for the workspace asset read cache by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/253
- perf: skip resolver resets for post-process-only workspace leases by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/255
- perf: exclude never-existing deletions from workspace resolver resets by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/256
- perf: apply resolver resets lazily on first resolver use by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/257
- perf: switch packages on resident workers without resetting transport state by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/258
- perf: reuse the analyzer driver across package switches by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/259
- perf: send workspace resolver resets as per-worker deltas by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/260
- perf: serialize reset_resolver with typed wire structs by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/261
- perf: pre-encode the batch frame during the workspace reset ACK wait by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/262
- perf: process workspace reset deltas incrementally in the Dart worker by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/263
- perf: dispatch package-matched workspace workers first and measure phase-barrier idle time by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/264
- perf: make wall and OTel trace limits configurable and attribute lease and batch spans by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/265
- perf: add a lightweight summary mode for build metrics by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/266
- perf: defer deferred-reset directive baselines to apply time by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/268
- perf: add sync shadow instrumentation for deferred reset analysis by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/269
### Dependency Updates
- chore(deps): update rust crate blake3 to v1.8.8 by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/244
- chore(deps): update rust crate yaml-rust2 to v0.13.2 by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/219
- chore(deps): update rust crate blake3 to v1.8.9 by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/267
### Other Changes
- refactor: split worker_kernel and share glob/digest helpers by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/230
- refactor: split graph.rs into graph/ modules and add FingerprintTracker by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/232
- refactor: make graph recovery explicit and dissolve assets.rs by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/233
- refactor: split build/cutoff.rs into cutoff/ modules by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/234
- refactor: share reverse deps, encapsulate resolver changes, and unify pool startup by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/236
- refactor: decompose run_with_config_session and commit_inner by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/237
- refactor: extract worker wire encoding and unify batch RPC loops by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/238
- refactor: split worker/lazy into worker/demand and group filtered state by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/239
- refactor: deduplicate demand guard, decompose ensure_optional_output_body, share glob collection by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/240
- refactor: split protocol.dart into messages, framing, and rpc libraries by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/241
- refactor: move API fingerprint learning state to instance-owned ApiFingerprintLedger by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/242
- refactor: split worker.dart into runtime, reset, and action runner libraries by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/246
- refactor: deserialize asset requests into a typed AssetRequest by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/254

## [v0.20.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.19.5...v0.20.0) - 2026-11-24

### Features
- feat: API-signature early cutoff (ADR 0056) stage 1: fingerprint module by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/202
- feat: API-signature early cutoff (ADR 0056) stage 2: recording by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/204
- feat: API-signature early cutoff (ADR 0056) stage 3: opt-in plumbing by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/205
- feat: API-signature early cutoff (ADR 0056) stage 4: preflight and dirty classification by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/217
- feat: cutoff diagnostics counters in the metrics output by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/223
- feat: inherit producer stability for generated assets in the API cutoff by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/227
### Bug Fixes
- fix: preserve applied builder input filters and workspace compatibility by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/206
- fix: resolve Pub config from workspace members by @justin-jobvalley in https://github.com/ikesyo/build_runner_accelerator/pull/215
- fix: refresh watch roots after Pub resolution changes by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/216
### Performance
- perf: memoize API fingerprint learning in the dep walk by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/211
- perf: learn API fingerprints only for API-cutoff actions by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/212
- perf: key fingerprint learning by the frontend digest by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/213
- perf: start cold one-shot builds on a kernel worker by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/218
- perf: skip the API cutoff preflight when every candidate is proven blocked by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/225
- perf: rebalance CI lanes and defer the interior dependency-window case by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/228
### Documentation
- docs: move the ADR 0056 follow-up measurements to a benchmark note by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/226
### Other Changes
- test: differential validation harness for the API cutoff (ADR 0056 stage 5) by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/221
- test: fan-out benchmark and user docs for the API cutoff (ADR 0056 stage 6) by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/222
- test: generated-part fixture and correctness harness for the API cutoff by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/224

## [v0.19.5](https://github.com/ikesyo/build_runner_accelerator/compare/v0.19.4...v0.19.5) - 2026-11-16

### Performance
- perf: resolve worker caches by frontend asset digests by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/199
- perf: resolve workspace discovery in the frontend by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/201
### Dependency Updates
- Update dependency built_collection to v6 by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/184

## [v0.19.4](https://github.com/ikesyo/build_runner_accelerator/compare/v0.19.3...v0.19.4) - 2026-11-15

### Bug Fixes
- fix(ci): key the rust-toolchain lock entry by its pinned SHA by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/198
### Performance
- Verify blocked-assets reuse without rebuilding the candidate list by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/192
- Serialize build messages with typed wire structs by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/193
- Lift uniform batch fields into a batch-level shared object by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/194
- perf(ipc): intern asset ids in batch and resolver-reset messages by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/196
### Dependency Updates
- chore(deps): update rust crate libc to v0.2.191 by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/177
- chore(deps): update rust crate serde_json to v1.0.154 by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/180
- fix(deps): update opentelemetry to 0.33 by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/183
- Update Rust crate notify to v8.2.2 by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/178
### Other Changes
- chore: categorize generated release notes and label pull requests by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/197

## [v0.19.3](https://github.com/ikesyo/build_runner_accelerator/compare/v0.19.2...v0.19.3) - 2026-11-14

- Reuse blocked assets across adaptive worker leases by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/189

## [v0.19.2](https://github.com/ikesyo/build_runner_accelerator/compare/v0.19.1...v0.19.2) - 2026-11-14

- build(release): link Linux binaries against a glibc 2.35 floor by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/186
- fix: avoid tiny worker leases caused by batch overhead by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/188

## [v0.19.1](https://github.com/ikesyo/build_runner_accelerator/compare/v0.19.0...v0.19.1) - 2026-11-13

- perf(ci): share build caches and bound local verification by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/169
- perf(ci): batch correctness groups and reuse stock CLI setup by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/171
- fix(rust): readable final error line and no compiler output leak by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/172
- build(deps): bump Songmu/tagpr from 1.21.4 to 1.22.0 by @dependabot[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/174
- build(deps): bump opentelemetry_sdk from 0.31.0 to 0.32.1 in /rust in the cargo group across 1 directory by @dependabot[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/167
- chore: Configure Renovate by @renovate[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/176
- feat(rust): report elapsed time and written outputs in the result line by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/175
- perf(ci): reuse validated assets and share complete Pub caches by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/173
- perf(ci): prepare the integration Pub cache in parallel by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/182
- ci: complete PR verification coverage, guard group assignments, and classify light PRs by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/185

## [v0.19.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.18.0...v0.19.0) - 2026-11-08

- perf: reuse SIMD keyword search and skip empty resolver closures by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/163
- perf: accelerate state hashing and sorted snapshot comparisons by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/164
- feat: add bounded opt-in OpenTelemetry build spans by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/166
- perf: reuse planning and configuration identity work by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/168

## [v0.18.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.17.1...v0.18.0) - 2026-11-04

- ci: adopt GitHub Actions workflow lockfile by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/152
- build(deps): bump actions/download-artifact from 8.0.1 to 8.0.2 by @dependabot[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/154
- build(deps): bump Songmu/tagpr from 1.20.1 to 1.21.4 by @dependabot[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/155
- build(deps): bump dtolnay/rust-toolchain from d1031067263f94b142dd6c0ce24c5eb9d02d52a0 to 683b588c487a69d01f6c6ddf40f036ff682cc2c8 in /.github/actions/setup-worker by @dependabot[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/156
- build(deps): bump dtolnay/rust-toolchain from d1031067263f94b142dd6c0ce24c5eb9d02d52a0 to 683b588c487a69d01f6c6ddf40f036ff682cc2c8 by @dependabot[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/157
- build(deps): bump actions/upload-artifact from 7.0.1 to 7.0.2 by @dependabot[bot] in https://github.com/ikesyo/build_runner_accelerator/pull/158
- feat: add stock-style command help to the launcher by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/159
- Remove public aot-cache-key command before 1.0 by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/160
- perf: cache validated worker AOT digests on Linux by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/162
- perf: add opt-in compiler dependency isolation by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/161

## [v0.17.1](https://github.com/ikesyo/build_runner_accelerator/compare/v0.17.0...v0.17.1) - 2026-10-30

- Fix compatibility with Analyzer 14.7.0 by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/150
- Cut PR CI from 32 to 16 jobs and reduce repeated validation by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/150

## [v0.17.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.16.1...v0.17.0) - 2026-10-29

- Support build_runner 2.17.1 dependency resolutions by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/140
- Support native shared-library parts across incremental input changes by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/141
- fix: retry release cache locks only on contention by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/144
- perf: skip undo backups and repeat reads for unchanged outputs by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/145
- perf: reuse prepared workspaces for worker AOT setup by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/146
- Bound shared blob caches with leased generations by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/147
- Support native Pub workspace builds and JSON post-process cleanup by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/148
- feat: schedule ready workspace actions with adaptive input batches by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/149

## [v0.16.1](https://github.com/ikesyo/build_runner_accelerator/compare/v0.16.0...v0.16.1) - 2026-10-24

- ci: attest release artifacts and verify provenance before pub.dev by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/136
- Refresh 1.0 benchmarks with a mixed application workload by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/138
- docs: consolidate guides and separate user and contributor paths by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/139

## [v0.16.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.15.0...v0.16.0) - 2026-10-23

- fix: recover interrupted output commits with an undo journal by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/132
- test: verify SDK-floor builds and define 1.x compatibility by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/134
- Support build_runner 2.15.3+ with an isolated resolver backport by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/135

## [v0.15.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.14.1...v0.15.0) - 2026-10-23

- test: validate Drift not_shared cleanup compatibility by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/124
- feat: support virtual primaries and validate Conduit registry with override by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/126
- fix: validate dart2js chain and repair shared execution contracts by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/127
- fix: support published DDC demand chain with shared manifest and RPC semantics by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/128
- fix: support literal filename suffix mappings found in FVM by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/129
- test: consolidate redundant manifest and AOT coverage by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/130
- ci: verify reproducible release artifacts before publishing by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/131

## [v0.14.1](https://github.com/ikesyo/build_runner_accelerator/compare/v0.14.0...v0.14.1) - 2026-10-20

- fix: resolve option-dependent post-process inputs by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/121
- fix: preserve optional demand boundaries during post-process cleanup by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/122

## [v0.14.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.13.0...v0.14.0) - 2026-10-20

- Remove stock fallback and execution modes for 0.14.0 by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/114
- refactor: parse native build settings once by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/116
- fix: report factory probe failures and separate native preparation by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/117
- perf: reuse committed watch graph without cloning by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/118
- Stabilize cold factory probes and share Dart/Rust CLI contract cases by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/119
- fix: preserve locked dependencies in current baseline benchmark by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/120

## [v0.13.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.12.0...v0.13.0) - 2026-10-19

- fix: honor package source sets for nested dependencies by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/112
- feat: support native build_runner output policies by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/111

## [v0.12.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.11.0...v0.12.0) - 2026-10-16

- Restore analyzer 14.5 support with build_runner 2.16.2 by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/103
- Preserve CLI arguments and enforce frontend capability routing by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/105
- Remove obsolete 0.x compatibility paths and clarify disposable internal state by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/106
- Support stock build settings in the native frontend by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/107
- Implement native build-filter demand and stock output lifecycle by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/108
- Parallelize filtered demand with opt-in workers and lazy startup by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/109

## [v0.11.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.10.0...v0.11.0) - 2026-10-08

- feat: add setup-time prewarm with background AOT compilation by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/95
- chore: format Rust code and enforce lint checks in CI by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/97
- perf: avoid byte copies in Dart asset decoding and digesting by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/98
- perf: share immutable generated output buffers across transactions by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/99
- Deduplicate dirty output reads by resolved physical path by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/100
- Reduce Rust action planning retention with shared instances and specs by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/101

## [v0.10.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.9.0...v0.10.0) - 2026-10-07

- perf: avoid copying cached bytes during phased dependency reads by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/87
- Add frontend wall timeline diagnostics by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/89
- Investigate phase reset synchronization and retain targeted wall diagnostics by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/91
- Use immutable per-reset blobs for overlay transport by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/92
- fix: preserve analyzer compatibility with stock build_runner by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/94
- perf: reuse reset directives for identical pre-build content by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/93

## [v0.9.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.8.0...v0.9.0) - 2026-10-04

- perf: reduce resolver startup with cached directives, batched reads, and packed stores by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/73
- fix: stop duplicate packed cache growth and remove migrated legacy shards by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/76
- perf: reduce cold AOT startup by isolating trigger parsing by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/77
- perf: avoid SDK summary copy during resolver initialization by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/79
- ci: run Dart format only with the development SDK by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/81
- perf: reduce cache write overhead and make single-flight opt-in by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/80
- perf: avoid scanning unused byte-store payloads by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/82
- perf: reduce measured cold Builder asset lookup costs by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/83
- perf: reuse conditional directives and avoid declaration parsing by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/84
- perf: reuse collector SHA-256 on immutable read snapshots by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/85

## [v0.8.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.7.0...v0.8.0) - 2026-10-02

- Run full verification coverage in PR CI by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/66
- refactor(rust): split builder manifest responsibilities by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/46
- refactor(rust): split worker responsibilities by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/68
- refactor(rust): split build transaction stages by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/69
- fix(rust): preserve regenerated outputs and reconsider skipped consumers by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/70
- perf: accelerate cold manifest generation by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/71
- perf: share manifest kernels and serialize SDK summary startup by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/72

## [v0.7.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.6.0...v0.7.0) - 2026-09-29

- ci: split long PR groups and jobs to recover ~5m wall clock by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/60
- perf: reuse pristine Freezed correctness workspaces by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/63
- Reuse correctness suite baselines to reduce local verification time by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/64
- perf: follow up on v0.6.0 cold-path performance by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/61
- Reuse baselines across full correctness verification by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/65

## [v0.6.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.5.0...v0.6.0) - 2026-09-27

- perf: add v0.5.0 follow-up optimizations by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/58

## [v0.5.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.4.1...v0.5.0) - 2026-09-27

- perf: skip hidden paths in package scans by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/49
- perf: avoid duplicate Analyzer resolution across actions by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/51
- perf: share cached package asset index for tracked globs by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/52
- perf: cache conditional resolver dependencies by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/53
- perf: incrementally reset resolver state across phases by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/55
- perf: make worker AOT defaults command-aware by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/54
- perf: share analyzer byte store across workers by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/56
- perf: prime analyzer caches across builds by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/57

## [v0.4.1](https://github.com/ikesyo/build_runner_accelerator/compare/v0.4.0...v0.4.1) - 2026-09-22

- ci: show benchmark results in job summaries by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/44
- ci: capture benchmark runner fingerprints by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/45
- Reduce batch visibility memory overhead by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/47
- Investigate native action-count expansion by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/48

## [v0.4.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.3.0...v0.4.0) - 2026-09-21

- feat: support empty input extension mappings by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/32
- chore: keep fixture lockfiles synchronized with releases by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/34
- refactor(dart): split manifest model, ordering, and mapping by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/35
- fix: preserve post-process build_to source by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/36
- refactor(dart): stage manifest generation pipeline by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/37
- refactor(dart): separate worker message decoding by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/38
- refactor(dart): separate launcher and release downloader responsibilities by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/39
- test: fix empty input mapping rename fixture by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/41
- test(dart): cover manifest selection and probe boundaries by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/40

## [v0.3.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.2.0...v0.3.0) - 2026-09-18

- feat: support drift_dev analyzer builder by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/29
- feat: support drift_dev modular builder by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/31

## [v0.2.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.1.0...v0.2.0) - 2026-09-17

- feat: support demand-driven optional builders by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/17
- feat: align runtime output planning with build_runner by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/19
- ci: set up Rust for tagpr workflow by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/20
- fix: update Cargo.lock during tagpr releases by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/21
- feat: support build_runner trigger semantics by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/22
- ci: parallelize and deduplicate verification jobs by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/23
- ci: unify Dart worker setup and lifecycle by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/24
- refactor: use root package as Dart worker source by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/25
- refactor: remove standalone dart worker package by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/26
- Bound and shard full verification by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/27
- chore: sync README installation version from pubspec by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/28

## [v0.1.0](https://github.com/ikesyo/build_runner_accelerator/compare/v0.1.0-dev.1...v0.1.0) - 2026-09-14

- chore: automate releases with tagpr by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/7
- ci: automate pub.dev publishing with OIDC by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/9
- fix: support empty outputs from normal builders by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/10
- fix: align current Freezed and Riverpod compatibility fixtures by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/11
- Normalize the full compatibility verification suite by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/12
- ci: split compatibility verification and add core check by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/13
- benchmark: remeasure current build_runner baseline by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/14
- Expand build_runner compatibility coverage by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/15
- fix: align required inputs and artifact visibility by @ikesyo in https://github.com/ikesyo/build_runner_accelerator/pull/16

## 0.1.0-dev.1

Initial public preview.

### Added

- Rust frontend and Dart launcher.
- Workspace manifest generation.
- Signed release artifact verification.
- Native binaries for the initial five-target matrix.
- Reproducible correctness and benchmark tooling.

### Changed

- Use the AOT worker path by default.
- Reduce launcher startup overhead.
- Consolidate compatibility bounds and documentation.
