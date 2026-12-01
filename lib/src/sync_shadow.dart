import 'dart:convert';
import 'dart:io';

import 'package:build/build.dart';

import 'remote_build_step.dart' show VisibleAssetsCacheKey;

final syncShadowEnabled =
    Platform.environment['BUILD_RUNNER_ACCELERATOR_SYNC_SHADOW'] == '1';

class SyncShadowAction {
  String? first;

  void record(String operation) => first ??= operation;
}

class SyncShadowSession {
  final Set<AssetId> evictedIds = <AssetId>{};
  final Set<VisibleAssetsCacheKey> evictedGlobKeys = <VisibleAssetsCacheKey>{};

  void clear() {
    evictedIds.clear();
    evictedGlobKeys.clear();
  }
}

void emitSyncShadow(Map<String, Object?> fields) {
  stderr.writeln('BRA_SYNC_SHADOW ${jsonEncode({'pid': pid, ...fields})}');
}
