import 'package:build/build.dart';
import 'package:build_runner_accelerator/src/worker.dart';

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

Future<void> main() => runWorker(
  catalog: {
    'reset_directives_test:resolve': _ResolvingBuilder.new,
    'reset_directives_test:noop': _NoopBuilder.new,
    'reset_directives_test:inferred_type': _InferredTypeBuilder.new,
    'reset_directives_test:sdk_libraries': _SdkLibrariesBuilder.new,
  },
);
