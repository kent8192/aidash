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
        self.assertEqual(json.loads(out["rust_partitions"]), list(ci_scope.ALL_PARTITIONS))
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
        self.assertTrue(json.loads(out["rust_partitions"]))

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
        self.assertEqual(json.loads(out["rust_partitions"]), ["server-unit", "identity"])
        req = set(json.loads(out["required_jobs"]))
        self.assertTrue({"lint", "licensing", "rust-lint", "build-rust-tests", "rust-tests", "build-server-release", "bruno"}.issubset(req))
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
        self.assertEqual(json.loads(mig["rust_partitions"]), ["server-unit", "persistence", "knowledge-marketplace"])

        cap = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/102/merge",
            base_ref="develop/0.1.0",
            head_ref="fix/cap",
            changed_files=["server/src/apps/execution/capabilities/tests/core_capabilities.rs"],
        )
        self.assertEqual(cap["mode"], "scoped")
        self.assertIn("isolated-runner", json.loads(cap["required_jobs"]))
        self.assertEqual(json.loads(cap["rust_partitions"]), ["server-unit", "execution"])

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
        self.assertEqual(target_partitions["persistence"], "persistence")
        self.assertIn("persistence", partitioner["command_arguments"](metadata, inventory, "persistence"))
        for target in targets:
            path = "server/" + target["path"]
            with self.subTest(path=path, target=target["name"]):
                scope = ci_scope.compute_scope(event_name="pull_request", ref="refs/pull/1/merge",
                                               base_ref="develop/0.1.0", changed_files=[path])
                self.assertIn(target_partitions[target["name"]], json.loads(scope["rust_partitions"]))
        # Every consolidated server/src/apps/** module must also select its owning partition.
        manifest_map = partitioner["manifest_test_partitions"](root)
        for path, expected_partitions in sorted(manifest_map.items()):
            with self.subTest(manifest_path=path):
                scope = ci_scope.compute_scope(event_name="pull_request", ref="refs/pull/1/merge",
                                               base_ref="develop/0.1.0", changed_files=[path])
                self.assertTrue(expected_partitions.issubset(set(json.loads(scope["rust_partitions"]))))

    def test_scope_cli_selects_persistence_for_startup_suite(self):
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
            files.write_text("server/src/apps/execution/tests/startup_suite.rs\n")
            output = subprocess.check_output(
                [sys.executable, root / "scripts/ci_scope.py", "--files-file", files,
                 "--github-output", ""], text=True,
                env={**os.environ, "GITHUB_EVENT_NAME": "pull_request", "GITHUB_REF": "refs/pull/1/merge",
                     "GITHUB_BASE_REF": "develop/0.1.0", "PR_DRAFT": "false", "PR_ACTION": "opened"},
            )
            scope = dict(line.split("=", 1) for line in output.splitlines())
            self.assertEqual(scope["mode"], "scoped")
            selected_partitions = json.loads(scope["rust_partitions"])
            self.assertIn("persistence", selected_partitions)
            self.assertEqual(scope["run_rust_tests"], "true")
            # Feed selected partitions into the actual test partition argument builder
            # and verify the consolidated `persistence` target (which includes
            # `startup_suite.rs` via `#[path]`) is scheduled for execution.
            executed_args = [
                arg
                for part in selected_partitions
                for arg in partitioner["command_arguments"](metadata, inv, part)
            ]
            self.assertIn("persistence", executed_args)
            self.assertIn(
                '#[path = "../src/apps/execution/tests/startup_suite.rs"]',
                (root / "server/tests/persistence.rs").read_text(),
            )

    def test_cross_app_shared_test_modules_select_all_consuming_partitions(self):
        # Shared support migrated into aidash-server-test-support triggers full CI.
        shared_scope = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/120/merge",
            base_ref="develop/0.1.0",
            changed_files=["crates/aidash-server-test-support/src/fixtures.rs"],
        )
        self.assertEqual(shared_scope["mode"], "full")
        self.assertEqual(json.loads(shared_scope["rust_partitions"]), list(ci_scope.ALL_PARTITIONS))

        # Registry tests in the collaboration partition also import provider_fixtures.rs.
        provider_scope = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/120/merge",
            base_ref="develop/0.1.0",
            changed_files=["server/src/apps/execution/tests/provider_fixtures.rs"],
        )
        self.assertEqual(provider_scope["mode"], "scoped")
        provider_partitions = set(json.loads(provider_scope["rust_partitions"]))
        self.assertTrue(
            {"server-unit", "execution", "persistence", "collaboration"}.issubset(provider_partitions),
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
                set(json.loads(deploy_scope["rust_partitions"]))
            )
        )

        # run_fixtures.rs is imported via #[path = "..."] by collections and drives tests (collaboration).
        run_fix_scope = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/121/merge",
            base_ref="develop/0.1.0",
            changed_files=["server/src/apps/execution/tests/run_fixtures.rs"],
        )
        self.assertIn("collaboration", json.loads(run_fix_scope["rust_partitions"]))

        # Media fixture included via include_bytes! into identity and workspaces tests.
        media_scope = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/122/merge",
            base_ref="develop/0.1.0",
            changed_files=["server/src/apps/execution/tests/support/media/pixel.png"],
        )
        media_partitions = set(json.loads(media_scope["rust_partitions"]))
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

    def test_execution_production_and_shared_test_support_select_persistence(self):
        for path in (
            "server/src/apps/execution/repositories/capability_objects.rs",
            "crates/aidash-server-test-support/src/fixtures.rs",
            "server/src/apps/execution/tests/support/worker_process.rs",
            "server/src/apps/execution/tests/postgres/typed_state.rs",
            "server/src/apps/execution/tests/gateway_row_locks.rs",
        ):
            with self.subTest(path=path):
                scope = ci_scope.compute_scope(event_name="pull_request", ref="refs/pull/1/merge",
                                               base_ref="develop/0.1.0", changed_files=[path])
                self.assertIn("persistence", json.loads(scope["rust_partitions"]))

    def test_file_reservation_repeat_trigger_files_require_isolated_runner(self):
        root = Path(__file__).resolve().parents[1]
        ci_text = (root / ".github/workflows/ci.yml").read_text()
        import re
        diff_match = re.search(
            r"if git diff --quiet HEAD\^1 HEAD -- ([^\n;]+);",
            ci_text,
        )
        self.assertIsNotNone(diff_match, "Expected the file reservation git diff guard in ci.yml")
        workflow_paths = diff_match.group(1).split()
        self.assertEqual(set(workflow_paths), set(ci_scope.ISOLATED_RUNNER_REPEAT_PATHS))

        git_cmd = ["git", "-c", "user.name=Test", "-c", "user.email=test@example.com"]
        for path in sorted(ci_scope.ISOLATED_RUNNER_REPEAT_PATHS):
            with self.subTest(path=path), tempfile.TemporaryDirectory() as tmp:
                scope = ci_scope.compute_scope(
                    event_name="pull_request",
                    ref="refs/pull/1/merge",
                    base_ref="develop/0.1.0",
                    changed_files=[path],
                )
                self.assertEqual(scope["run_isolated_runner"], "true")
                self.assertIn("isolated-runner", json.loads(scope["required_jobs"]))

                # Execute ci.yml's actual git diff guard on a commit changing only this path.
                repo = Path(tmp) / "repo"
                repo.mkdir()
                subprocess.check_call([*git_cmd, "init", "-q"], cwd=repo)
                target = repo / path
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_text("// base\n")
                subprocess.check_call([*git_cmd, "add", "-A"], cwd=repo)
                subprocess.check_call([*git_cmd, "commit", "-q", "-m", "base"], cwd=repo)
                target.write_text("// modified\n")
                subprocess.check_call([*git_cmd, "add", "-A"], cwd=repo)
                subprocess.check_call([*git_cmd, "commit", "-q", "-m", "edit"], cwd=repo)
                guard_proc = subprocess.run(
                    ["bash", "-euo", "pipefail", "-c",
                     f"if git diff --quiet HEAD^1 HEAD -- {' '.join(workflow_paths)}; then echo SKIP; else echo EXECUTE_REPEAT; fi"],
                    cwd=repo,
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(guard_proc.returncode, 0, guard_proc.stderr)
                self.assertEqual(guard_proc.stdout.strip(), "EXECUTE_REPEAT")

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

    def test_browser_time_zone_fixture_runs_domain_foundation_tests(self):
        root = Path(__file__).resolve().parents[1]
        consumer = root / "crates/aidash-domain/src/setting_requests/tests.rs"
        fixture = "web/src/collaboration/setting-time-zones.txt"
        self.assertIn('include_str!("../../../../' + fixture + '")', consumer.read_text())

        # Exercise the workflow entry point with a real Git diff changing exactly
        # the fixture included by the domain test, not a mocked path list.
        git_cmd = ["git", "-c", "user.name=Test", "-c", "user.email=test@example.com"]
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            subprocess.check_call([*git_cmd, "init", "-q"], cwd=repo)
            target = repo / fixture
            target.parent.mkdir(parents=True)
            target.write_bytes((root / fixture).read_bytes())
            subprocess.check_call([*git_cmd, "add", "-A"], cwd=repo)
            subprocess.check_call([*git_cmd, "commit", "-q", "-m", "base"], cwd=repo)
            base = subprocess.check_output([*git_cmd, "rev-parse", "HEAD"], cwd=repo, text=True).strip()
            with target.open("a") as file:
                file.write("Invalid/TimeZone\n")
            subprocess.check_call([*git_cmd, "add", "-A"], cwd=repo)
            subprocess.check_call([*git_cmd, "commit", "-q", "-m", "edit"], cwd=repo)
            head = subprocess.check_output([*git_cmd, "rev-parse", "HEAD"], cwd=repo, text=True).strip()
            self.assertEqual(ci_scope.detect_changed_files(base, head, cwd=repo), [fixture])
            output = subprocess.check_output(
                [sys.executable, root / "scripts/ci_scope.py", "--github-output", ""],
                env={**os.environ, "GITHUB_EVENT_NAME": "pull_request", "GITHUB_REF": "refs/pull/1/merge",
                     "GITHUB_BASE_REF": "develop/0.1.0", "PR_DRAFT": "false", "PR_ACTION": "synchronize",
                     "PR_BASE_SHA": base, "PR_HEAD_SHA": head},
                cwd=repo, text=True,
            )

        scope = dict(line.split("=", 1) for line in output.splitlines())
        self.assertEqual(scope["mode"], "scoped")
        self.assertEqual(scope["rust_partitions_csv"], ",foundation,")
        self.assertEqual(scope["run_build_test_postgres"], "false")
        self.assertEqual(json.loads(scope["rust_partitions"]), ["foundation"])
        self.assertEqual(scope["run_build_rust_tests"], "true")
        self.assertEqual(scope["run_rust_tests"], "true")
        self.assertEqual(scope["with_coverage"], "false")
        self.assertEqual(
            set(json.loads(scope["required_jobs"])),
            {"lint", "licensing", "rust-lint", "build-server-release", "build-rust-tests",
             "rust-tests", "collaboration-ui", "browser", "enterprise-web"},
        )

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
