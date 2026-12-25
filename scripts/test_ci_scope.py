"""Unit tests for scripts/ci_scope.py (ADR 0263)."""

import importlib.util
import json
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
            changed_files=["docs/adr/0263-x.md"],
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

    def test_docs_only_pr_skips_heavy_jobs(self):
        out = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/99/merge",
            base_ref="develop/0.1.0",
            head_ref="docs/note",
            changed_files=["docs/adr/0263-example.md", "README.md"],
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

    def test_web_runner_and_enterprise_paths_isolate_subsystems(self):
        web = ci_scope.compute_scope(
            event_name="pull_request",
            ref="refs/pull/103/merge",
            base_ref="develop/0.1.0",
            head_ref="fix/ui",
            changed_files=["web/src/App.tsx"],
        )
        self.assertEqual(web["mode"], "scoped")
        self.assertEqual(set(json.loads(web["required_jobs"])), {"lint", "licensing", "build-server-release", "collaboration-ui", "browser"})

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
