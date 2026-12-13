import 'dart:convert';
import 'dart:io';

import 'package:build/build.dart';
import 'package:build_runner/src/build/asset_content.dart' show AssetContent;
import 'package:build_runner/src/build/build_step_impl.dart' show BuildStepImpl;
import 'package:build_runner/src/build/input_tracker.dart' show InputTracker;
import 'package:build_runner/src/build_plan/placeholders.dart'
    show Placeholders;
import 'package:build_runner/src/logging/build_log.dart' show buildLog;
import 'package:build_runner/src/logging/build_log_logger.dart'
    show BuildLogLogger;
import 'package:crypto/crypto.dart' show Digest;

import 'protocol.dart';
import 'remote_build_step.dart';
import 'resolver_host.dart' show ResolverInitializationProfile;
import 'resolver_metrics.dart';
import 'resolver_reads.dart';
import 'sync_shadow.dart';
import 'trigger_evaluator.dart';
import 'worker_runtime.dart';

class WorkerActionRunner {
  WorkerActionRunner({
    required this.reader,
    required this.writer,
    required this.runtime,
    required this.builderCatalog,
    required this.postProcessCatalog,
  });

  final FrameReader reader;
  final FrameWriter writer;
  final WorkerRuntime runtime;
  final Map<String, BuilderFactory> builderCatalog;
  final Map<String, PostProcessBuilderFactory> postProcessCatalog;

  Future<void> handleBuild(WorkerBuildRequest request) async {
    try {
      final result = await _runSingleBuild(request);
      // Drain before publishing the result: once Rust has it, the worker
      // may be retired and killed before any later code runs. The finally
      // drain covers failures; it is a no-op when nothing changed since.
      await emitWorkerSummaryMetrics();
      await writer.sendBuildResult(result);
    } finally {
      await emitWorkerSummaryMetrics();
    }
  }

  Future<void> handleNestedBuild(WorkerBuildRequest request) async {
    try {
      await writer.sendBuildResult(await _runSingleBuild(request));
    } catch (error, stack) {
      await writer.sendBuildResult(<String, dynamic>{
        'v': 1,
        'type': 'build_result',
        'id': request.id,
        'status': 'error',
        'outputs': <dynamic>[],
        'deleted': <String>[],
        'reads': <String>[],
        'stock_inputs': <String>[],
        'stock_globs': <String, List<String>>{},
        'resolver_reads': <String>[],
        'resolver_content_reads': <String>[],
        'resolver_entrypoints': <String>[],
        'resolver_used': false,
        'dep_graph': <String, List<String>>{},
        'api_fingerprints': <String, String?>{},
        'glob_reads': <dynamic>[],
        'diagnostics': <dynamic>[],
        'error': '$error',
        'stack': '$stack',
      });
    }
  }

  // Single demand calls need the same transitive resolver evidence as batches.
  // Keep graph emission outside _runBuild so batch results retain their shared
  // graph and nested single results can each deliver the edges they discovered.
  Future<JsonMap> _runSingleBuild(WorkerBuildRequest request) async {
    final result = await _runBuild(request);
    result['dep_graph'] = runtime.encodeDepGraphDelta(
      (result['resolver_entrypoints'] as List<String>)
          .map(AssetId.parse)
          .toSet(),
    );
    result['api_fingerprints'] = runtime.encodeApiFingerprintsDelta();
    return result;
  }

