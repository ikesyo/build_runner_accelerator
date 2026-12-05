import 'package:build_runner_accelerator/src/resolver_metrics.dart';
import 'package:test/test.dart';

void main() {
  group('WorkerSummaryMetrics', () {
    test('disabled sink records nothing and starts no timers', () {
      final metrics = WorkerSummaryMetrics(enabled: false);
      expect(metrics.startTimer(), isNull);
      metrics
        ..beginAction('a:b')
        ..recordByteStoreGet(10, hit: true)
        ..recordCycleGraphWalk(30);
      expect(metrics.drainLines(), isEmpty);
    });

    test('drains cumulative counters once, then waits for new changes', () {
      final metrics = WorkerSummaryMetrics(enabled: true);
      expect(metrics.drainLines(), isEmpty);

      metrics
        ..recordByteStoreGet(10, hit: true)
        ..recordByteStoreGet(20, hit: false)
        ..recordByteStorePut(5)
        ..recordAnalysisStartupWait(7)
        ..recordDepParseCacheLookup(3, hit: true)
        ..recordDepParseCacheLookup(4, hit: false);

      final lines = metrics.drainLines();
      expect(lines, hasLength(1));
      expect(lines.single, contains('packed_byte_store_gets=2'));
      expect(lines.single, contains('packed_byte_store_hits=1'));
      expect(lines.single, contains('packed_byte_store_get_us=30'));
      expect(lines.single, contains('packed_byte_store_puts=1'));
      expect(lines.single, contains('packed_byte_store_put_us=5'));
      expect(lines.single, contains('analysis_startup_waits=1'));
      expect(lines.single, contains('analysis_startup_wait_us=7'));
      expect(lines.single, contains('dep_parse_cache_hits=1'));
      expect(lines.single, contains('dep_parse_cache_misses=1'));
      expect(lines.single, contains('dep_parse_cache_lookup_us=7'));
      expect(metrics.drainLines(), isEmpty);
    });

    test('attributes cycle graph walks to the current builder', () {
      final metrics = WorkerSummaryMetrics(enabled: true);
      metrics.recordCycleGraphWalk(999);
      expect(metrics.drainLines(), isEmpty);

      metrics.beginAction('a:one');
      metrics.recordCycleGraphWalk(100);
      metrics.recordCycleGraphWalk(50);
      metrics.beginAction('b:two');
      metrics.recordCycleGraphWalk(30);

      var lines = metrics.drainLines();
      expect(lines, hasLength(3));
      expect(
        lines,
        contains(
          allOf(
            contains('worker_pid='),
            contains(
              'builder=a:one cycle_graph_walk_us=150 cycle_graph_walks=2',
            ),
          ),
        ),
      );
      expect(
        lines,
        contains(
          contains('builder=b:two cycle_graph_walk_us=30 cycle_graph_walks=1'),
        ),
      );

      // Only the builder whose totals moved is re-emitted, cumulatively.
      metrics.beginAction('b:two');
      metrics.recordCycleGraphWalk(20);
      lines = metrics.drainLines();
      expect(lines, hasLength(2));
      expect(
        lines.last,
        contains('builder=b:two cycle_graph_walk_us=50 cycle_graph_walks=2'),
      );

      // A walk that measures 0us still moves the count and is re-emitted.
      metrics.recordCycleGraphWalk(0);
      lines = metrics.drainLines();
      expect(lines, hasLength(2));
      expect(
        lines.last,
        contains('builder=b:two cycle_graph_walk_us=50 cycle_graph_walks=3'),
      );
    });
  });
}
