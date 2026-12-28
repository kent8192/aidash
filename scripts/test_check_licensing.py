"""Exercise every licensing check against accepted and rejected fixtures.

The fixture trees live under `scripts/fixtures/licensing/`. A test copies one
to a temporary directory and initialises a Git repository there, because
`scope` and `attribution` read `git ls-files` and `history` compares a working
tree with a Git ref.
"""
import contextlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("check-licensing.py")
SPEC = importlib.util.spec_from_file_location("check_licensing", SCRIPT)
LICENSING = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = LICENSING
SPEC.loader.exec_module(LICENSING)

FIXTURES = Path(__file__).with_name("fixtures") / "licensing"


def git(root: Path, *arguments: str, env: dict[str, str] | None = None) -> str:
    result = subprocess.run(
        ["git", *arguments], cwd=root, capture_output=True, text=True,
        env={**os.environ, **(env or {})},
    )
    if result.returncode != 0:
        raise AssertionError(f"git {' '.join(arguments)} failed: {result.stderr}")
    return result.stdout.strip()


def init_repository(root: Path) -> None:
    git(root, "init", "-q")
    git(root, "config", "user.email", "licensing-test@example.com")
    git(root, "config", "user.name", "Licensing Test")
    git(root, "config", "commit.gpgsign", "false")


@contextlib.contextmanager
def fixture_tree(subcommand: str, verdict: str):
    """Copy a fixture to a temporary repository root and track every file."""
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        shutil.copytree(FIXTURES / subcommand / verdict, root, dirs_exist_ok=True)
        init_repository(root)
        git(root, "add", "-A")
        yield root


@contextlib.contextmanager
def bare_fixture(subcommand: str, verdict: str):
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        shutil.copytree(FIXTURES / subcommand / verdict, root, dirs_exist_ok=True)
        yield root


def commit(root: Path, message: str, date: str, paths: list[str]) -> str:
    git(root, "add", *paths)
    git(
        root, "commit", "-q", "-m", message,
        env={"GIT_AUTHOR_DATE": f"{date}T12:00:00+00:00",
             "GIT_COMMITTER_DATE": f"{date}T12:00:00+00:00"},
    )
    return git(root, "rev-parse", "HEAD")


class ScopeTests(unittest.TestCase):
    def test_accepts_component_and_third_party_licenses(self):
        with fixture_tree("scope", "accepted") as root:
            self.assertEqual(LICENSING.check_scope(root), [])

    def test_rejects_an_enterprise_file_under_the_community_license(self):
        with fixture_tree("scope", "rejected") as root:
            errors = LICENSING.check_scope(root)
        self.assertTrue(any("enterprise/code.rs" in error for error in errors), errors)


class ExpressionTests(unittest.TestCase):
    def test_accepts_exact_expressions_and_inheritance(self):
        with fixture_tree("expression", "accepted") as root:
            self.assertEqual(LICENSING.check_expression(root), [])

    def test_rejects_compound_and_mismatched_expressions(self):
        with fixture_tree("expression", "rejected") as root:
            errors = LICENSING.check_expression(root)
        joined = "\n".join(errors)
        for expected in (
            "compound license expression",
            "license-file",
            "web/package.json",
            "tauri.conf.json",
            "BUSL-1.1",
            "SPDX header",
        ):
            self.assertIn(expected, joined)


class TextTests(unittest.TestCase):
    def test_accepts_pinned_texts_and_matching_terms(self):
        with bare_fixture("text", "accepted") as root:
            self.assertEqual(LICENSING.check_text(root), [])

    def test_rejects_a_modified_standard_text(self):
        with bare_fixture("text", "rejected") as root:
            errors = LICENSING.check_text(root)
        joined = "\n".join(errors)
        self.assertIn("SHA-256", joined)
        self.assertIn("enterprise/LICENSE", joined)


class ParamsTests(unittest.TestCase):

    def test_rejects_wrong_parameters_and_a_mismatched_date(self):
        with bare_fixture("params", "rejected") as root:
            errors = LICENSING.check_params(root)
        joined = "\n".join(errors)
        self.assertIn("Additional Use Grant", joined)
        self.assertIn("Change License", joined)
        self.assertIn("Change Date", joined)


def license_text(version: str) -> str:
    return (
        "Business Source License 1.1\n\nParameters\n\n"
        f"Licensed Work:        Aidash Enterprise {version}\n"
    )


