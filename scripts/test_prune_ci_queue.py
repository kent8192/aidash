"""Unit tests for scripts/prune-ci-queue.py (ADR 0264)."""

import importlib.util
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path
import unittest

SPEC = importlib.util.spec_from_file_location(
    "prune_ci_queue", Path(__file__).with_name("prune-ci-queue.py")
)
PRUNE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PRUNE)


def make_run(
    rid,
    name,
    branch,
    sha="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    *,
    event="pull_request",
    status="queued",
    created_at="2026-12-24T10:00:00Z",
    pr_number=None,
    repo_id=1,
):
    return {
        "id": rid,
        "name": name,
        "head_branch": branch,
        "head_sha": sha,
        "event": event,
        "status": status,
        "created_at": created_at,
        "head_repository": {"id": repo_id},
        "pull_requests": [] if pr_number is None else [{"number": pr_number, "head": {"repo": {"id": repo_id}, "sha": sha, "ref": branch}}],
    }


class PruneCIQueueTests(unittest.TestCase):
    def test_cancels_merged_prs_old_heads_and_duplicate_notifications_while_protecting_live_work(self):
        runs = [
            # Closed/merged PR runs -> cancel
            make_run(1, "CI", "fix/already-merged", created_at="2026-12-23T10:00:00Z", pr_number=10),
            make_run(2, "Desktop", "fix/already-merged", created_at="2026-12-23T10:00:00Z", pr_number=10),
            # Open PR latest head -> protect
            make_run(3, "CI", "feat/open", sha="1111111111111111111111111111111111111111", created_at="2026-12-24T12:00:00Z", pr_number=20),
            # Open PR older commit -> cancel
            make_run(4, "CI", "feat/open", sha="0000000000000000000000000000000000000000", created_at="2026-12-24T11:00:00Z", pr_number=20),
            # Same head could be a full validation and a metadata-only run: preserve both
            make_run(5, "CI", "feat/open", sha="1111111111111111111111111111111111111111", created_at="2026-12-24T11:30:00Z", pr_number=20),
            # Duplicate Deployment notifications -> keep newest (7), cancel older (6)
            make_run(6, "Deployment notifications", "develop/0.1.0", event="schedule", created_at="2026-12-24T10:00:00Z"),
            make_run(7, "Deployment notifications", "develop/0.1.0", event="schedule", created_at="2026-12-24T12:00:00Z"),
            # Release CI -> keep tip (9), cancel old SHA (8)
            make_run(8, "Release CI", "develop/0.1.0", sha="2222222222222222222222222222222222222222", event="push", created_at="2026-12-23T16:00:00Z"),
            make_run(9, "Release CI", "develop/0.1.0", sha="3333333333333333333333333333333333333333", event="push", created_at="2026-12-24T12:00:00Z"),
            # Protected deployment workflow -> never cancel
            make_run(10, "GCP production", "main", event="workflow_dispatch", status="in_progress", created_at="2026-12-24T09:00:00Z"),
            make_run(11, "GCP environments", "develop/0.1.0", event="workflow_dispatch", status="queued", created_at="2026-12-24T09:00:00Z"),
        ]
        selected = PRUNE.select_stale_runs(
            runs,
            open_prs={20: {"head": {"sha": "1111111111111111111111111111111111111111", "repo": {"id": 1}}}},
            develop_heads={"develop/0.1.0": "3333333333333333333333333333333333333333"},
        )
        ids = {r["id"]: reason for r, reason in selected}
        self.assertEqual(set(ids.keys()), {1, 2, 4, 6, 8})
        self.assertEqual(ids[1], "merged-or-closed-pr")
        self.assertEqual(ids[6], "duplicate-deployment-notification")
        self.assertTrue(ids[8].startswith("superseded-release-ci"))
        for protected_id in (3, 5, 7, 9, 10, 11):
            self.assertNotIn(protected_id, ids)

    def test_preserves_current_pr_runs_with_same_branch_forks_and_missing_association(self):
        sha_a, sha_b = "a" * 40, "b" * 40
        runs = [
            make_run(1, "CI", "shared", sha_a, pr_number=21, repo_id=1, status="in_progress"),
            make_run(2, "CI", "shared", sha_a, pr_number=21, repo_id=1, created_at="2026-12-24T12:00:00Z"),
            make_run(3, "CI", "shared", sha_b, pr_number=22, repo_id=2),
            make_run(4, "CI", "shared", sha_a, repo_id=3),
        ]
        selected = PRUNE.select_stale_runs(runs, open_prs={
            21: {"head": {"sha": sha_a, "repo": {"id": 1}}},
            22: {"head": {"sha": sha_b, "repo": {"id": 2}}},
        }, develop_heads={})
        self.assertEqual(selected, [])

    def test_notification_pruning_preserves_active_and_manual_recovery(self):
        runs = [
            make_run(1, "Deployment notifications", "develop/0.1.0", event="schedule", status="in_progress"),
            make_run(2, "Deployment notifications", "develop/0.1.0", event="workflow_dispatch", status="queued"),
            make_run(3, "Deployment notifications", "develop/0.1.0", event="schedule", status="queued"),
            make_run(4, "Deployment notifications", "develop/0.1.0", event="schedule", status="queued", created_at="2026-12-24T12:00:00Z"),
        ]
        selected = PRUNE.select_stale_runs(runs, open_prs={}, develop_heads={})
        self.assertEqual([run["id"] for run, _ in selected], [3])


    def test_cli_rechecks_reopened_pr_before_post_and_retains_current_head(self):
        # The real CLI talks to a disposable fake gh executable, never GitHub.
        # First list shows no open PR; exact PR GET shows it has reopened.
        run = make_run(10, "CI", "same", pr_number=42)
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            payload = directory / "run.json"
            payload.write_text(json.dumps(run))
            log = directory / "calls"
            gh = directory / "gh"
            gh.write_text(r"""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
args = sys.argv[1:]
endpoint = args[-1]
with open(os.environ["TEST_CALLS"], "a") as out:
    out.write(" ".join(args) + "\n")
run = json.loads(Path(os.environ["TEST_PAYLOAD"]).read_text())
if "actions/runs?status=" in endpoint:
    value = {"workflow_runs": [run] if "status=queued" in endpoint else []}
elif args[:2] == ["pr", "list"]:
    value = []
elif "pulls?state=open" in endpoint or "branches?per_page=" in endpoint:
    value = [[]] if "--slurp" in args else []
elif endpoint.endswith("/actions/runs/10/cancel"):
    value = {}
elif endpoint.endswith("/actions/runs/10"):
    value = run
elif endpoint.endswith("/pulls/42"):
    value = {"state": "open", "head": run["pull_requests"][0]["head"]}
else:
    raise SystemExit("Unexpected fake gh command: " + repr(args))
print(json.dumps(value))
""")
            gh.chmod(0o755)
            env = dict(os.environ, PATH=str(directory) + os.pathsep + os.environ["PATH"],
                       TEST_CALLS=str(log), TEST_PAYLOAD=str(payload))
            result = subprocess.run([sys.executable, str(Path(__file__).with_name("prune-ci-queue.py")),
                                     "--repo", "test/fixture", "--execute"],
                                    env=env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("no longer proven stale", result.stdout)
            self.assertIn("pulls/42", log.read_text())
            self.assertNotIn("--method POST", log.read_text())


if __name__ == "__main__":
    unittest.main()
