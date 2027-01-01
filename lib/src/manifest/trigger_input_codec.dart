import 'dart:convert';

/// Encodes per-package `triggersByBuilder` maps for the isolated trigger worker.
///
/// Kept pure (`dart:convert` only) so the manifest generator can serialize
/// arbitrary YAML values without pulling Analyzer or `build_config` into its
/// import closure.
///
/// Package and builder entry order is preserved via ordered entry lists.
/// Scalar types (`null`, `bool`, `int`, `String`) stay untagged, while
/// `double`, `List`, and `Map` use `[tag, payload]` pairs so non-finite
/// doubles, `int`-vs-`double` distinctions, and non-string map keys round-trip
/// losslessly.
String encodeManifestTriggerInputs(
  Map<String, Map<String, Object>> triggersByPackage,
) {
  final payload = <String, Object>{
    'packages': [
      for (final packageEntry in triggersByPackage.entries)
        <Object>[
          packageEntry.key,
          [
            for (final builderEntry in packageEntry.value.entries)
              <Object>[
                builderEntry.key,
                _encodeValue(builderEntry.value) as Object,
              ],
          ],
        ],
    ],
  };
  return jsonEncode(payload);
}

/// Decodes the payload produced by [encodeManifestTriggerInputs], preserving
/// package, builder, list, and map iteration order.
Map<String, Map<String, Object>> decodeManifestTriggerInputs(String encoded) {
  final decoded = jsonDecode(encoded);
  if (decoded is! Map) {
    throw const FormatException('Invalid trigger input payload');
  }
  final packages = decoded['packages'];
  if (packages is! List) {
    throw const FormatException('Invalid trigger input package list');
  }
  final result = <String, Map<String, Object>>{};
  for (final packageEntry in packages) {
    if (packageEntry is! List ||
        packageEntry.length != 2 ||
        packageEntry[0] is! String ||
        packageEntry[1] is! List) {
      throw const FormatException('Invalid trigger input package entry');
    }
    final packageName = packageEntry[0] as String;
    if (result.containsKey(packageName)) {
      throw FormatException('Duplicate trigger input package: $packageName');
    }
    final builders = <String, Object>{};
    for (final builderEntry in packageEntry[1] as List) {
      if (builderEntry is! List ||
          builderEntry.length != 2 ||
          builderEntry[0] is! String) {
        throw const FormatException('Invalid trigger input builder entry');
      }
      final builderName = builderEntry[0] as String;
      if (builders.containsKey(builderName)) {
        throw FormatException(
          'Duplicate trigger input builder for $packageName: $builderName',
        );
      }
      final value = _decodeValue(builderEntry[1]);
      if (value == null) {
        throw FormatException(
          'Null trigger value for $packageName:$builderName',
        );
      }
      builders[builderName] = value;
    }
    result[packageName] = builders;
  }
  return result;
}

Object? _encodeValue(Object? value) {
  if (value == null || value is bool || value is int || value is String) {
    return value;
  }
  if (value is double) {
    return <Object>['d', value.toString()];
  }
  if (value is List) {
    return <Object>[
      'l',
      [for (final item in value) _encodeValue(item)],
    ];
  }
  if (value is Map) {
    return <Object>[
      'm',
      [
        for (final entry in value.entries)
          <Object?>[_encodeValue(entry.key), _encodeValue(entry.value)],
      ],
    ];
  }
  throw FormatException('Unsupported trigger value type: ${value.runtimeType}');
}

Object? _decodeValue(Object? value) {
  if (value == null || value is bool || value is int || value is String) {
    return value;
  }
  if (value is! List || value.length != 2 || value[0] is! String) {
    throw const FormatException('Invalid tagged trigger value');
  }
  switch (value[0] as String) {
    case 'd':
      final text = value[1];
      if (text is! String) {
        throw const FormatException('Invalid encoded double trigger value');
      }
      return double.tryParse(text) ??
          (throw FormatException('Invalid double trigger value: $text'));
    case 'l':
      final items = value[1];
      if (items is! List) {
        throw const FormatException('Invalid encoded list trigger value');
      }
      return <Object?>[for (final item in items) _decodeValue(item)];
    case 'm':
      final entries = value[1];
      if (entries is! List) {
        throw const FormatException('Invalid encoded map trigger value');
      }
      final map = <Object?, Object?>{};
      for (final entry in entries) {
        if (entry is! List || entry.length != 2) {
          throw const FormatException('Invalid encoded map trigger entry');
        }
        map[_decodeValue(entry[0])] = _decodeValue(entry[1]);
      }
      return map;
    default:
      throw FormatException('Unknown trigger value tag: ${value[0]}');
  }
}
