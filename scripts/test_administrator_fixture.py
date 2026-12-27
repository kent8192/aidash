from pathlib import Path
import subprocess
import unittest
from unittest.mock import Mock, patch

from administrator_fixture import fixture_migration, verify_fixture


class FixtureMigration(unittest.TestCase):
    @patch("administrator_fixture.subprocess.run")
    def test_unsupported_binary_fails_before_initialization(self, run):
        root = Path(__file__).resolve().parents[1]
        run.return_value = subprocess.CompletedProcess([], 0, "generic help")
        with self.assertRaisesRegex(RuntimeError, "issue-deployment-administrator-token"):
            fixture_migration("manage", root)
        self.assertEqual(run.call_count, 1)
        self.assertEqual(run.call_args.args[0][-1], "--help")

    @patch("administrator_fixture.subprocess.run")
    def test_migration_directory_belongs_to_the_fixture_checkout(self, run):
        root = Path(__file__).resolve().parents[1]
        run.side_effect = [subprocess.CompletedProcess([], 0, flag)
                           for flag in ("--identity", "--migrations-dir --plan")]
        self.assertEqual(fixture_migration("manage", root),
                         ["migrate", "--migrations-dir", str(root / "server/migrations")])

    @patch("administrator_fixture.subprocess.run")
    def test_incomplete_manage_rejected_even_with_migration_directory_support(self, run):
        root = Path(__file__).resolve().parents[1]
        run.side_effect = lambda command, **kwargs: subprocess.CompletedProcess(
            command, 0, "--identity --migrations-dir")
        with self.assertRaisesRegex(RuntimeError, "--plan"):
            fixture_migration("manage", root)

    @patch("migration_inventory.migration_identities", return_value={("app", "001")})
    @patch("administrator_fixture.subprocess.run")
    def test_repeated_setup_requires_the_same_protected_defaults(self, run, inventory):
        tables = ("drives", "scratch_spaces", "scratch_space_settings")
        dump = "".join(
            f"ALTER TABLE ONLY public.{table} FORCE ROW LEVEL SECURITY;\n"
            f"ALTER TABLE public.{table} ENABLE ROW LEVEL SECURITY;\n" for table in tables
        )
        for table, columns, row in (
            ("reinhardt_migrations", "app, name", "app\t001"),
            ("drives", "id, tenant, node, closed, head", "drive1\tt\tn\tf\t0"),
            ("scratch_spaces", "id, tenant, node, is_default", "s1\tt\tn\tt"),
            ("scratch_space_settings", "space_id, tenant, settings", 's1\tt\t{"capacity_bytes": 1}'),
        ):
            dump += f"COPY public.{table} ({columns}) FROM stdin;\n{row}\n\\.\n"

        def verify(after):
            run.side_effect = [subprocess.CompletedProcess([], 0, content) for content in (dump, after)]
            setup = Mock()
            verify_fixture("postgres", Path("."), "t", "n", setup)
            setup.assert_called_once_with()

        verify(dump)
        for before, after, error in (
            ("drives ENABLE", "drives DISABLE", "row security"),
            ("scratch_spaces FORCE", "scratch_spaces NO FORCE", "row security"),
            ("001", "old", "migration ledger"),
            ("drive1", "drive2", "defaults changed"),
            ("drive1", "drive2\tt\tn\tf\t0\ndrive1", "one empty Drive"),
            ("s1\tt\tn\tt", "s1\tt\tn\tf", "one configured default"),
            ("s1\tt\t{", "foreign\tt\t{", "one configured default"),
            ("capacity_bytes", "unknown", "one configured default"),
        ):
            with self.subTest(before=before), self.assertRaisesRegex(RuntimeError, error):
                verify(dump.replace(before, after))

    def test_external_build_reads_its_own_history(self):
        from tempfile import TemporaryDirectory
        from administrator_fixture import binary_migrations
        from migration_inventory import migration_identities

        root = Path(__file__).resolve().parents[1]
        revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
        with TemporaryDirectory() as temp:
            tree = binary_migrations(root, Path(temp), revision)
            self.assertTrue(migration_identities(tree))
            self.assertFalse((tree / "server/src").exists())
            self.assertFalse((tree / "secrets").exists())
