import 'dart:io';

enum MetricsMode { off, summary, full }

MetricsMode parseMetricsMode(String? value) => switch (value) {
  'summary' => MetricsMode.summary,
  '1' => MetricsMode.full,
  _ => MetricsMode.off,
};

final metricsMode = parseMetricsMode(
  Platform.environment['BUILD_RUNNER_ACCELERATOR_METRICS'],
);

bool get fullMetricsEnabled => metricsMode == MetricsMode.full;

bool get summaryMetricsEnabled => metricsMode == MetricsMode.summary;
