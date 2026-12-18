import 'package:build/build.dart';

Builder labelBuilder(BuilderOptions options) =>
    _Label(options.config['label'] as String? ?? 'default');

class _Label implements Builder {
  _Label(this.label);
  final String label;
  @override
  Map<String, List<String>> get buildExtensions => const {
    '.dart': ['.label.txt'],
  };
  @override
  Future<void> build(BuildStep step) async {
    await step.writeAsString(step.inputId.changeExtension('.label.txt'), label);
  }
}