class HistoryTests(unittest.TestCase):
    def make_license_repository(self) -> tuple[Path, str, tempfile.TemporaryDirectory]:
        directory = tempfile.TemporaryDirectory()
        root = Path(directory.name)
        (root / "enterprise").mkdir()
        (root / "enterprise" / "LICENSE").write_text(license_text("0.1.0"))
        init_repository(root)
        commit_hash = commit(root, "add the Enterprise license", "2026-10-26",
                             ["enterprise/LICENSE"])
        return root, commit_hash, directory

    def write_versions(self, root: Path, verdict: str, commit_hash: str) -> None:
        text = (FIXTURES / "history" / verdict / "enterprise" / "VERSIONS.toml").read_text()
        text = text.replace("REPLACE_COMMIT", commit_hash).replace("REPLACE_DATE", "2026-10-26")
        (root / "enterprise" / "VERSIONS.toml").write_text(text)

    def test_derives_the_publication_commit_of_each_version(self):
        root, first_hash, directory = self.make_license_repository()
        try:
            (root / "enterprise" / "LICENSE").write_text(license_text("0.2.0"))
            second_hash = commit(root, "publish 0.2.0", "2027-01-01", ["enterprise/LICENSE"])
            (root / "enterprise" / "VERSIONS.toml").write_text(
                '[[version]]\nversion = "0.1.0"\nchange_date = "2030-10-26"\n'
                f'first_public_commit = "{first_hash}"\nfirst_public_date = "2026-10-26"\n'
                '[[version]]\nversion = "0.2.0"\nchange_date = "2031-01-01"\n'
                f'first_public_commit = "{second_hash}"\nfirst_public_date = "2027-01-01"\n'
            )
            self.assertEqual(LICENSING.check_history(root, second_hash), [])
        finally:
            directory.cleanup()

    def test_rejects_a_later_version_recorded_with_the_first_publication(self):
        root, first_hash, directory = self.make_license_repository()
        try:
            (root / "enterprise" / "LICENSE").write_text(license_text("0.2.0"))
            second_hash = commit(root, "publish 0.2.0", "2027-01-01", ["enterprise/LICENSE"])
            (root / "enterprise" / "VERSIONS.toml").write_text(
                '[[version]]\nversion = "0.2.0"\nchange_date = "2030-10-26"\n'
                f'first_public_commit = "{first_hash}"\nfirst_public_date = "2026-10-26"\n'
            )
            errors = LICENSING.check_history(root, second_hash)
        finally:
            directory.cleanup()
        self.assertTrue(any(second_hash in error for error in errors), errors)


class BoundaryTests(unittest.TestCase):

    def test_rejects_package_vite_tsconfig_and_dockerfile_references(self):
        with fixture_tree("boundary", "rejected") as root:
            errors = LICENSING.check_boundary(root)
        joined = "\n".join(errors)
        for expected in ("package.json", "vite.config.ts", "tsconfig.json", "Dockerfile"):
            self.assertIn(expected, joined)


class ArtifactTests(unittest.TestCase):

    def test_rejects_enterprise_paths_and_missing_notices(self):
        with bare_fixture("artifact", "rejected") as root:
            errors = LICENSING.check_artifact(LICENSING.artifact_paths(root))
        joined = "\n".join(errors)
        self.assertIn("enterprise", joined)
        self.assertIn("aidash-broker", joined)
        self.assertIn("THIRD_PARTY_NOTICES.md", joined)

    def test_command_exit_codes(self):
        with bare_fixture("artifact", "accepted") as root:
            accepted = subprocess.run(
                [sys.executable, str(SCRIPT), "--root", str(root), "artifact", "--dir", str(root)],
                capture_output=True,
            ).returncode
        with bare_fixture("artifact", "rejected") as root:
            rejected = subprocess.run(
                [sys.executable, str(SCRIPT), "--root", str(root), "artifact", "--dir", str(root)],
                capture_output=True,
            ).returncode
        self.assertEqual((accepted, rejected), (0, 1))


class AttributionTests(unittest.TestCase):

    def test_rejects_an_untracked_path_and_an_unreferenced_notice(self):
        with fixture_tree("attribution", "rejected") as root:
            errors = LICENSING.check_attribution(root, root / "inventory")
        joined = "\n".join(errors)
        self.assertIn("src/missing.rs", joined)
        self.assertIn("third_party/other/LICENSE", joined)

    def test_rejects_an_exception_with_a_changed_source(self):
        exception = {
            "license": "MIT",
            "source": "https://example.com/not-the-upstream",
            "reason": "A local claim.",
        }
        inventory = {
            "workspace": "web",
            "ecosystem": "npm",
            "license_exceptions": [
                {"package": "buffers", "version": "0.1.1", **exception},
            ],
            "packages": [
                {
                    "name": "buffers",
                    "version": "0.1.1",
                    "license": "MIT",
                    "license_source": "exception",
                    "license_exception": exception,
                },
            ],
        }
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "inventory-npm-exception.json"
            path.write_text(json.dumps(inventory))
            errors = LICENSING.check_inventory(Path(directory))
        self.assertTrue(any("expected" in error for error in errors), errors)



if __name__ == "__main__":
    unittest.main()
