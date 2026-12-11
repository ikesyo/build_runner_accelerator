#!/usr/bin/env python3
"""Generate a json_serializable fixture whose inputs import a large closure.

Used to measure cold-analysis single-flight (ADR 0066). Every model resolves
its whole import closure, so the first linking call dominates a cold build.

  shared:   every model imports the same closure.
  disjoint: models alternate between two disjoint closures of half the size.
  skewed:   the first model imports a smaller closure (--small-libs) that is
            disjoint from the large closure every other model imports, so the
            first owner covers little of the next worker's closure.

The fixture pins the json_serializable_10_app lockfile; run `dart pub get`
in it before building. The output must be new, empty, or a fixture this
script generated, which is replaced.
"""
import argparse
import json
from pathlib import Path
import shutil

ROOT = Path(__file__).resolve().parent.parent
# Marks an output this script generated and may therefore replace.
MARKER = '.closure_fixture'


def main():
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('out', type=Path)
    parser.add_argument('--mode', choices=('shared', 'disjoint', 'skewed'), required=True)
    parser.add_argument('--models', type=int, default=30)
    parser.add_argument('--libs', type=int, default=1600, help='libraries in the large closure')
    parser.add_argument('--small-libs', type=int, default=600, help='skewed: first closure size')
    parser.add_argument('--fields', type=int, default=150, help='fields per library class')
    parser.add_argument('--package', type=Path, default=ROOT,
                        help='build_runner_accelerator package path for the fixture')
    args = parser.parse_args()

    sizes = {
        'shared': [args.libs],
        'disjoint': [args.libs // 2] * 2,
        'skewed': [args.libs, args.small_libs],
    }[args.mode]
    out = args.out.resolve()
    package = args.package.resolve()
    # Replace only a directory this script generated, so neither a source
    # tree nor a symlinked checkout can be deleted.
    if out.exists():
        if not out.is_dir():
            parser.error(f'output {out} is not a directory')
        if any(out.iterdir()):
            if not (out / MARKER).is_file():
                parser.error(f'output {out} is not empty and lacks {MARKER}')
            shutil.rmtree(out)
    args.out = out
    lib = args.out / 'lib'
    lib.mkdir(parents=True)
    (args.out / MARKER).write_text('', encoding='utf-8')
    (args.out / 'pubspec.yaml').write_text(f'''name: closure_fixture
publish_to: none
environment:
  sdk: ">=3.13.0 <4.0.0"
dependencies:
  json_annotation: ^4.9.0
dev_dependencies:
  build_runner: 2.16.2
  json_serializable: 6.14.1
  build_runner_accelerator:
    path: {json.dumps(str(package))}
''', encoding='utf-8')
    shutil.copy(ROOT / 'fixtures/json_serializable_10_app/pubspec.lock', args.out)
    (args.out / 'build.yaml').write_text('''targets:
  $default:
    builders:
      json_serializable:
        generate_for:
          - lib/model_*.dart
''', encoding='utf-8')
    for group, count in enumerate(sizes):
        directory = lib / f'closure_{group}'
        directory.mkdir()
        for index in range(count):
            name = f'C{group}_{index:04d}'
            fields = ''.join(f'  final int f{field};\n' for field in range(args.fields))
            params = ', '.join(f'this.f{field}' for field in range(args.fields))
            if index:
                previous = f'C{group}_{index - 1:04d}'
                header = f"import 'lib_{index - 1:04d}.dart';\n\n"
                params += ', this.previous'
                fields += f'  final {previous}? previous;\n'
            else:
                header = ''
            (directory / f'lib_{index:04d}.dart').write_text(
                f'{header}class {name} {{\n  const {name}({params});\n{fields}}}\n',
                encoding='utf-8')
        (directory / 'all.dart').write_text(
            ''.join(f"export 'lib_{index:04d}.dart';\n" for index in range(count)),
            encoding='utf-8')
    for model in range(1, args.models + 1):
        if args.mode == 'skewed':
            group = 1 if model == 1 else 0
        else:
            group = (model - 1) % len(sizes)
        (lib / f'model_{model:02d}.dart').write_text(f'''import 'package:json_annotation/json_annotation.dart';

import 'closure_{group}/all.dart';

part 'model_{model:02d}.g.dart';

@JsonSerializable()
class Model{model:02d} {{
  const Model{model:02d}({{required this.id, required this.value, this.shared}});

  final int id;
  final String value;
  @JsonKey(includeFromJson: false, includeToJson: false)
  final C{group}_0000? shared;

  factory Model{model:02d}.fromJson(Map<String, dynamic> json) =>
      _$Model{model:02d}FromJson(json);

  Map<String, dynamic> toJson() => _$Model{model:02d}ToJson(this);
}}
''', encoding='utf-8')


if __name__ == '__main__':
    main()