  Future<void> _prefetchBatchInputs(
    WorkerBuildBatchMessage message,
    Set<AssetId> blockedAssets,
    SyncShadowAction? shadow,
  ) async {
    if (!runtime.buildStarted ||
        message.requests.length < 2 ||
        message.requests.first.isPostProcess) {
      return;
    }
    final candidates = <AssetId>[];
    final seen = <AssetId>{};
    for (final request in message.requests) {
      final AssetId id;
      try {
        id = AssetId.parse(request.input);
      } on Object {
        continue;
      }
      if (!seen.add(id) ||
          Placeholders.isPlaceholderPath(id.path) ||
          blockedAssets.contains(id) ||
          runtime.buildState.committedContentOf(id) != null ||
          runtime.readCache.containsKey(id) ||
          runtime.pathCache.containsKey(id) ||
          runtime.readableCache.contains(id)) {
        continue;
      }
      candidates.add(id);
    }
    // A single uncached input already resolves in one `can_read` RPC carrying
    // its filesystem path, and avoids any RPC when the action does not read it.
    if (candidates.length < 2) return;
    final first = message.requests.first;
    final prefetchRpc = RpcSession(
      reader,
      writer,
      buildId: first.id,
      phase: first.phase,
      postProcess: false,
    );
    runtime.io.beginAction(
      rpc: prefetchRpc,
      package: candidates.first.package,
      primaryInput: null,
      blockedAssets: blockedAssets,
    );
    try {
      await runtime.io.prefetchAssets(candidates, batchShadow: shadow);
    } finally {
      runtime.io.endAction();
    }
  }

  Future<void> handleBuildBatch(WorkerBuildBatchMessage message) async {
    try {
      await _handleBuildBatch(message);
    } finally {
      // See handleBuild: drain even when the batch fails.
      await emitWorkerSummaryMetrics();
    }
  }

  Future<void> _handleBuildBatch(WorkerBuildBatchMessage message) async {
    final results = <JsonMap>[];
    final blockedAssets = runtime.transport.resolveBatchBlockedAssets(
      message.blockedAssets,
    );
    final preferGlobCache = message.requests.length >= 2;
    runtime.batchResolverEntrypoints.clear();
    final actions = syncShadowEnabled ? <JsonMap>[] : null;
    final target = actions == null
        ? null
        : runtime.resetState.receivedBaseline.baselineId;
    final prefetch = actions == null ? null : SyncShadowAction();
    await _prefetchBatchInputs(message, blockedAssets, prefetch);
    for (final request in message.requests) {
      final shadow = actions == null
          ? null
          : (SyncShadowAction()..first = prefetch?.first);
      // Nested builds triggered by optional-output demand share the enclosing
      // action's tracker; their sync operations are attributed to the
      // enclosing action, which is conservative for batch-level replay.
      if (shadow != null) runtime.io.shadow = shadow;
      try {
        results.add(
          await _runBuild(
            request,
            inheritedBlockedAssets: blockedAssets,
            preferGlobCache: preferGlobCache,
          ),
        );
        actions?.add({
          'builder': request.builder,
          'instance': request.instanceKey,
          'phase': request.phase,
          'post_process': request.isPostProcess,
          'first_sync_op': shadow?.first,
          'resolver_used': results.last['resolver_used'],
        });
      } finally {
        if (shadow != null) runtime.io.shadow = null;
      }
    }
    final postProcessOnly =
        message.requests.isNotEmpty &&
        message.requests.every((request) => request.isPostProcess);
    final result = <String, dynamic>{
      'v': 1,
      'type': 'build_batch_result',
      'id': message.id,
      'results': results,
      'dep_graph': postProcessOnly
          ? <String, List<String>>{}
          : runtime.encodeDepGraphDelta(runtime.batchResolverEntrypoints),
      'api_fingerprints': postProcessOnly
          ? <String, Object?>{}
          : runtime.encodeApiFingerprintsDelta(),
    };
    if (actions != null) {
      emitSyncShadow({
        'event': 'batch',
        'batch': message.id,
        'received_target': target,
        'actions': actions,
      });
    }
    // Drain before publishing the result; see handleBuild.
    await emitWorkerSummaryMetrics();
    await writer.sendBuildResult(result);
  }

