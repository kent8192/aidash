"""Verify CI Success aggregate rules and ADR 0264 workflow invariants."""
import fnmatch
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

# Tests of local rigs and one-off tools. No workflow runs them; add new test files to ci.yml instead.
LOCAL_ONLY_TESTS = {
    "test_administrator_fixture.py",
    "test_capability_exposure.py",
    "test_compose_workloads.py",
    "test_context_recovery_optimizer.py",
    "test_home_ledger_drill.py",
    "test_migration_schema_test.py",
    "test_provider_tools_schema.py",
    "test_repair_build.py",
    "test_rig_monitor.py",
    "test_rig_preflight.py",
    "test_rig_report.py",
    "test_rig_routes.py",
    "test_stripe_sandbox_spike.py",
    "test_workload_rotation.py",
}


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
    def test_guard_is_cancellable_and_never_skips_lightweight_or_retarget_runs(self):
        # always() stays true after cancellation; skipping CI Success counts as
        # passing in GitHub Rulesets, so lightweight runs MUST run and fail,
        # while metadata-only PR edits skip under a distinct non-required name.
        guard_line = re.search(r"^    if:\s*(.+)$", JOB, re.MULTILINE)
        self.assertIsNotNone(guard_line, "Expected single-line guard on success job")
        self.assertEqual(
            guard_line.group(1).strip(),
            "${{ !cancelled() && !(github.event_name == 'pull_request' && github.event.action == 'edited' && github.event.changes.base == null) }}",
        )
        self.assertNotIn("always()", guard_line.group(1))

        name_line = re.search(r"^    name:\s*(.+)$", JOB, re.MULTILINE)
        self.assertIsNotNone(name_line)
        self.assertIn("'CI No-op (metadata edit)'", name_line.group(1))
        self.assertIn("'CI Success'", name_line.group(1))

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

    def test_full_scope_partitions_have_matching_builds_and_archives(self):
        scope = ci_scope.compute_scope(event_name="workflow_call", ref="refs/heads/develop/0.1.0")
        selected = [name for group in json.loads(scope["rust_groups"]) for name in group["partitions"]]
        group = (WORKFLOWS / "rust-group.yml").read_text()
        # The shared action builds, names and uploads the archive of the partition it is given.
        self.assertCountEqual(re.findall(r"^          partition: ([a-z-]+)$", group, re.MULTILINE), selected)

    def test_pr_workflows_schedule_base_edits_and_isolate_metadata_edits(self):
        for name, active_prefix, noop_prefix in (
            ("ci.yml", "ci-pr-{0}", "ci-pr-noop-{0}"),
            ("desktop.yml", "desktop-pr-{0}", "desktop-pr-noop-{0}"),
        ):
            text = (WORKFLOWS / name).read_text()
            self.assertIn("types: [opened, synchronize, reopened, ready_for_review, edited]", text, name)
            self.assertNotIn("closed", re.search(r"pull_request:\n\s*types:\s*\[([^\]]+)\]", text).group(1), name)
            self.assertIn(f"format('{active_prefix}', github.event.pull_request.number)", text, name)
            self.assertIn(f"format('{noop_prefix}', github.run_id)", text, name)
            self.assertIn("github.event.action == 'edited' && github.event.changes.base == null", text, name)
            self.assertIn("cancel-in-progress: true", text, name)

    def _run_lifecycle_script(
        self, script: str, *, live_pr: dict, runs: list[dict], extra_env: dict,
        live_pr_after_listing: dict | None = None,
        run_details: dict | None = None,
        branch_prs: list | None = None,
        live_pr_after_run_detail: dict | None = None,
    ) -> list[int]:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            cancelled_log = tmp_path / "cancelled.json"
            cancelled_log.write_text("[]")
            state_file = tmp_path / "gh_state.json"
            state_file.write_text(json.dumps({
                "live_pr": live_pr,
                "runs": runs,
                "live_pr_after_listing": live_pr_after_listing,
                "run_details": run_details or {},
                "branch_prs": branch_prs,
                "live_pr_after_run_detail": live_pr_after_run_detail or {},
            }))
            gh = tmp_path / "gh"
            gh.write_text(r"""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
args = sys.argv[1:]
state_path = Path(os.environ["GH_STATE_FILE"])
state = json.loads(state_path.read_text())
if "--method" in args and "POST" in args:
    rid = int(args[-1].split("/runs/")[1].split("/cancel")[0])
    p = Path(os.environ["CANCELLED_LOG"])
    items = json.loads(p.read_text())
    items.append(rid)
    p.write_text(json.dumps(items))
    print("{}")
elif "/pulls?" in args[-1]:
    from urllib.parse import urlparse, parse_qs
    query = parse_qs(urlparse(args[-1]).query)
    assert query["head"] == ["kent8192:fix/example"]
    assert query["state"] == ["all"] and int(query["per_page"][0]) >= 2
    if os.environ.get("RERUN_DURING_LOOKUP"):
        state["run_details"]["50"] = {**state["runs"][0], "run_attempt": 2}
        state_path.write_text(json.dumps(state))
    print(json.dumps(state["branch_prs"]))
elif "/pulls/" in args[-1]:
    print(json.dumps(state["live_pr"]))
elif "/actions/runs/" in args[-1]:
    rid = int(args[-1].split("/runs/")[1])
    current = state["run_details"].get(str(rid), next(r for r in state["runs"] if r["id"] == rid))
    if str(rid) in state["live_pr_after_run_detail"]:
        state["live_pr"] = state["live_pr_after_run_detail"].pop(str(rid))
        state_path.write_text(json.dumps(state))
    print(json.dumps(current))
else:
    if state["live_pr_after_listing"] is not None:
        state["live_pr"] = state.pop("live_pr_after_listing")
        state["live_pr_after_listing"] = None
        state_path.write_text(json.dumps(state))
    status = args[-1].split("status=")[1].split("&")[0]
    matched = [r for r in state["runs"] if r["status"] == status]
    print(json.dumps({"workflow_runs": matched}))
""")
            gh.chmod(0o755)
            env = {
                **os.environ,
                "PATH": f"{tmp_path}{os.pathsep}{os.environ['PATH']}",
                "REPO": "kent8192/aidash",
                "PR_NUMBER": "42",
                "HEAD_REPO_ID": "99",
                "GH_STATE_FILE": str(state_file),
                "CANCELLED_LOG": str(cancelled_log),
                **extra_env,
            }
            proc = subprocess.run([sys.executable, "-c", script], env=env, capture_output=True, text=True)
            self.assertEqual(proc.returncode, 0, proc.stderr + proc.stdout)
            return sorted(json.loads(cancelled_log.read_text()))

    def test_pr_lifecycle_workflow_fences_retarget_synchronize_reopen_and_close(self):
        lifecycle = (WORKFLOWS / "pr-lifecycle.yml").read_text()
        self.assertIn("types: [closed, edited]", lifecycle)
        self.assertIn("github.event.changes.base != null", lifecycle)
        non_comments = "\n".join(line for line in lifecycle.splitlines() if not line.lstrip().startswith("#"))
        self.assertNotIn("CI Success", non_comments)
        self.assertNotIn("actions/checkout", non_comments)
        self.assertIn('target_workflows = {"CI", "Desktop"}', lifecycle)

        script = textwrap.dedent(re.search(r"<<'PY'\n(.*?)\n\s*PY\n", lifecycle, re.DOTALL).group(1))
        sha_1 = "1" * 40
        sha_2 = "2" * 40

        def pr_run(rid, wf, *, base_ref, head_sha, created_at, pr_num=42, status="queued"):
            return {
                "id": rid,
                "name": wf,
                "event": "pull_request",
                "status": status,
                "head_sha": head_sha,
                "created_at": created_at,
                "run_attempt": 1,
                "head_repository": {"id": 99},
                "pull_requests": [
                    {
                        "number": pr_num,
                        "head": {"sha": head_sha, "repo": {"id": 99}},
                        "base": {"ref": base_ref},
                    }
                ],
            }

        # 1. Closed/merged PR: cancels PR #42 runs, preserves Release CI and PR #43.
        closed_cancelled = self._run_lifecycle_script(
            script,
            live_pr={"state": "closed", "head": {"sha": sha_1}, "base": {"ref": "develop/0.1.0"}},
            runs=[
                pr_run(1001, "CI", base_ref="develop/0.1.0", head_sha=sha_1, created_at="2026-12-25T01:00:00Z"),
                pr_run(1002, "Desktop", base_ref="develop/0.1.0", head_sha=sha_1, created_at="2026-12-25T01:00:00Z", status="in_progress"),
                {"id": 1003, "name": "Release CI", "event": "push", "status": "in_progress", "head_repository": {"id": 99}, "pull_requests": []},
                pr_run(1004, "CI", base_ref="develop/0.1.0", head_sha=sha_1, created_at="2026-12-25T01:00:00Z", pr_num=43),
            ],
            extra_env={
                "PR_ACTION": "closed",
                "LIFECYCLE_RUN_ID": "1010",
                "EVENT_TIMESTAMP": "2026-12-25T01:05:00Z",
            },
        )
        with self.subTest(case="closed"):
            self.assertEqual(closed_cancelled, [1001, 1002])

        # 2. Unchanged-head retarget (feat/parent -> develop/0.1.0 at SHA_1):
        #    cancels ONLY old feat/parent runs (1001, 1002) and preserves new
        #    develop/0.1.0 runs (2001, 2002) even when created in the same second!
        retarget_cancelled = self._run_lifecycle_script(
            script,
            live_pr={"state": "open", "head": {"sha": sha_1}, "base": {"ref": "develop/0.1.0"}},
            runs=[
                pr_run(1001, "CI", base_ref="feat/parent", head_sha=sha_1, created_at="2026-12-25T01:00:00Z", status="in_progress"),
                pr_run(1002, "Desktop", base_ref="feat/parent", head_sha=sha_1, created_at="2026-12-25T01:00:00Z"),
                pr_run(2001, "CI", base_ref="develop/0.1.0", head_sha=sha_1, created_at="2026-12-25T01:10:00Z"),
                pr_run(2002, "Desktop", base_ref="develop/0.1.0", head_sha=sha_1, created_at="2026-12-25T01:10:00Z"),
            ],
            extra_env={
                "PR_ACTION": "edited",
                "LIFECYCLE_RUN_ID": "2003",
                "OLD_BASE_REF": "feat/parent",
                "EVENT_BASE_REF": "develop/0.1.0",
                "EVENT_HEAD_SHA": sha_1,
                "EVENT_TIMESTAMP": "2026-12-25T01:10:00Z",
            },
        )
        with self.subTest(case="retarget"):
            self.assertEqual(retarget_cancelled, [1001, 1002])

        # 3. Delayed retarget cleanup interleaved with a new synchronize (SHA_1 -> SHA_2):
        #    Cancel only provably pre-event generations. The same-second SHA_1
        #    replacement is left to CI concurrency, not guessed from run IDs.
        sync_interleaved_cancelled = self._run_lifecycle_script(
            script,
            live_pr={"state": "open", "head": {"sha": sha_2}, "base": {"ref": "develop/0.1.0"}},
            runs=[
                pr_run(1001, "CI", base_ref="feat/parent", head_sha=sha_1, created_at="2026-12-25T01:00:00Z"),
                pr_run(2000, "CI", base_ref="develop/0.1.0", head_sha=sha_1, created_at="2026-12-25T01:09:59Z"),
                pr_run(2001, "CI", base_ref="develop/0.1.0", head_sha=sha_1, created_at="2026-12-25T01:10:00Z"),
                pr_run(3001, "CI", base_ref="develop/0.1.0", head_sha=sha_2, created_at="2026-12-25T01:15:00Z"),
                pr_run(3002, "Desktop", base_ref="develop/0.1.0", head_sha=sha_2, created_at="2026-12-25T01:15:00Z"),
            ],
            extra_env={
                "PR_ACTION": "edited",
                "LIFECYCLE_RUN_ID": "2003",
                "OLD_BASE_REF": "feat/parent",
                "EVENT_BASE_REF": "develop/0.1.0",
                "EVENT_HEAD_SHA": sha_1,
                "EVENT_TIMESTAMP": "2026-12-25T01:10:00Z",
            },
        )
        with self.subTest(case="sync-interleaved"):
            self.assertEqual(sync_interleaved_cancelled, [1001, 2000])

        # 4. Delayed closed cleanup interleaved with PR reopen (unchanged SHA_1 and develop/0.1.0):
        #    cancels pre-close runs (1001, 1002) and preserves post-reopen runs (3001, 3002).
        reopen_interleaved_cancelled = self._run_lifecycle_script(
            script,
            live_pr={"state": "open", "head": {"sha": sha_1}, "base": {"ref": "develop/0.1.0"}},
            runs=[
                pr_run(1001, "CI", base_ref="develop/0.1.0", head_sha=sha_1, created_at="2026-12-25T01:00:00Z"),
                pr_run(1002, "Desktop", base_ref="develop/0.1.0", head_sha=sha_1, created_at="2026-12-25T01:00:00Z"),
                pr_run(3001, "CI", base_ref="develop/0.1.0", head_sha=sha_1, created_at="2026-12-25T01:20:00Z"),
                pr_run(3002, "Desktop", base_ref="develop/0.1.0", head_sha=sha_1, created_at="2026-12-25T01:20:00Z"),
            ],
            extra_env={
                "PR_ACTION": "closed",
                "LIFECYCLE_RUN_ID": "2050",
                "EVENT_TIMESTAMP": "2026-12-25T01:10:00Z",
            },
        )
        with self.subTest(case="reopen-interleaved"):
            self.assertEqual(reopen_interleaved_cancelled, [1001, 1002])

        # 5. A stale live PR snapshot must never cancel validation created while
        #    the paginated Actions listing is in flight. Test close/reopen and a
        #    second retarget/synchronize with an earlier lifecycle run still active.
        before = {"state": "closed", "head": {"sha": sha_1}, "base": {"ref": "feat/parent"}}
        after = {"state": "open", "head": {"sha": sha_2}, "base": {"ref": "develop/0.1.0"}}
        old = pr_run(1001, "CI", base_ref="feat/parent", head_sha=sha_1, created_at="2026-12-25T01:00:00Z")
        replacement_run = pr_run(3001, "CI", base_ref="develop/0.1.0", head_sha=sha_2, created_at="2026-12-25T01:12:00Z")
        # A replacement created in the same second as the lifecycle event has
        # ambiguous chronological ordering; do not use independent run IDs to
        # infer its generation.
        same_second = pr_run(1900, "Desktop", base_ref="develop/0.1.0", head_sha=sha_2, created_at="2026-12-25T01:10:00Z")
        for action in ("closed", "edited"):
            with self.subTest(action=action):
                cancelled = self._run_lifecycle_script(
                    script,
                    live_pr=before if action == "closed" else {**before, "state": "open"},
                    live_pr_after_listing=after,
                    runs=[old, replacement_run, same_second],
                    extra_env={
                        "PR_ACTION": action,
                        "LIFECYCLE_RUN_ID": "2000",
                        "OLD_BASE_REF": "feat/parent",
                        "EVENT_BASE_REF": "develop/0.1.0",
                        "EVENT_TIMESTAMP": "2026-12-25T01:10:00Z",
                    },
                )
                self.assertEqual(cancelled, [1001])

        # 6. Before cancellation, re-read the exact active attempt (the REST
        #    run ID and created_at are reused on reruns) and actual PR state.
        #    A run that completed and was manually retried while the listing
        #    was in flight must not be treated as the old first attempt.
        rerun = pr_run(1002, "Desktop", base_ref="feat/parent", head_sha=sha_1, created_at="2026-12-25T01:02:00Z")
        ambiguous = {**rerun, "id": 1003, "created_at": ""}
        shared = {
            **rerun,
            "id": 1004,
            "pull_requests": [
                *rerun["pull_requests"],
                {**rerun["pull_requests"][0], "number": 43},
            ],
        }
        cancelled = self._run_lifecycle_script(
            script,
            live_pr=before,
            runs=[old, rerun, ambiguous, shared, replacement_run],
            run_details={"1002": {**rerun, "run_attempt": 2}},
            live_pr_after_run_detail={"1001": after},
            extra_env={
                "PR_ACTION": "closed",
                "LIFECYCLE_RUN_ID": "2000",
                "EVENT_TIMESTAMP": "2026-12-25T01:10:00Z",
            },
        )
        with self.subTest(case="attempt-changed"):
            self.assertEqual(cancelled, [1001])

        # 7. A candidate from the eventual target base may still match live
        #    validation when the PR retargets again while the detail request is
        #    in flight. Re-read the authoritative PR after the detail check.
        already_target = pr_run(
            1005, "Desktop", base_ref="develop/0.1.0", head_sha=sha_2,
            created_at="2026-12-25T01:01:00Z",
        )
        cancelled = self._run_lifecycle_script(
            script,
            live_pr={**before, "state": "open"},
            runs=[old, already_target],
            live_pr_after_run_detail={"1005": after},
            extra_env={
                "PR_ACTION": "edited",
                "OLD_BASE_REF": "feat/parent",
                "EVENT_BASE_REF": "develop/0.1.0",
                "EVENT_TIMESTAMP": "2026-12-25T01:10:00Z",
            },
        )
        with self.subTest(case="refresh-before-cancel"):
            self.assertEqual(cancelled, [1001])

    def test_merged_pr_with_empty_run_associations_requires_unique_live_proof(self):
        lifecycle = (WORKFLOWS / "pr-lifecycle.yml").read_text()
        script = textwrap.dedent(re.search(r"<<'PY'\n(.*?)\n\s*PY\n", lifecycle, re.DOTALL).group(1))
        head = {"sha": "1" * 40, "ref": "fix/example", "repo": {"id": 99}}
        merged = {
            "number": 42, "state": "closed", "head": head, "base": {"ref": "develop/0.1.0"},
            "created_at": "2026-12-25T01:00:00Z", "merged_at": "2026-12-25T02:00:00Z",
            "closed_at": "2026-12-25T02:00:00Z",
        }
        env = {
            "PR_ACTION": "closed", "EVENT_TIMESTAMP": merged["closed_at"],
            "EVENT_HEAD_SHA": head["sha"], "EVENT_HEAD_REF": head["ref"],
            "EVENT_BASE_REF": merged["base"]["ref"],
        }
        run = {
            "name": "CI", "path": ".github/workflows/ci.yml", "id": 50, "status": "queued",
            "event": "pull_request", "head_repository": head["repo"], "head_branch": head["ref"],
            "head_sha": head["sha"], "run_attempt": 1, "created_at": "2026-12-25T01:30:00Z",
            "pull_requests": [],
        }
        desktop = {**run, "name": "Desktop", "path": ".github/workflows/desktop.yml", "id": 51}
        cases = [
            run, desktop, {**run, "id": 52, "head_sha": "2" * 40},
            {**run, "id": 53, "head_branch": "fix/other"}, {**run, "id": 54, "run_attempt": 2},
            {**run, "id": 55, "head_repository": {"id": 98}}, {**run, "id": 56, "event": "push"},
            {**run, "id": 57, "created_at": merged["closed_at"]},
            {**run, "id": 58, "created_at": "2026-12-25T00:30:00Z"},
            {**run, "id": 59, "path": ".github/workflows/other.yml"},
        ]
        self.assertEqual(self._run_lifecycle_script(
            script, live_pr=merged, runs=cases, branch_prs=[merged], extra_env=env,
        ), [50, 51])
        for changes in (
            {"branch_prs": []},
            {"branch_prs": [merged, {**merged, "number": 43}]},
            {"live_pr": {**merged, "merged_at": None}},
            {"live_pr": {**merged, "state": "open"}},
            {"live_pr": {**merged, "head": {**head, "sha": "3" * 40}}},
            {"run_details": {"50": {**run, "run_attempt": 2}}},
            {"extra_env": {**env, "RERUN_DURING_LOOKUP": "1"}},
            {"extra_env": {**env, "PR_ACTION": "edited", "OLD_BASE_REF": "feat/parent"}},
        ):
            with self.subTest(changes=changes):
                args = dict(live_pr=merged, runs=[run], branch_prs=[merged], extra_env=env)
                self.assertEqual(self._run_lifecycle_script(script, **{**args, **changes}), [])

    def test_pr_lifecycle_uses_actual_retarget_webhook_shape(self):
        lifecycle = (WORKFLOWS / "pr-lifecycle.yml").read_text()
        # Payload shape used by GitHub's pull_request.edited event:
        # https://github.com/octokit/webhooks/blob/main/payload-types/schema.d.ts
        event = {"changes": {"base": {"ref": {"from": "feat/parent"}, "sha": {"from": "1" * 40}}}}
        expression = re.search(r"OLD_BASE_REF:\s*\$\{\{ github\.event\.([^ ]+) \|\| '' \}\}", lifecycle).group(1)
        value = event
        for component in expression.split("."):
            value = value.get(component, {})
        self.assertEqual(value, "feat/parent")

    def test_server_build_jobs_enforce_swap_post_cache_verify_a_memory_limit_and_durable_artifacts(self):
        for name in ("ci.yml", "desktop.yml", "rust-partition.yml"):
            text = (WORKFLOWS / name).read_text()
            self.assertIn("setup-ci-swap.sh", text, name)
            # It limits the build's memory. How many compilers may overlap differs per job (ADR 0280).
            self.assertIn("measure-server-rustc.py", text, name)
        group = (WORKFLOWS / "rust-group.yml").read_text()
        self.assertIn("setup-ci-swap.sh", group)
        self.assertLess(group.index("Swatinem/rust-cache@"), group.index("setup-ci-swap.sh --verify"))
        self.assertNotIn("retention-days: 1", CI_TEXT)
        self.assertIn("restore-server-release.sh", CI_TEXT)
        self.assertIn("restore-rust-partition.sh", (WORKFLOWS / "rust-partition.yml").read_text())

        # Every job in ci.yml and desktop.yml that admits swap AND restores
        # Swatinem/rust-cache must re-verify swap and disk reserve after cache
        # restore and before Cargo compilation.
        for wf_name in ("ci.yml", "desktop.yml"):
            wf_text = (WORKFLOWS / wf_name).read_text()
            job_blocks = re.findall(r"^  ([a-z0-9_-]+):\n((?:    .*\n|\n)+)", wf_text, re.MULTILINE)
            checked = 0
            for job_id, body in job_blocks:
                if "setup-ci-swap.sh" in body and "Swatinem/rust-cache@" in body:
                    checked += 1
                    cache_pos = body.index("Swatinem/rust-cache@")
                    verify_pos = body.find("setup-ci-swap.sh --verify", cache_pos)
                    self.assertGreater(
                        verify_pos,
                        cache_pos,
                        f"{wf_name}:{job_id} must run setup-ci-swap.sh --verify after Swatinem/rust-cache",
                    )
                    compile_markers = [
                        body.find(marker, cache_pos)
                        for marker in ("cargo ", "measure-server-rustc.py", "npm run build", "npm run generate:api", "wasm-build-release.sh")
                        if body.find(marker, cache_pos) != -1
                    ]
                    self.assertTrue(compile_markers, f"{wf_name}:{job_id} expected compile step after cache")
                    self.assertLess(
                        verify_pos,
                        min(compile_markers),
                        f"{wf_name}:{job_id} must verify post-cache reserve before compiling",
                    )
            self.assertGreater(checked, 0, wf_name)

    def test_every_script_test_runs_in_ci(self):
        """A test file which no step or script names never fails, so nobody notices that it stopped running."""
        callers = [*WORKFLOWS.glob("*.yml"), *(ROOT / "scripts").glob("*.sh")]
        named = set(re.findall(r"test_[\w*]+\.py", "".join(path.read_text() for path in callers)))
        idle = {
            path.name
            for path in (ROOT / "scripts").glob("test_*.py")
            if not any(fnmatch.fnmatchcase(path.name, pattern) for pattern in named)
        }
        self.assertEqual(idle, LOCAL_ONLY_TESTS)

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
