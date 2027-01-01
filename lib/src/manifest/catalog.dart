import 'package:build_config/build_config.dart';
import 'model.dart';
import 'ordering.dart';
import 'patterns.dart';
import 'package_graph.dart';
import 'selection.dart';
import 'emitter.dart';
import 'settings.dart';

typedef LoadedManifestCatalog = ({
  String root,
  bool buildWorkspace,
  PackageGraph graph,
  Map<String, BuildConfig> configs,
  ResolvedCatalog resolved,
  Map<String, SelectedBuilder> selected,
});

/// Shared input loading, catalog resolution, and builder selection pipeline
/// used by both the early worker catalog generator and full manifest generator.
Future<LoadedManifestCatalog> loadManifestCatalog(
  String packageRoot, {
  BuildSettings settings = const BuildSettings(),
  bool buildWorkspace = false,
  String? currentPackage,
  void Function(String stage)? onStage,
}) async {
  final paths = buildWorkspace || settings.workspace
      ? manifestBuildPaths(packageRoot, buildWorkspace: true)
      : null;
  final root = paths?.root ?? packageRoot;
  final effectiveWorkspace = paths?.buildWorkspace ?? false;
  final graph = await loadPackageGraph(
    root,
    buildWorkspace: effectiveWorkspace,
  );
  if (effectiveWorkspace) {
    validateWorkspaceCurrentPackage(graph, paths!.currentPackage, packageRoot);
  }
  final definitionConfigs = await loadBuildConfigs(graph);
  final configs = settings.config == null
      ? definitionConfigs
      : applyRootBuildConfigOverride(
          graph,
          definitionConfigs,
          settings.config!,
        );
  onStage?.call('load-inputs');
  final resolved = resolveBuilderCatalog(
    graph,
    configs,
    definitionConfigs: definitionConfigs,
  );
  final selected = selectApplications(
    rootPackageName: resolved.rootPackageName,
    rootConfig: resolved.rootConfig,
    orderedTargets: resolved.orderedTargets,
    definitions: resolved.definitions,
    workspaceOutputPackages: effectiveWorkspace
        ? graph.allPackages.values.where((package) => package.isRoot)
        : null,
    release: settings.release,
    // Root-relative `--define :builder` keys normalize against the invoking
    // package, which the frontend passes explicitly because packageRoot is
    // already the workspace root.
    overrides: settings.overrides(
      currentPackage ?? paths?.currentPackage ?? graph.root.name,
    ),
  );
  onStage?.call('select-builders');
  return (
    root: root,
    buildWorkspace: effectiveWorkspace,
    graph: graph,
    configs: configs,
    resolved: resolved,
    selected: selected,
  );
}

// This library deliberately does not import Analyzer or runtime mappings.
// The authoritative generator and the early helper share these exact rules.
Future<void> generateWorkerCatalog(
  String root,
  String workerEntrypoint, {
  BuildSettings settings = const BuildSettings(),
  bool buildWorkspace = false,
  String? currentPackage,
}) async {
  final loaded = await loadManifestCatalog(
    root,
    settings: settings,
    buildWorkspace: buildWorkspace,
    currentPackage: currentPackage,
  );
  if (loaded.selected.isNotEmpty) {
    await emitWorkerEntrypoint(
      workerEntrypoint,
      earlyCatalogEntries(loaded.selected),
      experiments: settings.experiments,
    );
  }
}

class ResolvedCatalog {
  const ResolvedCatalog({
    required this.rootPackageName,
    required this.rootConfig,
    required this.orderedTargets,
    required this.targetOrder,
    required this.definitions,
    required this.sharedPartOrdering,
  });

  final String rootPackageName;
  final BuildConfig rootConfig;
  final List<TargetInfo> orderedTargets;
  final TargetOrder<TargetInfo> targetOrder;
  final Map<String, DefinitionInfo> definitions;
  final bool sharedPartOrdering;
}