  Future<JsonMap> _runBuild(
    WorkerBuildRequest request, {
    Set<AssetId>? inheritedBlockedAssets,
    bool preferGlobCache = false,
  }) async {
    // API fingerprint learning follows this action's opt-in (ADR 0056):
    // dep walks during the action record fingerprints only for
    // builders the build opted in to the API cutoff. A lazy asset read
    // can suspend this action and run a producer action on the same
    // worker, so the caller's setting is restored afterwards.
    final previousLearning = runtime.resolver.model.fingerprintLearningEnabled;
    runtime.resolver.model.setFingerprintLearningEnabled(request.apiCutoff);
    // A nested action replaces the summary metrics' current builder; the
    // enclosing action's later walks must keep its own attribution.
    final previousBuilder = workerSummaryMetrics.currentBuilder;
    try {
      return await _runBuildAction(
        request,
        inheritedBlockedAssets: inheritedBlockedAssets,
        preferGlobCache: preferGlobCache,
      );
    } finally {
      runtime.resolver.model.setFingerprintLearningEnabled(previousLearning);
      workerSummaryMetrics.currentBuilder = previousBuilder;
    }
  }

  Future<JsonMap> _runBuildAction(
    WorkerBuildRequest request, {
    Set<AssetId>? inheritedBlockedAssets,
    bool preferGlobCache = false,
  }) async {
    final traceStart =
        request.traceparent == null || request.otelReportId == null
        ? null
        : DateTime.now().microsecondsSinceEpoch;
    final isPostProcess = request.isPostProcess;
    final profile = _BuildProfile(
      builder: request.builder,
      input: request.input,
      resolverProfile: runtime.resolverProfile,
      traceEnabled: traceStart != null,
    );
    var actionStarted = false;
    var resolverUsed = false;
    try {
      final input = AssetId.parse(request.input);
      final actionLog = buildLog.loggerForOther(
        request.builder,
        contextId: input,
      );
      final blockedAssets =
          inheritedBlockedAssets ??
          request.blockedAssets.map(AssetId.parse).toSet();
      final options = Map<String, dynamic>.from(request.options);
      if (isPostProcess && request.triggers.isNotEmpty) {
        throw StateError('triggers are unsupported for post-process builders');
      }
      if (isPostProcess) {
        runtime.readCache.remove(input);
        runtime.pathCache.remove(input);
        runtime.readableCache.remove(input);
      }
      final rpc = RpcSession(
        reader,
        writer,
        buildId: request.id,
        phase: request.phase,
        postProcess: isPostProcess,
        onControlMessage: handleNestedBuild,
      );
      runtime.io.beginAction(
        rpc: rpc,
        package: input.package,
        primaryInput: isPostProcess ? input : null,
        blockedAssets: blockedAssets,
        preferGlobCache: preferGlobCache,
      );
      actionStarted = true;
      resolverActionMetrics.beginAction();
      workerSummaryMetrics.beginAction(request.builder);
      final activitySnapshot = runtime.resolverProfile.enabled
          ? _activityDurations()
          : const <String, int>{};
      final drained = isPostProcess
          ? (reads: const <AssetId>{}, resolverReads: const <AssetId>{})
          : await runtime.drainPendingDepLoadsForPhase(request.phase);
      final triggerResult = await _evaluateTriggers(request, options, input);
      final triggered = triggerResult.triggered;
      var deleted = const <AssetId>{};
      BuildStepImpl? step;
      JsonMap? sharedPart;
      final runBuilderTimer = Stopwatch()..start();
      if (traceStart != null) {
        profile.runBuilderStartUs = profile.elapsedUs;
      }
      try {
        if (!triggered) {
          profile.status = 'not_triggered';
        } else if (isPostProcess) {
          deleted = await _executePostProcessAction(
            request,
            input,
            options,
            actionLog,
            profile,
          );
        } else {
          final result = await _executeNormalAction(
            request,
            input,
            options,
            actionLog,
            profile,
            traceEnabled: traceStart != null,
          );
          step = result.step;
          sharedPart = result.sharedPart;
          resolverUsed = result.resolverUsed;
        }
        if (actionLog.errors.isNotEmpty) {
          throw StateError(
            'Builder ${request.builder} logged errors: ${actionLog.errors.join('\n')}',
          );
        }
      } finally {
        profile.runBuilderUs = runBuilderTimer.elapsedMicroseconds;
      }

      if (triggered) {
        final resolverReadsTimer = Stopwatch()..start();
        await collectResolverReads(
          runtime.io,
          runtime.packageConfig,
          runtime.resolverDependencyCache,
          excludeReads: {...drained.reads, ...drained.resolverReads},
          // The staged map holds no declared outputs and this build's own
          // produced outputs are excluded here, so a digest only ever names
          // snapshot content (ADR 0054, Snapshot semantics).
          frontendDigestFor: (asset) =>
              runtime.producedOutputs.containsKey(asset)
              ? null
              : runtime.transport.assetDigests[asset.toString()],
        );
        profile.resolverReadsUs = resolverReadsTimer.elapsedMicroseconds;
      }

      return _assembleActionResult(
        request: request,
        input: input,
        triggered: triggered,
        step: step,
        sharedPart: sharedPart,
        deleted: deleted,
        resolverUsed: resolverUsed,
        triggerInputTracker: triggerResult.tracker,
        drainReads: drained.reads,
        drainResolverReads: drained.resolverReads,
        activitySnapshot: activitySnapshot,
        profile: profile,
      );
    } finally {
      if (actionStarted) runtime.io.endAction();
      profile.emit();
      if (traceStart != null) {
        await _emitOtelAction(request, profile, traceStart);
      }
    }
  }

