from pathlib import Path
import tempfile
import unittest

import generate_test_aggregates as gen


def _write_suite(directory: Path, name: str, test_count: int) -> Path:
    lines = ["import 'package:test/test.dart';", '', 'void main() {']
    for i in range(test_count):
        lines.append(f"  test('case {i}', () {{}});")
    lines.append('}')
    path = directory / name
    path.write_text('\n'.join(lines) + '\n', encoding='utf-8')
    return path


class GenerateTestAggregatesTest(unittest.TestCase):
    def test_every_discovered_suite_assigned_once_and_non_empty_groups(self):
        with tempfile.TemporaryDirectory() as directory:
            test_dir = Path(directory) / 'test'
            test_dir.mkdir()
            expected = []
            for idx in range(10):
                name = f'suite_{idx:02d}_test.dart'
                _write_suite(test_dir, name, idx + 1)
                expected.append(name)
            # Non-test helper file must be ignored.
            (test_dir / 'helper.dart').write_text('void helper() {}\n', encoding='utf-8')

            written, excluded = gen.generate_aggregates(test_dir, num_groups=4)

            self.assertEqual(excluded, [])
            self.assertEqual(len(written), 4)
            assigned = []
            for out_path, members, total_weight in written:
                self.assertTrue(out_path.is_file())
                self.assertGreater(len(members), 0)
                self.assertGreater(total_weight, 0)
                assigned.extend(members)
            self.assertEqual(sorted(assigned), sorted(expected))
            self.assertEqual(len(assigned), len(expected))

    def test_greedy_balancing_assigns_heaviest_to_lightest_group(self):
        # Weights: 10, 8, 7, 6, 5, 4 across 3 groups.
        # Step 1: 10 -> g0 [10]
        # Step 2:  8 -> g1 [8]
        # Step 3:  7 -> g2 [7]
        # Step 4:  6 -> g2 [7, 6] = 13
        # Step 5:  5 -> g1 [8, 5] = 13
        # Step 6:  4 -> g0 [10, 4] = 14
        suites = [
            ('a_test.dart', 4),
            ('b_test.dart', 10),
            ('c_test.dart', 6),
            ('d_test.dart', 8),
            ('e_test.dart', 5),
            ('f_test.dart', 7),
        ]
        assignments = gen.assign_groups(suites, num_groups=3)
        self.assertEqual(len(assignments), 3)
        self.assertEqual(assignments, [
            (['a_test.dart', 'b_test.dart'], 14),
            (['d_test.dart', 'e_test.dart'], 13),
            (['c_test.dart', 'f_test.dart'], 13),
        ])
        # Deterministic across repeated calls and input permutations.
        self.assertEqual(
            gen.assign_groups(list(reversed(suites)), num_groups=3),
            assignments,
        )

    def test_generated_file_contains_header_imports_and_group_calls(self):
        with tempfile.TemporaryDirectory() as directory:
            test_dir = Path(directory) / 'test'
            test_dir.mkdir()
            _write_suite(test_dir, 'alpha_test.dart', 2)
            _write_suite(test_dir, 'beta_test.dart', 0)  # minimum weight 1

            written, _ = gen.generate_aggregates(test_dir, num_groups=1)
            self.assertEqual(len(written), 1)
            out_path, members, total_weight = written[0]
            self.assertEqual(out_path.name, 'group_0.dart')
            self.assertEqual(members, ['alpha_test.dart', 'beta_test.dart'])
            self.assertEqual(total_weight, 3)

            content = out_path.read_text(encoding='utf-8')
            self.assertTrue(content.startswith(gen.HEADER + '\n'))
            self.assertIn("import 'package:test/test.dart';", content)
            self.assertIn("import '../alpha_test.dart' as t0;", content)
            self.assertIn("import '../beta_test.dart' as t1;", content)
            self.assertIn("  group('alpha_test.dart', t0.main);", content)
            self.assertIn("  group('beta_test.dart', t1.main);", content)

    def test_excluded_files_are_omitted_and_reported(self):
        with tempfile.TemporaryDirectory() as directory:
            test_dir = Path(directory) / 'test'
            test_dir.mkdir()
            _write_suite(test_dir, 'keep_a_test.dart', 3)
            _write_suite(test_dir, 'keep_b_test.dart', 2)
            _write_suite(test_dir, 'skip_me_test.dart', 5)

            written, excluded = gen.generate_aggregates(
                test_dir,
                num_groups=2,
                excluded=('skip_me_test.dart',),
            )
            self.assertEqual(excluded, ['skip_me_test.dart'])
            assigned = [name for _, members, _ in written for name in members]
            self.assertEqual(sorted(assigned), ['keep_a_test.dart', 'keep_b_test.dart'])
            self.assertNotIn('skip_me_test.dart', assigned)

    def test_empty_test_directory_fails(self):
        with tempfile.TemporaryDirectory() as directory:
            test_dir = Path(directory) / 'test'
            test_dir.mkdir()
            with self.assertRaises(RuntimeError):
                gen.generate_aggregates(test_dir, num_groups=6)

    def test_real_test_tree_covers_every_suite_exactly_once(self):
        repo_root = Path(__file__).resolve().parent.parent
        test_dir = repo_root / 'test'
        real_suites = sorted(
            p.name for p in test_dir.glob('*_test.dart') if p.is_file()
        )
        self.assertGreater(len(real_suites), 0)

        with tempfile.TemporaryDirectory() as out_dir:
            written, excluded = gen.generate_aggregates(
                test_dir=test_dir,
                output_dir=Path(out_dir),
                num_groups=gen.DEFAULT_GROUPS,
            )
            self.assertEqual(len(written), gen.DEFAULT_GROUPS)
            assigned = [name for _, members, _ in written for name in members]
            self.assertEqual(sorted(assigned + excluded), real_suites)
            self.assertEqual(len(assigned) + len(excluded), len(real_suites))


if __name__ == '__main__':
    unittest.main()
