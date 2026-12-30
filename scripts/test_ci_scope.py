"""Unit tests for scripts/ci_scope.py (ADR 0264)."""

import importlib.util
import json
import os
import runpy
import subprocess
import sys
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
    def test_release_and_main_modes_stay_authoritative(self):
        main_out = ci_scope.compute_scope(event_name="push", ref="refs/heads/main")
        self.assertEqual(main_out["mode"], "main")
        self.assertEqual(json.loads(main_out["required_jobs"]), [])

        rel_out = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/1/merge",
            base_ref="main",
            head_ref="release/20261225T000000Z-abcdef012345",
            changed_files=["docs/README.md"],
        )
        self.assertEqual(rel_out["mode"], "release")
        self.assertEqual(json.loads(rel_out["required_jobs"]), [])

    def test_closed_and_body_only_edit_are_noop(self):
        closed = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/42/merge",
            base_ref="develop/0.1.0",
            head_ref="feat/x",
            pr_action="closed",
            changed_files=["server/src/lib.rs"],
        )
        self.assertEqual(closed["mode"], "noop")

        body_edit = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/42/merge",
            base_ref="develop/0.1.0",
            head_ref="feat/x",
            pr_action="edited",
            pr_base_changed=False,
            changed_files=["server/src/lib.rs"],
        )
        self.assertEqual(body_edit["mode"], "noop")

        base_edit = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/42/merge",
            base_ref="develop/0.1.0",
            head_ref="feat/x",
            pr_action="edited",
            pr_base_changed=True,
            changed_files=["docs/adr/0264-x.md"],
        )
        self.assertEqual(base_edit["mode"], "scoped")

    def test_draft_and_stacked_prs_are_lightweight(self):
        draft = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/42/merge",
            base_ref="develop/0.1.0",
            head_ref="feat/x",
            pr_draft=True,
            changed_files=["server/src/lib.rs"],
        )
        self.assertEqual(draft["mode"], "lightweight")
        self.assertEqual(json.loads(draft["required_jobs"]), ["lint"])

        stacked = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/43/merge",
            base_ref="feat/parent-branch",
            head_ref="feat/child-branch",
            pr_draft=False,
            changed_files=["server/src/lib.rs"],
        )
        self.assertEqual(stacked["mode"], "lightweight")
        self.assertEqual(json.loads(stacked["required_jobs"]), ["lint"])

    def test_release_ci_workflow_call_runs_full_with_coverage(self):
        out = ci_scope.compute_scope(
            event_name="workflow_call",
            ref="refs/heads/develop/0.1.0",
            develop_desktop_ci=True,
        )
        self.assertEqual(out["mode"], "full")
        self.assertEqual(out["with_coverage"], "true")
        self.assertEqual(selected_partitions(out), list(ci_scope.ALL_PARTITIONS))
        self.assertIn("desktop", json.loads(out["required_jobs"]))
        self.assertIn("build-test-postgres", json.loads(out["required_jobs"]))
        self.assertEqual(out["run_build_test_postgres"], "true")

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
        self.assertEqual(selected_partitions(out), ["server-unit", "execution"])
        req = set(json.loads(out["required_jobs"]))
        self.assertTrue({"lint", "licensing", "rust-lint", "rust-tests", "build-server-release", "bruno"}.issubset(req))
        self.assertIn("build-test-postgres", req)
        self.assertEqual(out["run_build_test_postgres"], "true")
        self.assertNotIn("rust-coverage", req)
        self.assertNotIn("isolated-runner", req)
        self.assertNotIn("enterprise", req)

    def test_migration_and_capabilities_paths_add_required_targets(self):
        mig = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/101/merge",
            base_ref="develop/0.1.0",
            head_ref="feat/mig",
            changed_files=["server/migrations/knowledge/0090_new.rs"],
        )
        self.assertEqual(mig["mode"], "scoped")
        self.assertEqual(selected_partitions(mig), ["server-unit", "execution"])

        cap = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/102/merge",
            base_ref="develop/0.1.0",
            head_ref="fix/cap",
            changed_files=["server/src/apps/execution/capabilities/tests/core_capabilities.rs"],
        )
        self.assertEqual(cap["mode"], "scoped")
        self.assertIn("isolated-runner", json.loads(cap["required_jobs"]))
        self.assertEqual(selected_partitions(cap), ["server-unit", "execution"])

    def test_workspace_and_execution_changes_run_task_acceptance(self):
        for app in ("workspaces", "execution"):
            for filename, expected in (("services/tasks.rs", True), ("tests/tasks.rs", False)):
                with self.subTest(app=app, filename=filename):
                    scope = ci_scope.compute_scope(
                        event_name="pull_request",
                        ref="refs/pull/1/merge",
                        base_ref="develop/0.1.0",
                        changed_files=[f"server/src/apps/{app}/{filename}"],
                    )
                    self.assertEqual(scope["mode"], "scoped")
                    self.assertEqual(scope["run_acceptance"], str(expected).lower())
                    self.assertEqual("acceptance" in json.loads(scope["required_jobs"]), expected)
                    if expected:
                        self.assertEqual(scope["run_build_server_release"], "true")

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
        self.assertEqual(target_partitions["workspace"], "execution")
        self.assertIn("workspace", partitioner["command_arguments"](metadata, inventory, "execution"))
        for target in targets:
            path = "server/" + target["path"]
            with self.subTest(path=path, target=target["name"]):
                scope = ci_scope.compute_scope(event_name="pull_request", ref="refs/pull/1/merge",
                                               base_ref="develop/0.1.0", changed_files=[path])
                self.assertIn(target_partitions[target["name"]], selected_partitions(scope))
        # Every consolidated server/src/** module must also select its owning partition.
        manifest_map = partitioner["manifest_test_partitions"](root)
        for path, expected_partitions in sorted(manifest_map.items()):
            with self.subTest(manifest_path=path):
                scope = ci_scope.compute_scope(event_name="pull_request", ref="refs/pull/1/merge",
                                               base_ref="develop/0.1.0", changed_files=[path])
                self.assertTrue(expected_partitions.issubset(set(selected_partitions(scope))))

    def test_scope_cli_selects_execution_for_workspace_suite(self):
        root = Path(__file__).resolve().parents[1]
        partitioner = runpy.run_path(str(root / "scripts/rust-test-partitions.py"))
        manifest = tomllib.loads((root / "server/Cargo.toml").read_text())
        metadata = {
            "workspace_members": ["aidash-server", "foundation"],
            "packages": [
                {
                    "id": "aidash-server",
                    "name": "aidash-server",
                    "targets": [
                        {"name": "aidash_server", "kind": ["lib"], "test": True},
                        *(
                            {
                                "name": target["name"],
                                "kind": ["test"],
                                "test": True,
                                "src_path": str(root / "server" / target["path"]),
                            }
                            for target in manifest["test"]
                        ),
                    ],
                },
                {
                    "id": "foundation",
                    "name": "aidash-foundation",
                    "targets": [{"name": "aidash_foundation", "kind": ["lib"], "test": True}],
                },
            ],
        }
        inv = partitioner["inventory"](metadata, root)
        with tempfile.TemporaryDirectory() as temporary:
            files = Path(temporary) / "changed.txt"
            files.write_text("server/src/apps/execution/repositories/scope_egress.rs\n")
            output = subprocess.check_output(
                [sys.executable, root / "scripts/ci_scope.py", "--files-file", files,
                 "--github-output", ""], text=True,
                env={**os.environ, "GITHUB_EVENT_NAME": "pull_request", "GITHUB_REF": "refs/pull/1/merge",
                     "GITHUB_BASE_REF": "develop/0.1.0", "PR_DRAFT": "false", "PR_ACTION": "opened"},
            )
            scope = dict(line.split("=", 1) for line in output.splitlines())
            self.assertEqual(scope["mode"], "scoped")
            partitions = selected_partitions(scope)
            self.assertIn("execution", partitions)
            self.assertEqual(scope["run_rust_tests"], "true")
            executed_args = [
                arg
                for part in partitions
                for arg in partitioner["command_arguments"](metadata, inv, part)
            ]
            self.assertIn("workspace", executed_args)

    def test_cross_app_shared_test_modules_select_all_consuming_partitions(self):
        # Shared support migrated into aidash-server-test-support triggers full CI.
        shared_scope = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/120/merge",
            base_ref="develop/0.1.0",
            changed_files=["crates/aidash-server-test-support/src/lib.rs"],
        )
        self.assertEqual(shared_scope["mode"], "full")
        self.assertEqual(selected_partitions(shared_scope), list(ci_scope.ALL_PARTITIONS))

        egress_scope = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/120/merge",
            base_ref="develop/0.1.0",
            changed_files=["server/src/apps/execution/repositories/scope_egress/own_task.rs"],
        )
        self.assertEqual(egress_scope["mode"], "scoped")
        self.assertEqual(set(selected_partitions(egress_scope)), {"server-unit", "execution"})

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

    def test_execution_production_and_shared_test_support_select_execution(self):
        for path in (
            "server/src/apps/execution/repositories/scope_egress.rs",
            "crates/aidash-server-test-support/src/lib.rs",
            "server/src/http/workspaces.rs",
        ):
            with self.subTest(path=path):
                scope = ci_scope.compute_scope(event_name="pull_request", ref="refs/pull/1/merge",
                                               base_ref="develop/0.1.0", changed_files=[path])
                self.assertIn("execution", selected_partitions(scope))

    def test_leading_dot_files_and_workflows_preserve_dots_when_normalized(self):
        for path in (".gitignore", "./.gitignore"):
            with self.subTest(path=path):
                out = ci_scope.compute_scope(
                    event_name="pull_request",
                    ref="refs/pull/107/merge",
                    base_ref="develop/0.1.0",
                    changed_files=[path],
                )
                self.assertEqual(out["mode"], "scoped")
                self.assertEqual(json.loads(out["required_jobs"]), ["lint", "licensing"])

        for path in (
            ".github/workflows/deployment-notifications.yml",
            "./.github/workflows/deployment-notifications.yml",
        ):
            with self.subTest(path=path):
                out = ci_scope.compute_scope(
                    event_name="pull_request",
                    ref="refs/pull/108/merge",
                    base_ref="develop/0.1.0",
                    changed_files=[path],
                )
                self.assertEqual(out["mode"], "scoped")
                self.assertEqual(
                    set(json.loads(out["required_jobs"])),
                    {"lint", "licensing", "gcp-infrastructure", "infrastructure-tests"},
                )

        lifecycle = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/109/merge",
            base_ref="develop/0.1.0",
            changed_files=[".github/workflows/pr-lifecycle.yml"],
        )
        self.assertEqual(lifecycle["mode"], "scoped")
        self.assertEqual(
            set(json.loads(lifecycle["required_jobs"])),
            {"lint", "licensing", "infrastructure-tests"},
        )

    def test_web_runner_and_enterprise_paths_isolate_subsystems(self):
        web = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/103/merge",
            base_ref="develop/0.1.0",
            head_ref="fix/ui",
            changed_files=["web/src/App.tsx"],
        )
        self.assertEqual(web["mode"], "scoped")
        self.assertEqual(
            set(json.loads(web["required_jobs"])),
            {"lint", "licensing", "build-server-release", "collaboration-ui", "browser", "enterprise-web"},
        )

        runner = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/104/merge",
            base_ref="develop/0.1.0",
            head_ref="fix/runner",
            changed_files=["runner/crates/aidash-runner/src/main.rs"],
        )
        self.assertEqual(runner["mode"], "scoped")
        self.assertEqual(set(json.loads(runner["required_jobs"])), {"lint", "licensing", "runner-rust", "isolated-runner", "infrastructure-tests"})

        gcp = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/105/merge",
            base_ref="develop/0.1.0",
            head_ref="fix/gcp",
            changed_files=["enterprise/infra/gcp/control/releases.py"],
        )
        self.assertEqual(gcp["mode"], "scoped")
        self.assertEqual(set(json.loads(gcp["required_jobs"])), {"lint", "licensing", "rust-lint", "gcp-infrastructure"})

        for path in ("enterprise/auth/src/lib.rs", "enterprise/marketplace/src/lib.rs", "enterprise/Cargo.lock"):
            with self.subTest(path=path):
                scope = ci_scope.compute_scope(
                    event_name="pull_request",
                    ref="refs/pull/106/merge",
                    base_ref="develop/0.1.0",
                    head_ref="fix/standalone",
                    changed_files=[path],
                )
                required = json.loads(scope["required_jobs"])
                for job in ("standalone-pages", "authentication-web", "marketplace-web", "standalone-services"):
                    self.assertIn(job, required)
                    self.assertEqual(scope["run_" + job.replace("-", "_")], "true")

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