  Future<({bool triggered, InputTracker? tracker})> _evaluateTriggers(
    WorkerBuildRequest request,
    Map<String, dynamic> options,
    AssetId input,
  ) async {
    if (request.isPostProcess || options['run_only_if_triggered'] != true) {
      return (triggered: true, tracker: null);
    }
    final tracker = InputTracker(
      runtime.io.filesystem,
      primaryInput: input,
      builderLabel: request.builder,
    );
    if (request.triggers.isNotEmpty) runtime.io.shadow?.record('trigger');
    final triggered = await evaluateBuildTriggers(
      triggers: request.triggers,
      primaryInput: input,
      phase: request.phase,
      filesystem: runtime.buildFilesystem,
      inputTracker: tracker,
    );
    return (triggered: triggered, tracker: tracker);
  }

  T _cachedBuilder<T>(
    Map<(String, String), T> cache,
    Map<String, T Function(BuilderOptions)> catalog,
    WorkerBuildRequest request,
    Map<String, dynamic> options,
    _BuildProfile profile,
    String kindLabel,
  ) {
    final key = (request.builder, request.instanceKey);
    final existing = cache[key];
    if (existing != null) return existing;
    final factory = catalog[request.builder];
    if (factory == null) {
      throw StateError('Unknown $kindLabel: ${request.builder}');
    }
    final timer = Stopwatch()..start();
    final created = factory(BuilderOptions(options, isRoot: request.isRoot));
    profile.factoryUs = timer.elapsedMicroseconds;
    return cache[key] = created;
  }

  Future<Set<AssetId>> _executePostProcessAction(
    WorkerBuildRequest request,
    AssetId input,
    Map<String, dynamic> options,
    BuildLogLogger actionLog,
    _BuildProfile profile,
  ) async {
    final postProcessBuilder = _cachedBuilder(
      runtime.postProcessBuilders,
      postProcessCatalog,
      request,
      options,
      profile,
      'post-process builder',
    );
    final deleted = <AssetId>{};
    final postProcessStep = RemotePostProcessBuildStep(
      inputId: input,
      io: runtime.io,
      deletePrimaryInput: deleted.add,
    );
    await BuildLogLogger.scopeLogAsync(() async {
      try {
        await postProcessBuilder.build(postProcessStep);
      } finally {
        await postProcessStep.complete();
      }
    }, actionLog);
    return deleted;
  }

