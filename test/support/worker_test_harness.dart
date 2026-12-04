import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:build_runner_accelerator/src/protocol.dart';

List<int> encodeTestFrame(List<int> payload) {
  final header = ByteData(4)..setUint32(0, payload.length);
  return [...header.buffer.asUint8List(), ...payload];
}

Future<Process> startTestWorkerProcess(
  String scriptPath, {
  Map<String, String>? environment,
}) => Process.start(Platform.resolvedExecutable, [
  '--packages=${File('.dart_tool/package_config.json').absolute.path}',
  scriptPath,
], environment: environment);

/// Decodes binary `BRAR` build-result frames from worker stdout back into
/// plain length-prefixed JSON frames with UTF-8 output `content` attached.
Stream<List<int>> decodeWorkerResultFrames(Stream<List<int>> input) async* {
  final pending = <int>[];
  await for (final chunk in input) {
    pending.addAll(chunk);
    while (pending.length >= 4) {
      final length = ByteData.sublistView(
        Uint8List.fromList(pending.sublist(0, 4)),
      ).getUint32(0);
      if (pending.length < length + 4) break;
      final payload = pending.sublist(4, length + 4);
      pending.removeRange(0, length + 4);
      if (payload.length >= 8 &&
          utf8.decode(payload.sublist(0, 4), allowMalformed: true) == 'BRAR') {
        final metadataLength = ByteData.sublistView(
          Uint8List.fromList(payload.sublist(4, 8)),
        ).getUint32(0);
        final metadata =
            jsonDecode(utf8.decode(payload.sublist(8, 8 + metadataLength)))
                as Map<String, dynamic>;
        var rawOffset = 8 + metadataLength;
        void attachOutputs(List<dynamic>? outputs) {
          if (outputs == null) return;
          for (final raw in outputs) {
            final output = raw as Map<String, dynamic>;
            final outputLength = output['length'] as int;
            output['content'] = utf8.decode(
              payload.sublist(rawOffset, rawOffset + outputLength),
            );
            rawOffset += outputLength;
          }
        }

        if (metadata['results'] case final List<dynamic> results) {
          for (final result in results) {
            attachOutputs((result as Map<String, dynamic>)['outputs'] as List?);
          }
        } else {
          attachOutputs(metadata['outputs'] as List?);
        }
        yield encodeTestFrame(utf8.encode(jsonEncode(metadata)));
      } else {
        yield encodeTestFrame(payload);
      }
    }
  }
}

Future<void> writeBinaryAssetResponse(
  IOSink sink,
  JsonMap metadata,
  List<int> rawBytes,
) async {
  final encoded = utf8.encode(jsonEncode(metadata));
  sink.add(
    encodeTestFrame([
      ...ascii.encode('BRAB'),
      ...encodeTestFrame(encoded),
      ...rawBytes,
    ]),
  );
  await sink.flush();
}

/// Encodes plain-string test messages into the wire format required by the
/// worker (`asset_dict_add` + integer asset indexes on `build_batch` and
/// `reset_resolver`, explicit `blocked_assets_reuse` on `build_batch`, and
/// explicit `preserve_state` on `set_package`).
final class TestAssetInterner {
  final Map<String, int> _index = <String, int>{};

  void reset() => _index.clear();

  JsonMap encode(JsonMap message) {
    final type = message['type'];
    if (type == 'initialize') {
      reset();
      return message;
    }
    if (type == 'set_package') {
      return {
        ...message,
        if (!message.containsKey('preserve_state')) 'preserve_state': false,
      };
    }
    if (type != 'build_batch' && type != 'reset_resolver') {
      return message;
    }
    if (message.containsKey('asset_dict_add')) {
      final additions = (message['asset_dict_add'] as List).cast<String>();
      for (final asset in additions) {
        _index.putIfAbsent(asset, () => _index.length);
      }
      return {
        ...message,
        if (type == 'build_batch' &&
            !message.containsKey('blocked_assets_reuse'))
          'blocked_assets_reuse': false,
      };
    }

    final additions = <String>[];
    int intern(String asset) => _index.putIfAbsent(asset, () {
      final id = _index.length;
      additions.add(asset);
      return id;
    });
    List<int> internList(Object? raw) => [
      for (final item in (raw as List? ?? const <Object?>[]))
        intern(item as String),
    ];

    if (type == 'build_batch') {
      final blocked = internList(message['blocked_assets']);
      final rawDigests = message['asset_digests'] as Map<String, dynamic>?;
      final digests = rawDigests == null
          ? null
          : <String, dynamic>{
              for (final entry in rawDigests.entries)
                '${intern(entry.key)}': entry.value,
            };
      final requests = <JsonMap>[
        for (final raw in (message['requests'] as List))
          _internBatchRequest(raw as JsonMap, intern, internList),
      ];
      return {
        ...message,
        'asset_dict_add': additions,
        'blocked_assets': blocked,
        'blocked_assets_reuse': message['blocked_assets_reuse'] ?? false,
        if (digests != null) 'asset_digests': digests,
        'requests': requests,
      };
    }

    final updatedSources = internList(message['updated_sources']);
    final deletedSources = internList(message['deleted_sources']);
    final updatedCache = internList(message['updated_cache']);
    final deletedCache = internList(message['deleted_cache']);
    final releasedSources = message.containsKey('released_sources')
        ? internList(message['released_sources'])
        : null;
    final releasedCache = message.containsKey('released_cache')
        ? internList(message['released_cache'])
        : null;
    final rawBlob = message['overlay_blob'];
    final Object? overlayBlob;
    if (rawBlob is Map) {
      final rawIndex = rawBlob['index'] as Map;
      overlayBlob = {
        ...rawBlob,
        'index': <String, dynamic>{
          for (final entry in rawIndex.entries)
            '${intern(entry.key as String)}': entry.value,
        },
      };
    } else {
      overlayBlob = rawBlob;
    }
    return {
      ...message,
      'asset_dict_add': additions,
      'updated_sources': updatedSources,
      'deleted_sources': deletedSources,
      'updated_cache': updatedCache,
      'deleted_cache': deletedCache,
      if (releasedSources != null) 'released_sources': releasedSources,
      if (releasedCache != null) 'released_cache': releasedCache,
      'overlay_blob': overlayBlob,
    };
  }

  JsonMap _internBatchRequest(
    JsonMap request,
    int Function(String) intern,
    List<int> Function(Object?) internList,
  ) => {
    ...request,
    'input': intern(request['input'] as String),
    'allowed_outputs': internList(request['allowed_outputs']),
  };
}
