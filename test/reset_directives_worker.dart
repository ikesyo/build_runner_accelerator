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

Future<void> main() => runWorker(
  catalog: {'reset_directives_test:resolve': _ResolvingBuilder.new},
);
