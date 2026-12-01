import 'package:build/build.dart';
import 'package:build_runner_accelerator/src/worker.dart';
import 'package:glob/glob.dart';

class _ResolvingBuilder implements Builder {
  _ResolvingBuilder(BuilderOptions _);

  @override
  final buildExtensions = const {
    '.dart': ['.resolved'],
  };

  @override
  Future<void> build(BuildStep buildStep) async {
    await buildStep.resolver.libraryFor(buildStep.inputId);
    await buildStep.writeAsString(
      buildStep.inputId.changeExtension('.resolved'),
      'ok',
    );
  }
}

class _NoopBuilder implements Builder {
  _NoopBuilder(BuilderOptions _);

  @override
  final buildExtensions = const {
    '.dart': ['.noop'],
  };

  @override
  Future<void> build(BuildStep buildStep) async {
    await buildStep.writeAsString(
      buildStep.inputId.changeExtension('.noop'),
      'noop',
    );
  }
}

class _InferredTypeBuilder implements Builder {
  _InferredTypeBuilder(BuilderOptions _);

  @override
  final buildExtensions = const {
    '.dart': ['.types'],
  };

  @override
  Future<void> build(BuildStep buildStep) async {
    final library = await buildStep.resolver.libraryFor(buildStep.inputId);
    final entries = [
      for (final variable in library.topLevelVariables)
        '${variable.name}:${variable.type.getDisplayString()}',
    ]..sort();
    await buildStep.writeAsString(
      buildStep.inputId.changeExtension('.types'),
      entries.join('\n'),
    );
  }
}

class _SdkLibrariesBuilder implements Builder {
  _SdkLibrariesBuilder(BuilderOptions _);

  @override
  final buildExtensions = const {
    '.dart': ['.sdk'],
  };

  @override
  Future<void> build(BuildStep buildStep) async {
    final library = await buildStep.resolver.libraryFor(buildStep.inputId);
    final sdkLibraries = await buildStep.resolver.libraries
        .where((lib) => lib.isInSdk)
        .toList();
    final core = sdkLibraries.singleWhere((lib) => lib.isDartCore);
    final intType = core.getClass('int')!.thisType;
    final stringType = core.getClass('String')!.thisType;
    final variable = library.topLevelVariables.single;
    final isInt = library.typeSystem.isSubtypeOf(variable.type, intType);
    final isString = library.typeSystem.isSubtypeOf(variable.type, stringType);
    final sameSession = identical(core.session, library.session);
    await buildStep.writeAsString(
      buildStep.inputId.changeExtension('.sdk'),
      'sdk=${sdkLibraries.length},'
      'type=${variable.type.getDisplayString()},'
      'isInt=$isInt,'
      'isString=$isString,'
      'sameSession=$sameSession',
    );
  }
}

class _CanReadBuilder implements Builder {
  _CanReadBuilder(BuilderOptions _);

  @override
  final buildExtensions = const {
    '.dart': ['.readable'],
  };

  @override
  Future<void> build(BuildStep buildStep) async {
    final readable = await buildStep.canRead(
      buildStep.inputId.changeExtension('.txt'),
    );
    await buildStep.writeAsString(
      buildStep.inputId.changeExtension('.readable'),
      '$readable',
    );
  }
}

class _GlobBuilder implements Builder {
  _GlobBuilder(BuilderOptions _);

  @override
  final buildExtensions = const {
    '.dart': ['.glob'],
  };

  @override
  Future<void> build(BuildStep buildStep) async {
    final matches = await buildStep.findAssets(Glob('lib/*.dart')).toList();
    await buildStep.writeAsString(
      buildStep.inputId.changeExtension('.glob'),
      '${matches.length}',
    );
  }
}

class _PrimaryReader implements PostProcessBuilder {
  @override
  final inputExtensions = const ['.dart'];

  @override
  Future<void> build(PostProcessBuildStep step) async {
    await step.writeAsString(
      step.inputId.changeExtension('.copy'),
      await step.readInputAsString(),
    );
  }
}

Future<void> main() => runWorker(
  postProcessCatalog: {'reset_directives_test:copy': (_) => _PrimaryReader()},
  catalog: {
    'reset_directives_test:resolve': _ResolvingBuilder.new,
    'reset_directives_test:noop': _NoopBuilder.new,
    'reset_directives_test:inferred_type': _InferredTypeBuilder.new,
    'reset_directives_test:sdk_libraries': _SdkLibrariesBuilder.new,
    'reset_directives_test:can_read': _CanReadBuilder.new,
    'reset_directives_test:glob': _GlobBuilder.new,
  },
);
