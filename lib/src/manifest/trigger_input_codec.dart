import 'dart:convert';

/// Encodes per-package `triggersByBuilder` maps for the isolated trigger worker.
///
/// Kept pure (`dart:convert` only) so the manifest generator can serialize
/// arbitrary YAML values without pulling Analyzer or `build_config` into its
/// import closure.
///
/// Package and builder entry order is preserved via ordered entry lists.
/// Scalar types (`null`, `bool`, `int`, short `String`) stay untagged, `double`
/// uses `['d', text]` to preserve non-finite values, `-0.0`, and
/// `int`-vs-`double` distinctions, and each unique `List` or `Map` (by object
/// identity) plus each unique `String` longer than 64 characters (by value) is
/// emitted once into a flat `nodes` table and referenced with `['r', id]`.
///
/// Both encoding and decoding are iterative and JSON nesting depth is bounded
/// regardless of input depth, so YAML alias chains and repeated long strings
/// stay compact and deeply nested or cyclic collections do not overflow the
/// stack.
const _internedStringLengthThreshold = 64;

String encodeManifestTriggerInputs(
  Map<String, Map<String, Object>> triggersByPackage,
) {
  final nodeIds = Map<Object, int>.identity();
  final stringIds = <String, int>{};
  final nodes = <Object>[];
  final pendingCollections = <(int, Object)>[];

  Object? encodeValue(Object? value) {
    if (value == null || value is bool || value is int) {
      return value;
    }
    if (value is String) {
      if (value.length <= _internedStringLengthThreshold) {
        return value;
      }
      final existing = stringIds[value];
      if (existing != null) {
        return <Object>['r', existing];
      }
      final id = nodes.length;
      stringIds[value] = id;
      nodes.add(<Object>['s', value]);
      return <Object>['r', id];
    }
    if (value is double) {
      return <Object>['d', value.toString()];
    }
    if (value is List || value is Map) {
      final existing = nodeIds[value];
      if (existing != null) {
        return <Object>['r', existing];
      }
      final id = nodes.length;
      nodeIds[value] = id;
      nodes.add(const <Object>[]);
      pendingCollections.add((id, value));
      return <Object>['r', id];
    }
    throw FormatException(
      'Unsupported trigger value type: ${value.runtimeType}',
    );
  }

  final packages = <Object>[
    for (final packageEntry in triggersByPackage.entries)
      <Object>[
        packageEntry.key,
        <Object>[
          for (final builderEntry in packageEntry.value.entries)
            <Object>[
              builderEntry.key,
              encodeValue(builderEntry.value) as Object,
            ],
        ],
      ],
  ];

  for (var i = 0; i < pendingCollections.length; i++) {
    final (id, collection) = pendingCollections[i];
    if (collection is List) {
      nodes[id] = <Object>[
        'l',
        <Object?>[for (final item in collection) encodeValue(item)],
      ];
    } else if (collection is Map) {
      nodes[id] = <Object>[
        'm',
        <Object>[
          for (final entry in collection.entries)
            <Object?>[encodeValue(entry.key), encodeValue(entry.value)],
        ],
      ];
    }
  }

  return jsonEncode(<String, Object>{'packages': packages, 'nodes': nodes});
}

/// Decodes the payload produced by [encodeManifestTriggerInputs], preserving
/// package, builder, list, and map iteration order as well as shared
/// collection identity.
Map<String, Map<String, Object>> decodeManifestTriggerInputs(String encoded) {
  final decoded = jsonDecode(encoded);
  if (decoded is! Map) {
    throw const FormatException('Invalid trigger input payload');
  }
  final packages = decoded['packages'];
  if (packages is! List) {
    throw const FormatException('Invalid trigger input package list');
  }
  final rawNodes = decoded['nodes'];
  if (rawNodes is! List) {
    throw const FormatException('Invalid trigger input node table');
  }

  // Pass 1: validate node headers, populate interned strings, and allocate
  // empty collection placeholders so shared references and cycles resolve to
  // the same instance.
  final decodedNodes = List<Object>.filled(rawNodes.length, const <Object>[]);
  for (var id = 0; id < rawNodes.length; id++) {
    final rawNode = rawNodes[id];
    if (rawNode is! List || rawNode.length != 2 || rawNode[0] is! String) {
      throw const FormatException('Invalid trigger input node');
    }
    switch (rawNode[0] as String) {
      case 'l':
        if (rawNode[1] is! List) {
          throw const FormatException('Invalid trigger input node body');
        }
        decodedNodes[id] = <Object?>[];
      case 'm':
        if (rawNode[1] is! List) {
          throw const FormatException('Invalid trigger input node body');
        }
        decodedNodes[id] = <Object?, Object?>{};
      case 's':
        final text = rawNode[1];
        if (text is! String) {
          throw const FormatException('Invalid trigger input string node');
        }
        decodedNodes[id] = text;
      default:
        throw FormatException('Unknown trigger node tag: ${rawNode[0]}');
    }
  }

  Object? decodeValue(Object? value) {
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
      case 'r':
        final id = value[1];
        if (id is! int) {
          throw const FormatException('Invalid trigger node reference');
        }
        if (id < 0 || id >= decodedNodes.length) {
          throw FormatException('Invalid trigger node reference: $id');
        }
        return decodedNodes[id];
      default:
        throw FormatException('Unknown trigger value tag: ${value[0]}');
    }
  }

  // Pass 2: populate collection placeholders iteratively.
  for (var id = 0; id < rawNodes.length; id++) {
    final rawNode = rawNodes[id] as List;
    final tag = rawNode[0] as String;
    if (tag == 's') continue;
    final body = rawNode[1] as List;
    if (tag == 'l') {
      final list = decodedNodes[id] as List<Object?>;
      for (final item in body) {
        list.add(decodeValue(item));
      }
    } else {
      final map = decodedNodes[id] as Map<Object?, Object?>;
      var seenNaN = false;
      // Duplicate detection uses Dart Map equality (catching scalar
      // duplicates, numeric int/double collisions like 1 and 1.0, and
      // identical node references) plus an explicit NaN check. Two distinct
      // collection nodes with structurally equal contents are not compared
      // deeply here to avoid recursive traversal and exponential work.
      for (final entry in body) {
        if (entry is! List || entry.length != 2) {
          throw const FormatException('Invalid encoded map trigger entry');
        }
        final key = decodeValue(entry[0]);
        final val = decodeValue(entry[1]);
        final isNaN = key is double && key.isNaN;
        if (isNaN ? seenNaN : map.containsKey(key)) {
          final label = key is List || key is Map
              ? 'node ${(entry[0] as List)[1]}'
              : '$key';
          throw FormatException('Duplicate trigger input map key: $label');
        }
        if (isNaN) seenNaN = true;
        map[key] = val;
      }
    }
  }

  // Pass 3: reconstruct package and builder ordering.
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
      final value = decodeValue(builderEntry[1]);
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
