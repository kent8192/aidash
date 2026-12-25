"""Unit tests for scripts/prune-ci-queue.py (ADR 0263)."""

import importlib.util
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
):
    return {
        "id": rid,
        "name": name,
        "head_branch": branch,
        "head_sha": sha,
        "event": event,
        "status": status,
        "created_at": created_at,
    }


class PruneCIQueueTests(unittest.TestCase):
    def test_cancels_merged_prs_old_heads_and_duplicate_notifications_while_protecting_live_work(self):
        runs = [
            # Closed/merged PR runs -> cancel
            make_run(1, "CI", "fix/already-merged", created_at="2026-12-23T10:00:00Z"),
            make_run(2, "Desktop", "fix/already-merged", created_at="2026-12-23T10:00:00Z"),
            # Open PR latest head -> protect
            make_run(3, "CI", "feat/open", sha="1111111111111111111111111111111111111111", created_at="2026-12-24T12:00:00Z"),
            # Open PR older commit -> cancel
            make_run(4, "CI", "feat/open", sha="0000000000000000000000000000000000000000", created_at="2026-12-24T11:00:00Z"),
            # Duplicate open PR run on same commit -> cancel older
            make_run(5, "CI", "feat/open", sha="1111111111111111111111111111111111111111", created_at="2026-12-24T11:30:00Z"),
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
            open_prs={"feat/open": "1111111111111111111111111111111111111111"},
            develop_heads={"develop/0.1.0": "3333333333333333333333333333333333333333"},
        )
        ids = {r["id"]: reason for r, reason in selected}
        self.assertEqual(set(ids.keys()), {1, 2, 4, 5, 6, 8})
        self.assertEqual(ids[1], "merged-or-closed-pr")
        self.assertEqual(ids[6], "duplicate-deployment-notification")
        self.assertTrue(ids[8].startswith("superseded-release-ci"))
        for protected_id in (3, 7, 9, 10, 11):
            self.assertNotIn(protected_id, ids)


if __name__ == "__main__":
    unittest.main()
