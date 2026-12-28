"""Unit tests for scripts/ci_scope.py (ADR 0264)."""

import importlib.util
import json
import runpy
import subprocess
import tempfile
import tomllib
from pathlib import Path
import unittest

_SPEC = importlib.util.spec_from_file_location("ci_scope", Path(__file__).with_name("ci_scope.py"))
ci_scope = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(ci_scope)


def selected_partitions(scope):
    return [name for group in json.loads(scope["rust_groups"]) for name in group["partitions"]]


class CIScopeTests(unittest.TestCase):

    def test_docs_only_pr_skips_heavy_jobs(self):
        out = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/99/merge",
            base_ref="develop/0.1.0",
            head_ref="docs/note",
            changed_files=["docs/adr/0264-example.md", "README.md"],
        )
        self.assertEqual(out["mode"], "scoped")
        self.assertEqual(json.loads(out["required_jobs"]), ["lint", "licensing"])
        self.assertEqual(out["run_rust_tests"], "false")
        self.assertEqual(out["run_build_server_release"], "false")
        # Matrix output must stay non-empty for GitHub Actions expression parsing.
        self.assertTrue(selected_partitions(out))

    def test_no_partition_waits_for_another_groups_build(self):
        out = ci_scope.compute_scope(event_name="push", ref="refs/heads/develop/0.1.0")
        groups = {group["name"]: group["partitions"] for group in json.loads(out["rust_groups"])}
        self.assertEqual(groups["foundation"], ["foundation"])
        self.assertEqual(groups["server-unit"], ["server-unit"])
        self.assertEqual(set(groups), {"foundation", "server-unit", "integration"})
        self.assertEqual(selected_partitions(out), list(ci_scope.ALL_PARTITIONS))

    def test_app_local_pr_scopes_rust_partitions_and_skips_coverage(self):
        out = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/100/merge",
            base_ref="develop/0.1.0",
            head_ref="fix/identity-bug",
            changed_files=["server/src/apps/identity/services/access.rs"],
        )
        self.assertEqual(out["mode"], "scoped")
        self.assertEqual(out["with_coverage"], "false")
        self.assertEqual(selected_partitions(out), ["server-unit", "identity"])
        req = set(json.loads(out["required_jobs"]))
        self.assertTrue({"lint", "licensing", "rust-lint", "rust-tests", "build-server-release", "bruno"}.issubset(req))
        self.assertIn("build-test-postgres", req)
        self.assertEqual(out["run_build_test_postgres"], "true")
        self.assertNotIn("rust-coverage", req)
        self.assertNotIn("isolated-runner", req)
        self.assertNotIn("enterprise", req)

    def test_real_cargo_target_paths_select_their_partition(self):
        root = Path(__file__).resolve().parents[1]
        manifest = tomllib.loads((root / "server/Cargo.toml").read_text())
        targets = manifest["test"]
        partitioner = runpy.run_path(str(root / "scripts/rust-test-partitions.py"))
        # The real inventory function is fed the explicit Cargo targets. The
        # server disables autotests, so no filesystem name inference is needed.
        self.assertFalse(manifest["package"]["autotests"])
        metadata = {
            "workspace_members": ["aidash-server", "foundation"],
            "packages": [
                {"id": "aidash-server", "name": "aidash-server", "targets": [
                    {"name": "aidash_server", "kind": ["lib"], "test": True},
                    *({"name": target["name"], "kind": ["test"], "test": True,
                       "src_path": str(root / "server" / target["path"])} for target in targets),
                ]},
                {"id": "foundation", "name": "aidash-foundation", "targets": [
                    {"name": "aidash_foundation", "kind": ["lib"], "test": True},
                ]},
            ],
        }
        inventory = partitioner["inventory"](metadata, root)
        target_partitions = {item["target"]: partition for partition, items in inventory.items()
                             for item in items}
        self.assertEqual(target_partitions["persistence"], "persistence")
        self.assertIn("persistence", partitioner["command_arguments"](metadata, inventory, "persistence"))
        for target in targets:
            path = "server/" + target["path"]
            with self.subTest(path=path, target=target["name"]):
                scope = ci_scope.compute_scope(event_name="pull_request", ref="refs/pull/1/merge",
                                               base_ref="develop/0.1.0", changed_files=[path])
                self.assertIn(target_partitions[target["name"]], selected_partitions(scope))
        # Every consolidated server/src/apps/** module must also select its owning partition.
        manifest_map = partitioner["manifest_test_partitions"](root)
        for path, expected_partitions in sorted(manifest_map.items()):
            with self.subTest(manifest_path=path):
                scope = ci_scope.compute_scope(event_name="pull_request", ref="refs/pull/1/merge",
                                               base_ref="develop/0.1.0", changed_files=[path])
                self.assertTrue(expected_partitions.issubset(set(selected_partitions(scope))))

    def test_cross_app_shared_test_modules_select_all_consuming_partitions(self):
        # Shared support migrated into aidash-server-test-support triggers full CI.
        clock_scope = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/120/merge",
            base_ref="develop/0.1.0",
            changed_files=["crates/aidash-server-test-support/src/federation_clock.rs"],
        )
        self.assertEqual(clock_scope["mode"], "full")
        self.assertTrue(
            {"server-unit", "execution", "persistence", "identity", "federation"}.issubset(
                set(selected_partitions(clock_scope))
            )
        )

        # provider_fixtures.rs is imported via #[path = "..."] by registry (collaboration)
        # and federation/remote/tests/outbound_discovery.rs (federation).
        provider_scope = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/120/merge",
            base_ref="develop/0.1.0",
            changed_files=["server/src/apps/execution/tests/provider_fixtures.rs"],
        )
        self.assertEqual(provider_scope["mode"], "scoped")
        provider_partitions = set(selected_partitions(provider_scope))
        self.assertTrue(
            {"server-unit", "execution", "persistence", "collaboration", "federation"}.issubset(provider_partitions),
            provider_partitions,
        )

        # identity/tests/deployment.rs is imported via #[path = "..."] by execution/tests/startup_suite.rs (persistence).
        deploy_scope = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/120/merge",
            base_ref="develop/0.1.0",
            changed_files=["server/src/apps/identity/tests/deployment.rs"],
        )
        self.assertEqual(deploy_scope["mode"], "scoped")
        self.assertTrue(
            {"server-unit", "identity", "execution", "persistence"}.issubset(
                set(selected_partitions(deploy_scope))
            )
        )

        # run_fixtures.rs is imported via #[path = "..."] by collections and drives tests (collaboration).
        run_fix_scope = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/121/merge",
            base_ref="develop/0.1.0",
            changed_files=["server/src/apps/execution/tests/run_fixtures.rs"],
        )
        self.assertIn("collaboration", selected_partitions(run_fix_scope))

        # Media fixture included via include_bytes! into identity and workspaces tests.
        media_scope = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/122/merge",
            base_ref="develop/0.1.0",
            changed_files=["server/src/apps/execution/tests/support/media/pixel.png"],
        )
        media_partitions = set(selected_partitions(media_scope))
        self.assertTrue({"identity", "collaboration", "execution", "persistence"}.issubset(media_partitions))

    def test_detect_changed_files_disables_rename_detection_for_r100_moves(self):
        git_cmd = ["git", "-c", "user.name=Test", "-c", "user.email=test@example.com"]
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            repo.mkdir()
            subprocess.check_call([*git_cmd, "init", "-q", "-b", "develop/0.1.0"], cwd=repo)
            (repo / "server" / "src").mkdir(parents=True)
            (repo / "docs").mkdir(parents=True)
            (repo / "server" / "src" / "lib.rs").write_text("pub fn core_gate() -> u32 { 42 }\n" * 20)
            (repo / "docs" / "guide.md").write_text("# Guide\n\nExact unchanged doc content.\n" * 20)
            subprocess.check_call([*git_cmd, "add", "-A"], cwd=repo)
            subprocess.check_call([*git_cmd, "commit", "-q", "-m", "base"], cwd=repo)
            base_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, text=True).strip()

            # 1. R100 shared-core -> docs rename: must report BOTH paths and select full CI.
            subprocess.check_call([*git_cmd, "checkout", "-q", "-b", "core-to-docs", base_sha], cwd=repo)
            subprocess.check_call([*git_cmd, "mv", "server/src/lib.rs", "docs/moved-lib.md"], cwd=repo)
            subprocess.check_call([*git_cmd, "commit", "-q", "-m", "move core to docs"], cwd=repo)
            c2d_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, text=True).strip()
            c2d_files = ci_scope.detect_changed_files(base_sha, c2d_sha, cwd=repo)
            self.assertEqual(set(c2d_files), {"server/src/lib.rs", "docs/moved-lib.md"})
            c2d_scope = ci_scope.compute_scope(
                event_name="pull_request",
                ref="refs/pull/130/merge",
                base_ref="develop/0.1.0",
                changed_files=c2d_files,
            )
            self.assertEqual(c2d_scope["mode"], "full")

            # 2. R100 docs -> shared-core rename: must select full CI.
            subprocess.check_call([*git_cmd, "checkout", "-q", "-b", "docs-to-core", base_sha], cwd=repo)
            subprocess.check_call([*git_cmd, "mv", "docs/guide.md", "server/src/moved_core.rs"], cwd=repo)
            subprocess.check_call([*git_cmd, "commit", "-q", "-m", "move docs to core"], cwd=repo)
            d2c_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, text=True).strip()
            d2c_files = ci_scope.detect_changed_files(base_sha, d2c_sha, cwd=repo)
            self.assertEqual(set(d2c_files), {"docs/guide.md", "server/src/moved_core.rs"})
            d2c_scope = ci_scope.compute_scope(
                event_name="pull_request",
                ref="refs/pull/131/merge",
                base_ref="develop/0.1.0",
                changed_files=d2c_files,
            )
            self.assertEqual(d2c_scope["mode"], "full")

            # 3. R100 docs -> docs rename: remains scoped docs-only.
            subprocess.check_call([*git_cmd, "checkout", "-q", "-b", "docs-to-docs", base_sha], cwd=repo)
            subprocess.check_call([*git_cmd, "mv", "docs/guide.md", "docs/renamed-guide.md"], cwd=repo)
            subprocess.check_call([*git_cmd, "commit", "-q", "-m", "rename doc"], cwd=repo)
            d2d_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, text=True).strip()
            d2d_files = ci_scope.detect_changed_files(base_sha, d2d_sha, cwd=repo)
            self.assertEqual(set(d2d_files), {"docs/guide.md", "docs/renamed-guide.md"})
            d2d_scope = ci_scope.compute_scope(
                event_name="pull_request",
                ref="refs/pull/132/merge",
                base_ref="develop/0.1.0",
                changed_files=d2d_files,
            )
            self.assertEqual(d2d_scope["mode"], "scoped")
            self.assertEqual(json.loads(d2d_scope["required_jobs"]), ["lint", "licensing"])

            # 4. Two-dot fallback (orphan head without common merge-base) also disables rename detection.
            subprocess.check_call([*git_cmd, "checkout", "-q", "--orphan", "orphan-core-to-docs"], cwd=repo)
            subprocess.check_call([*git_cmd, "rm", "-rf", "-q", "."], cwd=repo)
            (repo / "docs").mkdir(parents=True)
            (repo / "docs" / "moved-lib.md").write_text("pub fn core_gate() -> u32 { 42 }\n" * 20)
            (repo / "docs" / "guide.md").write_text("# Guide\n\nExact unchanged doc content.\n" * 20)
            subprocess.check_call([*git_cmd, "add", "-A"], cwd=repo)
            subprocess.check_call([*git_cmd, "commit", "-q", "-m", "orphan move"], cwd=repo)
            orphan_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, text=True).strip()
            orphan_files = ci_scope.detect_changed_files(base_sha, orphan_sha, cwd=repo)
            self.assertEqual(set(orphan_files), {"server/src/lib.rs", "docs/moved-lib.md"})

    def test_shared_core_or_missing_file_list_fails_closed_to_full(self):
        for files in (
            None,
            [],
            ["crates/aidash-domain/src/lib.rs"],
            ["server/src/database/locks.rs"],
            ["Cargo.lock"],
            ["scripts/static_checks.py"],
            ["unknown-new-root/file.txt"],
        ):
            with self.subTest(files=files):
                out = ci_scope.compute_scope(
                    event_name="pull_request",
                    ref="refs/pull/106/merge",
                    base_ref="develop/0.1.0",
                    head_ref="feat/core",
                    changed_files=files,
                )
                self.assertEqual(out["mode"], "full")
                self.assertEqual(out["with_coverage"], "true")


if __name__ == "__main__":
    unittest.main()