  Future<({BuildStepImpl step, JsonMap? sharedPart, bool resolverUsed})>
  _executeNormalAction(
    WorkerBuildRequest request,
    AssetId input,
    Map<String, dynamic> options,
    BuildLogLogger actionLog,
    _BuildProfile profile, {
    required bool traceEnabled,
  }) async {
    final resolver = _ActionResolvers(
      runtime.resolver,
      runtime,
      profile,
      retainedOutputGuard: runtime.retainedOutputGuard,
      profileEnabled: runtime.resolverProfile.enabled || traceEnabled,
    );
    final builder = _cachedBuilder(
      runtime.builders,
      builderCatalog,
      request,
      options,
      profile,
      'builder',
    );
    final inputTracker = InputTracker(
      runtime.io.filesystem,
      primaryInput: input,
      builderLabel: request.builder,
    );
    if (request.partPhaseIndex != null && runtime.retainedOutputGuard) {
      throw UnsupportedError(_retainedApiUnsupported);
    }
    final expectedOutputs = [
      for (final output in request.allowedOutputs) AssetId.parse(output),
    ];
    final BuildStepImpl activeStep;
    if (request.partPhaseIndex == null) {
      final createStep = runtime.retainedOutputGuard
          ? _RetainedOutputBuildStep.new
          : BuildStepImpl.new;
      activeStep = createStep(
        inputId: input,
        expectedOutputs: expectedOutputs,
        inputTracker: inputTracker,
        buildFilesystem: runtime.buildFilesystem,
        phase: request.phase,
        resolvers: resolver,
        resourceManager: runtime.resourceManager,
      );
    } else {
      final create = runtime.sharedPartStepFactory;
      if (create == null) {
        throw StateError('Shared-part worker factory is missing');
      }
      activeStep = create(
        input,
        expectedOutputs,
        inputTracker,
        runtime.buildFilesystem,
        request.phase,
        request.partPhaseIndex!,
        resolver,
        runtime.resourceManager,
      );
    }
    JsonMap? sharedPart;
    await BuildLogLogger.scopeLogAsync(() async {
      var builderThrew = false;
      try {
        await builder.build(activeStep);
        if (request.partPhaseIndex != null) {
          final encode = runtime.sharedPartEncoder;
          if (encode == null) {
            throw StateError('Shared-part worker codec is missing');
          }
          sharedPart = await encode(activeStep, request.builder);
        }
      } catch (_) {
        builderThrew = true;
        rethrow;
      } finally {
        try {
          await activeStep.complete();
        } finally {
          // Latch the unsupported API even if a builder catches its exception
          // or fails later. Never publish the builder's catch-path output.
          if ((activeStep is _RetainedOutputBuildStep &&
                  activeStep.unsupportedDigestUsed) ||
              (resolver.retainedOutputGuard && resolver.wasUsed)) {
            throw UnsupportedError(_retainedApiUnsupported);
          }
          // Likewise, if a driver update failed and poisoned the resolver
          // during this action, refuse to publish outputs even if the builder
          // caught the exception and returned normally.
          if (!builderThrew &&
              (runtime.resetState.resolverPoisoned ||
                  runtime.resolver.isPoisoned)) {
            throw StateError('Resolver was poisoned by a failed driver update');
          }
        }
      }
    }, actionLog);
    return (
      step: activeStep,
      sharedPart: sharedPart,
      resolverUsed: resolver.wasUsed,
    );
  }

