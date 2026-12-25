"""Verify CI Success aggregate rules and ADR 0264 workflow invariants."""
import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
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
    def test_guard_is_cancellable_and_never_skips_lightweight_runs(self):
        # always() stays true after cancellation; skipping CI Success counts as
        # passing in GitHub Rulesets, so lightweight runs MUST run and fail.
        guard_line = re.search(r"^    if:\s*(.+)$", JOB, re.MULTILINE)
        self.assertIsNotNone(guard_line, "Expected single-line !cancelled() guard on success job")
        self.assertEqual(guard_line.group(1).strip(), "${{ !cancelled() }}")
        self.assertNotIn("always()", guard_line.group(1))

    def test_lightweight_mode_fails_ci_success_explicitly(self):
        completed = run_aggregate(
            {"lint": "success", "rust-tests": "skipped"},
            mode="lightweight",
            required_jobs=["lint"],
        )
        self.assertNotEqual(completed.returncode, 0)
        self.assertIn("Lightweight PR checks ran", completed.stderr)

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

        missing = run_aggregate(
            {"lint": "success", "licensing": "skipped", "rust-tests": "skipped"},
            mode="scoped",
            required_jobs=["lint", "licensing"],
        )
        self.assertNotEqual(missing.returncode, 0)

        extra = run_aggregate(
            {"lint": "success", "licensing": "success", "rust-tests": "success"},
            mode="scoped",
            required_jobs=["lint", "licensing"],
        )
        self.assertNotEqual(extra.returncode, 0)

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

    def test_pr_workflows_key_concurrency_by_pr_number_and_omit_edited_closed(self):
        for name, expected_prefix in (("ci.yml", "ci-pr-{0}"), ("desktop.yml", "desktop-pr-{0}")):
            text = (WORKFLOWS / name).read_text()
            self.assertIn("types: [opened, synchronize, reopened, ready_for_review]", text, name)
            self.assertIn(f"format('{expected_prefix}', github.event.pull_request.number)", text, name)
            self.assertIn("cancel-in-progress: true", text, name)

    def test_pr_lifecycle_workflow_cancels_closed_and_retargeted_prs_without_required_check(self):
        lifecycle = (WORKFLOWS / "pr-lifecycle.yml").read_text()
        self.assertIn("types: [closed, edited]", lifecycle)
        self.assertIn("github.event.changes.base != null", lifecycle)
        non_comments = "\n".join(line for line in lifecycle.splitlines() if not line.lstrip().startswith("#"))
        self.assertNotIn("CI Success", non_comments)
        self.assertNotIn("actions/checkout", non_comments)
        self.assertIn('target_workflows = {"CI", "Desktop"}', lifecycle)

        # Execute the actual cancellation script from pr-lifecycle.yml against a
        # fake gh binary: merged PR #42 must cancel only PR #42's CI/Desktop runs
        # and leave a running Release CI and another PR's CI untouched.
        script = textwrap.dedent(re.search(r"<<'PY'\n(.*?)\n\s*PY\n", lifecycle, re.DOTALL).group(1))
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            cancelled_log = tmp_path / "cancelled.json"
            cancelled_log.write_text("[]")
            runs = [
                {"id": 1001, "name": "CI", "event": "pull_request", "status": "queued",
                 "head_repository": {"id": 99}, "pull_requests": [{"number": 42, "head": {"repo": {"id": 99}}}]},
                {"id": 1002, "name": "Desktop", "event": "pull_request", "status": "in_progress",
                 "head_repository": {"id": 99}, "pull_requests": [{"number": 42, "head": {"repo": {"id": 99}}}]},
                {"id": 1003, "name": "Release CI", "event": "push", "status": "in_progress",
                 "head_repository": {"id": 99}, "pull_requests": []},
                {"id": 1004, "name": "CI", "event": "pull_request", "status": "queued",
                 "head_repository": {"id": 99}, "pull_requests": [{"number": 43, "head": {"repo": {"id": 99}}}]},
            ]
            runs_file = tmp_path / "runs.json"
            runs_file.write_text(json.dumps(runs))
            gh = tmp_path / "gh"
            gh.write_text(r"""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
args = sys.argv[1:]
if "--method" in args and "POST" in args:
    rid = int(args[-1].split("/runs/")[1].split("/cancel")[0])
    p = Path(os.environ["CANCELLED_LOG"])
    items = json.loads(p.read_text())
    items.append(rid)
    p.write_text(json.dumps(items))
    print("{}")
else:
    status = args[-1].split("status=")[1].split("&")[0]
    runs = [r for r in json.loads(Path(os.environ["RUNS_FILE"]).read_text()) if r["status"] == status]
    print(json.dumps({"workflow_runs": runs}))
""")
            gh.chmod(0o755)
            env = {
                **os.environ,
                "PATH": f"{tmp_path}{os.pathsep}{os.environ['PATH']}",
                "REPO": "kent8192/aidash",
                "PR_NUMBER": "42",
                "HEAD_REPO_ID": "99",
                "PR_ACTION": "closed",
                "RUNS_FILE": str(runs_file),
                "CANCELLED_LOG": str(cancelled_log),
            }
            proc = subprocess.run([sys.executable, "-c", script], env=env, capture_output=True, text=True)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(sorted(json.loads(cancelled_log.read_text())), [1001, 1002])

    def test_server_build_jobs_enforce_swap_serial_codegen_and_durable_artifacts(self):
        for name in ("ci.yml", "desktop.yml", "rust-partition.yml"):
            text = (WORKFLOWS / name).read_text()
            self.assertIn("setup-ci-swap.sh", text, name)
            self.assertIn('CARGO_BUILD_JOBS: "1"', text, name)
        self.assertNotIn("retention-days: 1", CI_TEXT)
        self.assertIn("restore-server-release.sh", CI_TEXT)
        self.assertIn("restore-rust-partition.sh", (WORKFLOWS / "rust-partition.yml").read_text())

    def test_all_external_action_pins_use_full_40_hex_commit_shas(self):
        for path in sorted(WORKFLOWS.glob("*.yml")):
            text = path.read_text()
            for match in re.finditer(r"uses:\s*([^\s#]+)", text):
                ref = match.group(1)
                if ref.startswith("./"):
                    continue
                self.assertIn("@", ref, f"{path.name}: {ref}")
                sha = ref.split("@", 1)[1]
                self.assertRegex(sha, r"^[0-9a-f]{40}$", f"{path.name}: invalid pinned SHA in {ref}")

    def test_deployment_notifications_isolates_manual_dispatch_and_gcp_production_keeps_none(self):
        notif = (WORKFLOWS / "deployment-notifications.yml").read_text()
        self.assertIn("github.event_name == 'workflow_dispatch'", notif)
        self.assertIn("deployment-notifications-manual-{0}", notif)
        self.assertIn("'deployment-notifications'", notif)
        self.assertIn("cancel-in-progress: false", notif)
        prod = (WORKFLOWS / "gcp-production.yml").read_text()
        self.assertNotIn("\nconcurrency:\n", prod)


if __name__ == "__main__":
    unittest.main()