ResolvedCatalog resolveBuilderCatalog(
  PackageGraph packageGraph,
  Map<String, BuildConfig> configs, {
  Map<String, BuildConfig>? definitionConfigs,
}) {
  final rootConfig = configs[packageGraph.root.name];
  if (rootConfig == null) {
    throw StateError('Root package config was not loaded');
  }
  final targets = <TargetInfo>[];
  for (final package in packageGraph.allPackages.values) {
    if (package.name == r'$sdk') continue;
    final config = configs[package.name];
    if (config == null) {
      throw StateError('Package config is unavailable: ' + package.name);
    }
    for (final target in config.buildTargets.values) {
      targets.add(
        TargetInfo(
          package: package,
          target: target,
          sources: targetPatterns(target, package, config),
        ),
      );
    }
  }
  final targetOrder = orderTargets(
    targets,
    keyOf: (target) => target.target.key,
    dependenciesOf: (target) => target.target.dependencies,
  );
  final orderedTargets = targetOrder.targets;
  final rootTargetKey = packageGraph.root.name + ':' + packageGraph.root.name;
  final rootTarget = orderedTargets
      .where((target) => target.target.key == rootTargetKey)
      .firstOrNull;
  if (rootTarget == null) {
    throw StateError('Root target is unavailable: ' + rootTargetKey);
  }
  final definitions = <String, DefinitionInfo>{};
  for (final config in (definitionConfigs ?? configs).values) {
    for (final definition in config.builderDefinitions.values) {
      // Match build_runner's build-script rule: relative imports from
      // dependency packages cannot be imported by the root worker script.
      if (!definition.import.startsWith('package:') &&
          definition.package != packageGraph.root.name) {
        continue;
      }
      definitions[definition.key] = DefinitionInfo.normal(definition);
    }
    for (final definition in config.postProcessBuilderDefinitions.values) {
      // Post-process builders use the same package:builder key namespace as
      // normal builders, but are resolved through a different factory type.
      if (!definition.import.startsWith('package:') &&
          definition.package != packageGraph.root.name) {
        continue;
      }
      definitions[definition.key] = DefinitionInfo.postProcess(definition);
    }
  }
  return ResolvedCatalog(
    rootPackageName: packageGraph.root.name,
    rootConfig: rootConfig,
    orderedTargets: orderedTargets,
    targetOrder: targetOrder,
    definitions: definitions,
    sharedPartOrdering: runnerOrdersSharedParts(
      packageGraph.buildRunnerVersion,
    ),
  );
}

/// Includes every selected factory before runtime probing and conversion.
/// The full generator validates the resulting catalog before any build runs.
List<CatalogEntry> earlyCatalogEntries(
  Map<String, SelectedBuilder> selectedBuilders,
) {
  final seen = <String>{};
  final entries = <CatalogEntry>[];
  for (final selected in selectedBuilders.values) {
    final definition = selected.definition;
    if (definition.isPostProcess) {
      final postProcess = definition.postProcess!;
      if (seen.add(definition.key)) {
        entries.add(
          CatalogEntry(
            id: definition.key,
            importUri: postProcess.import,
            factory: postProcess.builderFactory,
            isPostProcess: true,
          ),
        );
      }
    } else {
      final normal = definition.normal!;
      for (var index = 0; index < normal.builderFactories.length; index++) {
        final id = manifestFactoryId(
          normal.key,
          index,
          normal.builderFactories.length,
        );
        if (seen.add(id)) {
          entries.add(
            CatalogEntry(
              id: id,
              importUri: normal.import,
              factory: normal.builderFactories[index],
              isPostProcess: false,
              addsToLibrary: definition.addsToLibrary,
            ),
          );
        }
      }
    }
  }
  return entries;
}

String manifestFactoryId(String definitionKey, int factoryIndex, int count) =>
    count == 1 ? definitionKey : '$definitionKey#factory$factoryIndex';