  JsonMap _assembleActionResult({
    required WorkerBuildRequest request,
    required AssetId input,
    required bool triggered,
    required BuildStepImpl? step,
    required JsonMap? sharedPart,
    required Set<AssetId> deleted,
    required bool resolverUsed,
    required InputTracker? triggerInputTracker,
    required Set<AssetId> drainReads,
    required Set<AssetId> drainResolverReads,
    required Map<String, int> activitySnapshot,
    required _BuildProfile profile,
  }) {
    final resultAssemblyTimer = Stopwatch()..start();
    final isPostProcess = request.isPostProcess;
    final outputs = <Map<String, dynamic>>[
      if (isPostProcess)
        for (final entry in runtime.io.outputs.entries)
          <String, dynamic>{'asset': entry.key.toString(), 'bytes': entry.value}
      else if (step != null)
        for (final entry in step.outputs.entries)
          <String, dynamic>{
            'asset': entry.key.toString(),
            'bytes': entry.value.bytes,
          },
    ];
    if (isPostProcess) {
      for (final entry in runtime.io.outputs.entries) {
        runtime.producedOutputs[entry.key] = AssetContent.bytes(entry.value);
      }
    } else if (step != null) {
      runtime.producedOutputs.addAll(step.outputs);
    }
    final observedReads = drainReads.isEmpty
        ? runtime.io.observedReads
        : runtime.io.observedReads.difference(drainReads);
    final resolverObservedReads = drainResolverReads.isEmpty
        ? runtime.io.resolverObservedReads
        : runtime.io.resolverObservedReads.difference(drainResolverReads);
    // The step's InputTracker also records the resolver's internal
    // readability probes: libraryFor preloads its target through the
    // step, which tracks it as an input even though the builder
    // never read it. Assets the IO attributed to the resolver
    // channel alone (and did not also surface as direct reads or
    // glob results) are resolver observations, so they come out of
    // the direct set again; an asset read both ways stays direct.
    final resolverOnlyReads = resolverObservedReads
        .difference(observedReads)
        .difference(runtime.io.observedGlobResults);
    final readsSet = <String>{
      input.toString(),
      if (triggerInputTracker != null)
        ...triggerInputTracker.inputs.map((id) => id.toString()),
      if (step != null) ...step.inputTracker.inputs.map((id) => id.toString()),
      ...observedReads.map((id) => id.toString()),
      ...runtime.io.observedGlobResults.map((id) => id.toString()),
    }..removeAll(resolverOnlyReads.map((id) => id.toString()));
    final reads = readsSet.toList()..sort();
    final resolverReads = <String>{
      if (triggered && step != null)
        ...step.inputTracker.resolverEntrypoints.map((id) => id.toString()),
      // Resolver invalidation keeps the full union: direct reads,
      // plus the loads recorded separately as resolver machinery
      // reads (ADR 0056). Only `reads` above is direct-only.
      if (triggered) ...observedReads.map((id) => id.toString()),
      if (triggered) ...resolverObservedReads.map((id) => id.toString()),
    }.toList()..sort();
    final resolverEntrypoints = <AssetId>{
      if (triggered && step != null) ...step.inputTracker.resolverEntrypoints,
    };
    runtime.batchResolverEntrypoints.addAll(resolverEntrypoints);
    final globReads = runtime.io.observedGlobs.toList()
      ..sort((left, right) {
        final packageOrder = left.package.compareTo(right.package);
        return packageOrder != 0
            ? packageOrder
            : left.pattern.compareTo(right.pattern);
      });
    if (runtime.resolverProfile.enabled) {
      final after = _activityDurations();
      for (final entry in after.entries) {
        final delta = entry.value - (activitySnapshot[entry.key] ?? 0);
        if (delta != 0) profile.activityUs[entry.key] = delta;
      }
    }
    profile.resultAssemblyUs = resultAssemblyTimer.elapsedMicroseconds;
    profile.outputCount = outputs.length;
    profile.readCount = reads.length;
    profile.resolverReadCount = resolverReads.length;
    profile.globCount = globReads.length;
    profile.status = triggered ? 'success' : 'not_triggered';
    return <String, dynamic>{
      'v': 1,
      'type': 'build_result',
      'id': request.id,
      'status': profile.status,
      // Exclude batch preparation and IPC from scheduler cost learning.
      'execution_us': profile.elapsedUs,
      'outputs': outputs,
      if (sharedPart != null) 'shared_part': sharedPart,
      'deleted': <String>[for (final asset in deleted) asset.toString()]
        ..sort(),
      'reads': reads,
      // Preserve stock InputTracker iteration order for filtered reuse. The
      // broader reads above also include analyzer/prefetch bookkeeping.
      'stock_inputs': <String>[
        if (triggerInputTracker != null)
          ...triggerInputTracker.inputs.map((id) => id.toString()),
        if (step != null)
          ...step.inputTracker.inputs.map((id) => id.toString()),
      ],
      'stock_globs': <String, List<String>>{
        for (final entry in runtime.io.observedGlobMembers.entries)
          '${entry.key.package}|${entry.key.pattern}': [
            for (final asset in entry.value) asset.toString(),
          ],
      },
      'resolver_reads': resolverReads,
      'resolver_content_reads': <String>[
        if (step != null)
          for (final id in runtime.resolver.contentReadsFor(step))
            id.toString(),
      ]..sort(),
      'resolver_entrypoints': <String>[
        for (final id in resolverEntrypoints) id.toString(),
      ],
      'resolver_used': resolverUsed,
      'glob_reads': <Map<String, String>>[
        if (step != null)
          for (final glob in step.inputTracker.globsEvaluated)
            <String, String>{'package': glob.package, 'pattern': glob.glob}
        else
          for (final glob in globReads)
            <String, String>{'package': glob.package, 'pattern': glob.pattern},
      ],
      'diagnostics': <dynamic>[],
    };
  }

