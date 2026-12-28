"""The schema verifier must reject incomplete or substituted native ledgers."""

import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "migration_schema", Path(__file__).with_name("test-migration-schema.py")
)
assert spec is not None and spec.loader is not None
schema = importlib.util.module_from_spec(spec)
spec.loader.exec_module(schema)


class MigrationSchemaTest(unittest.TestCase):
    def test_frozen_history_requires_no_git_objects(self):
        with patch.object(schema.subprocess, "check_output", side_effect=AssertionError("Git history is unavailable")):
            revision, expected = schema.reference_history()
        self.assertEqual(len(revision), 40)
        self.assertTrue(expected)
        self.assertTrue(schema.validate_ledger([
            {"app": app, "name": name} for app, name in expected
        ], expected))

    def test_new_sources_extend_the_required_ledger_without_a_fixed_count(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            app = root / "server/migrations/knowledge"
            app.mkdir(parents=True)
            with patch.object(schema, "ROOT", root):
                for name in ["0001_initial", "0002_native_memory", "0003_embeddings"]:
                    (app / (name + ".rs")).write_text(
                        '// reinhardt-migration-source: 1\nMigration::new("'
                        + name
                        + '", "knowledge")'
                    )
                expected = schema.migration_identities()
                applied = [
                    {"app": "knowledge", "name": "0001_initial"},
                    {"app": "knowledge", "name": "0002_native_memory"},
                ]
                self.assertFalse(schema.validate_ledger(applied, expected))
                applied.append({"app": "knowledge", "name": "0003_embeddings"})
                self.assertTrue(schema.validate_ledger(applied, expected))
                # Equal counts cannot conceal an unapplied migration.
                applied[-1]["name"] = "unrelated_migration"
                self.assertFalse(schema.validate_ledger(applied, expected))


if __name__ == "__main__":
    unittest.main()
