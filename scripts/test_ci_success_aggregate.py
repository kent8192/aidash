"""Verify CI Success aggregate rules and ADR 0263 workflow invariants."""
import importlib.util
import json
from pathlib import Path
import re
import subprocess
import sys
import textwrap
import unittest

ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = ROOT / ".github" / "workflows"
WORKFLOW = WORKFLOWS / "ci.yml"
# PyYAML is not guaranteed on runners, so read the job from its fixed layout.
CI_TEXT = WORKFLOW.read_text()
JOB = re.search(r"^  success:\n((?:    .*\n|\n)+)", CI_TEXT, re.MULTILINE).group(1)
SCRIPT = textwrap.dedent(re.search(r"<<'PY'\n(.*?)\n\s*PY\n", JOB, re.DOTALL).group(1))

_SCOPE_SPEC = importlib.util.spec_from_file_location("ci_scope", ROOT / "scripts" / "ci_scope.py")
ci_scope = importlib.util.module_from_spec(_SCOPE_SPEC)
_SCOPE_SPEC.loader.exec_module(ci_scope)


def run_aggregate(results, *, mode="full", required_jobs=None, develop_desktop_ci="true"):
    needs = {name: {"result": result, "outputs": {}} for name, result in results.items()}
    outputs = {"mode": mode}
    if required_jobs is not None:
        outputs["required_jobs"] = json.dumps(required_jobs)
    needs["scope"] = {"result": "success", "outputs": outputs}
    return subprocess.run(
        [sys.executable, "-I", "-c", SCRIPT],
        env={"NEEDS_JSON": json.dumps(needs), "DEVELOP_DESKTOP_CI": develop_desktop_ci},
        capture_output=True,
        text=True,
    )


class CancellableAggregateTests(unittest.TestCase):
    def test_guard_is_cancellable_and_skips_lightweight_or_noop_runs(self):
        # always() stays true after cancellation and keeps a superseded run queued.
        guard_match = re.search(r"^    if: >-\n((?:      .*\n)+)", JOB, re.MULTILINE)
        self.assertIsNotNone(guard_match, "Expected multiline if guard on success job")
        guard = " ".join(line.strip() for line in guard_match.group(1).splitlines())
        self.assertIn("!cancelled()", guard)
        self.assertNotIn("always()", guard)
        self.assertIn("needs.scope.outputs.mode != 'lightweight'", guard)
        self.assertIn("needs.scope.outputs.mode != 'noop'", guard)

    def test_every_successful_prerequisite_keeps_the_aggregate_green(self):
        completed = run_aggregate({"lint": "success", "rust-tests": "success"})
        self.assertEqual(completed.returncode, 0, completed.stderr)

    def test_any_unsuccessful_prerequisite_fails_the_aggregate(self):
        for result in ("failure", "cancelled", "skipped"):
            with self.subTest(result=result):
                completed = run_aggregate({"lint": "success", "rust-tests": result})
                self.assertNotEqual(completed.returncode, 0)
                self.assertIn(f"{{'rust-tests': '{result}'}}", completed.stderr)

    def test_scoped_mode_requires_exact_required_jobs_and_rejects_unplanned_skips(self):
        ok = run_aggregate(
            {"lint": "success", "licensing": "success", "rust-tests": "skipped"},
            mode="scoped",
            required_jobs=["lint", "licensing"],
        )
        self.assertEqual(ok.returncode, 0, ok.stderr)

        # A required job skipped must fail.
        missing = run_aggregate(
            {"lint": "success", "licensing": "skipped", "rust-tests": "skipped"},
            mode="scoped",
            required_jobs=["lint", "licensing"],
        )
        self.assertNotEqual(missing.returncode, 0)

        # An unexpected job running in scoped mode must also fail.
        extra = run_aggregate(
            {"lint": "success", "licensing": "success", "rust-tests": "success"},
            mode="scoped",
            required_jobs=["lint", "licensing"],
        )
        self.assertNotEqual(extra.returncode, 0)

        # Missing, empty, or unknown required_jobs must fail.
        for bad in (None, [], ["lint", "nonexistent"]):
            with self.subTest(bad=bad):
                res = run_aggregate({"lint": "success"}, mode="scoped", required_jobs=bad)
                self.assertNotEqual(res.returncode, 0)


class WorkflowInvariantsTests(unittest.TestCase):
    def test_ci_scope_full_jobs_match_ci_success_needs(self):
        needs_block = re.search(r"needs:\n\s*\[(.*?)\]", JOB, re.DOTALL).group(1)
        success_needs = [item.strip() for item in needs_block.split(",") if item.strip()]
        expected = ["scope", "desktop", *ci_scope.ALL_FULL_JOBS]
        self.assertEqual(set(success_needs), set(expected))

    def test_pr_workflows_cancel_on_close_and_isolate_body_only_edits(self):
        for name in ("ci.yml", "desktop.yml"):
            text = (WORKFLOWS / name).read_text()
            self.assertIn("types: [opened, synchronize, reopened, ready_for_review, edited, closed]", text, name)
            self.assertIn("github.event.changes.base == null", text, name)
            self.assertIn("cancel-in-progress: true", text, name)

    def test_server_build_jobs_enforce_swap_and_serial_codegen(self):
        for name in ("ci.yml", "desktop.yml", "rust-partition.yml"):
            text = (WORKFLOWS / name).read_text()
            self.assertIn("setup-ci-swap.sh", text, name)
            self.assertIn('CARGO_BUILD_JOBS: "1"', text, name)

    def test_deployment_notifications_has_non_cancelling_concurrency_and_gcp_production_keeps_none(self):
        notif = (WORKFLOWS / "deployment-notifications.yml").read_text()
        self.assertIn("group: deployment-notifications", notif)
        self.assertIn("cancel-in-progress: false", notif)
        prod = (WORKFLOWS / "gcp-production.yml").read_text()
        self.assertNotIn("\nconcurrency:\n", prod)


if __name__ == "__main__":
    unittest.main()
