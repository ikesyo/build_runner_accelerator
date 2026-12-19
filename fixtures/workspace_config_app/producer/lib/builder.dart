import 'package:build/build.dart';

Builder labelBuilder(BuilderOptions options) => _Label(
  options.config['label'] as String? ?? 'default',
  options.config['track_source'] == true,
);

class _Label implements Builder {
  _Label(this.label, this.trackSource);
  final bool trackSource;
  final String label;
  @override
  Map<String, List<String>> get buildExtensions => const {
    '.dart': ['.label.txt'],
  };
  @override
  Future<void> build(BuildStep step) async {
    var result = label;
    if (trackSource) {
      final input = await step.readAsString(step.inputId);
      if (input.contains('FAIL')) throw StateError('workspace fixture failure');
      result += ': ${input.trim()}';
      if (step.inputId.package == 'ws_cfg_consumer') {
        final source = await step.readAsString(
          AssetId('ws_cfg_producer', 'lib/a.dart'),
        );
        final note = await step.readAsString(
          AssetId('ws_cfg_producer', 'lib/note.label.txt'),
        );
        result += ' / ${source.trim()} / ${note.trim()}';
      }
    }
    await step.writeAsString(
      step.inputId.changeExtension('.label.txt'),
      result,
    );
  }
}
