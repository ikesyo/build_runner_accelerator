import 'package:build_runner_accelerator/src/metrics_mode.dart';
import 'package:test/test.dart';

void main() {
  test('parses exact metrics modes', () {
    for (final value in [null, '', '0', 'SUMMARY', '2', 'garbage']) {
      expect(parseMetricsMode(value), MetricsMode.off);
    }
    expect(parseMetricsMode('summary'), MetricsMode.summary);
    expect(parseMetricsMode('1'), MetricsMode.full);
  });
}