  Future<void> _emitOtelAction(
    WorkerBuildRequest request,
    _BuildProfile profile,
    int traceStart,
  ) {
    // A fixed-size report, with no asset IDs, options or source text. The
    // native SDK exports this as a child of the propagated batch context.
    return writer.send(<String, dynamic>{
      'v': 1,
      'type': 'otel_action',
      'traceparent': request.traceparent,
      'otel_report_id': request.otelReportId,
      'start_us': traceStart,
      'duration_us': profile.elapsedUs,
      'success':
          profile.status == 'success' || profile.status == 'not_triggered',
      'run_builder_us': profile.runBuilderUs,
      'run_builder_start_us': profile.runBuilderStartUs,
      'resolver_spans': profile.resolverSpans,
      'resolver_get_us': profile.resolverGetUs,
      'resolver_get_calls': profile.resolverGetCalls,
      'outputs': profile.outputCount,
      'reads': profile.readCount,
      'resolver_reads': profile.resolverReadCount,
    });
  }
}

class _BuildProfile {
  _BuildProfile({
    required this.builder,
    required this.input,
    required this.resolverProfile,
    this.traceEnabled = false,
  }) : _total = Stopwatch()..start();

  final bool traceEnabled;
  final String builder;
  final String input;
  final Stopwatch _total;
  String status = 'error';
  int factoryUs = 0;
  int resolverGetUs = 0;
  int resolverGetCalls = 0;
  int resolverFirstGetUs = 0;
  int runBuilderUs = 0;
  int? runBuilderStartUs;
  List<Map<String, int>>? resolverSpans;
  int resolverReadsUs = 0;
  int resultAssemblyUs = 0;
  int outputCount = 0;
  int readCount = 0;
  int resolverReadCount = 0;
  int globCount = 0;
  final Map<String, int> activityUs = <String, int>{};
  final ResolverInitializationProfile resolverProfile;

  int get elapsedUs => _total.elapsedMicroseconds;

  void recordResolverGet(int elapsedUs, {required bool first}) {
    if (traceEnabled) {
      final spans = resolverSpans ??= <Map<String, int>>[];
      if (spans.length < 16) {
        spans.add({
          'offset_us': _total.elapsedMicroseconds - elapsedUs,
          'duration_us': elapsedUs,
        });
      }
    }
    resolverGetUs += elapsedUs;
    resolverGetCalls++;
    if (first) resolverFirstGetUs += elapsedUs;
  }

