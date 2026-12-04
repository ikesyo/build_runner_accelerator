import 'dart:convert';
import 'dart:io';

import 'package:build_runner_accelerator/src/frontend_binary_resolver.dart'
    show buildRunnerAcceleratorVersion;
import 'package:build_runner_accelerator/src/protocol.dart';
import 'package:test/test.dart';

import 'support/worker_test_harness.dart';

void main() {
  test('cached instance_key does not bypass builder ID validation', () async {
    final child = await startTestWorkerProcess(
      File('test/builder_logging_worker.dart').absolute.path,
    );
    final diagnostics = StringBuffer();
    final stderrDone = child.stderr
        .transform(utf8.decoder)
        .forEach(diagnostics.write);
    addTearDown(() async {
      child.kill();
      await child.exitCode;
      await stderrDone;
    });
    final reader = FrameReader(decodeWorkerResultFrames(child.stdout));
    final writer = FrameWriter(child.stdin);
    var sequence = 0;
    Future<JsonMap> send(JsonMap message) async {
      final id = ++sequence;
      await writer.send({'v': 1, 'id': id, ...message});
      final result = await reader.next().timeout(
        const Duration(seconds: 90),
        onTimeout: () => throw StateError('worker timed out: $diagnostics'),
      );
      expect(result?['id'], id);
      return result!;
    }

    await send({
      'type': 'initialize',
      'root': Directory.current.absolute.path,
      'package': 'build_runner_accelerator',
      'phase_count': 1,
      'input_restrictions': <String, List<String>>{},
      'resolver_mode': 'dart_local',
      'accelerator_version': buildRunnerAcceleratorVersion,
    });

    Future<JsonMap> build({
      required String builder,
      required String instanceKey,
      bool post = false,
    }) => send({
      'type': 'build',
      'builder': builder,
      'kind': post ? 'post_process' : 'normal',
      'instance_key': instanceKey,
      'input': 'build_runner_accelerator|lib/unused.dart',
      'phase': 0,
      'is_root': true,
      'options': {'severe': false},
      'triggers': <dynamic>[],
      'blocked_assets': <String>[],
      'allowed_outputs': ['build_runner_accelerator|lib/unused.log.txt'],
    });

    final normalOk = await build(
      builder: 'logging:normal',
      instanceKey: 'shared-normal',
    );
    expect(normalOk['status'], 'success', reason: '$normalOk');

    final normalUnknown = await build(
      builder: 'logging:unknown',
      instanceKey: 'shared-normal',
    );
    expect(normalUnknown['type'], 'error', reason: '$normalUnknown');
    expect(
      normalUnknown['error'],
      contains('Unknown builder: logging:unknown'),
    );

    // LoggingPostBuilder always logs severe, proving it was constructed and
    // cached under ('logging:post', 'shared-post') before failing.
    final postCached = await build(
      builder: 'logging:post',
      instanceKey: 'shared-post',
      post: true,
    );
    expect(postCached['type'], 'error', reason: '$postCached');
    expect(postCached['error'], contains('post severe without throw'));

    final postUnknown = await build(
      builder: 'logging:unknown_post',
      instanceKey: 'shared-post',
      post: true,
    );
    expect(postUnknown['type'], 'error', reason: '$postUnknown');
    expect(
      postUnknown['error'],
      contains('Unknown post-process builder: logging:unknown_post'),
    );
  }, timeout: const Timeout(Duration(minutes: 3)));
}
