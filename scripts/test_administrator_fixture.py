from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch

from administrator_fixture import fixture_migration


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
                           for flag in ("--identity", "--migrations-dir")]
        self.assertEqual(fixture_migration("manage", root),
                         ["migrate", "--migrations-dir", str(root / "server/migrations")])