  void emit() {
    if (!resolverProfile.enabled) return;
    stderr.writeln(
      'Dart metrics: ${jsonEncode(<String, dynamic>{'builder': builder, 'input': input, 'status': status, 'total_us': _total.elapsedMicroseconds, 'factory_us': factoryUs, 'resolver_get_us': resolverGetUs, 'resolver_get_calls': resolverGetCalls, 'resolver_first_get_us': resolverFirstGetUs, 'package_config_load_us': resolverProfile.packageConfigLoadUs, 'resolver_constructor_us': resolverProfile.resolverConstructorUs, 'resolver_sdk_summary_us': resolverProfile.sdkSummaryUs, 'resolver_sdk_summary_lock_wait_us': resolverProfile.sdkSummaryLockWaitUs, 'resolver_sdk_summary_after_lock_us': resolverProfile.sdkSummaryAfterLockUs, 'resolver_sdk_summary_read_us': resolverProfile.sdkSummaryReadUs, 'driver_create_us': resolverProfile.driverCreateUs, 'build_resolver_ctor_us': resolverProfile.buildResolverCtorUs, 'resolver_post_sdk_summary_us': resolverProfile.resolverPostSdkSummaryUs, 'run_builder_us': runBuilderUs, 'resolver_reads_us': resolverReadsUs, 'result_assembly_us': resultAssemblyUs, 'outputs': outputCount, 'reads': readCount, 'resolver_reads': resolverReadCount, 'glob_reads': globCount})}',
    );
    stderr.writeln(
      'Dart action metrics: ${jsonEncode(<String, dynamic>{'builder': builder, 'input': input, 'status': status, ...resolverActionMetrics.toJson(), 'driver_creations': resolverProfile.driverCreations, 'resolver_replacements': resolverProfile.resolverReplacements, 'activity_us': activityUs})}',
    );
  }
}

/// Snapshot of build_runner `TimedActivity` buckets in microseconds.
Map<String, int> _activityDurations() => <String, int>{
  for (final entry in buildLog.activities.durations(phaseName: null).entries)
    entry.key.name: entry.value.inMicroseconds,
};

const _retainedApiUnsupported =
    'digest/resolver APIs with retained modified outputs are unsupported; run dart run build_runner directly if needed';

class _RetainedOutputBuildStep extends BuildStepImpl {
  _RetainedOutputBuildStep({
    required super.inputId,
    required super.expectedOutputs,
    required super.inputTracker,
    required super.buildFilesystem,
    required super.phase,
    required super.resolvers,
    required super.resourceManager,
    super.reportUnusedAssets,
  });

  bool unsupportedDigestUsed = false;

  @override
  Future<Digest> digest(AssetId id, {bool track = true}) async {
    unsupportedDigestUsed = true;
    throw UnsupportedError(_retainedApiUnsupported);
  }
}

class _ActionResolvers extends Resolvers {
  _ActionResolvers(
    this._delegate,
    this._runtime,
    this._profile, {
    required this.retainedOutputGuard,
    required this.profileEnabled,
  });

  final Resolvers _delegate;
  final WorkerRuntime _runtime;
  final _BuildProfile _profile;
  final bool retainedOutputGuard;
  final bool profileEnabled;
  bool wasUsed = false;

  @override
  Future<ReleasableResolver> get(BuildStep buildStep) {
    wasUsed = true;
    if (retainedOutputGuard) {
      throw UnsupportedError(_retainedApiUnsupported);
    }
    if (!profileEnabled) return _delegate.get(buildStep);
    return _profiledGet(buildStep);
  }

  Future<ReleasableResolver> _profiledGet(BuildStep buildStep) async {
    final first = !_runtime.resolverInitialized;
    final timer = Stopwatch()..start();
    try {
      final resolver = await _delegate.get(buildStep);
      if (first) {
        _runtime.resolverInitialized = true;
        _runtime.resolverProfile.recordFirstGet(
          timer.elapsedMicroseconds,
          builder: _profile.builder,
          input: _profile.input,
        );
        _runtime.resolverProfile.emit();
      }
      _profile.recordResolverGet(timer.elapsedMicroseconds, first: first);
      return resolver;
    } catch (_) {
      _profile.recordResolverGet(timer.elapsedMicroseconds, first: false);
      rethrow;
    }
  }

  @override
  void reset() => _delegate.reset();
}
