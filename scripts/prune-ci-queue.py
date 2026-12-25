#!/usr/bin/env python3
"""Safely identify and optionally cancel stale queued/in-progress CI runs (ADR 0263).

Defaults to dry-run mode; pass --execute to cancel selected runs via `gh api`.

Never touches production or environment deployment workflows (`gcp-production.yml`,
`gcp-environments.yml`, `release-pr.yml`, `release-pr-execute.yml`), nor the latest
run on an open PR's current head commit, nor the newest pending Release CI or
Deployment notifications run.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys

PROTECTED_WORKFLOWS = frozenset({
    "GCP production",
    "GCP environments",
    "Release PR",
    "Release PR execute",
    "Deployment preview certificate",
})

PR_WORKFLOWS = frozenset({"CI", "Desktop"})
NOTIFICATION_WORKFLOW = "Deployment notifications"
RELEASE_CI_WORKFLOW = "Release CI"


def select_stale_runs(
    runs: list[dict],
    *,
    open_prs: dict[str, str],
    develop_heads: dict[str, str],
    include_non_latest_open_pr_runs: bool = True,
) -> list[tuple[dict, str]]:
    """Return [(run, reason)] for runs safe to cancel.

    `open_prs` maps head branch name -> current head SHA for all OPEN PRs.
    `develop_heads` maps branch name (e.g. 'develop/0.1.0') -> current tip SHA.
    """
    selected: list[tuple[dict, str]] = []
    seen_ids: set[int] = set()

    # 1. Duplicate queued Deployment notifications: keep only the newest 1.
    notif_runs = sorted(
        [r for r in runs if r.get("name") == NOTIFICATION_WORKFLOW and r.get("status") != "completed"],
        key=lambda r: (r.get("created_at", ""), int(r.get("id", 0))),
        reverse=True,
    )
    for r in notif_runs[1:]:
        rid = int(r["id"])
        seen_ids.add(rid)
        selected.append((r, "duplicate-deployment-notification"))

    # 2. Release CI runs on develop/** that are not at the current branch tip (or superseded).
    rel_by_branch: dict[str, list[dict]] = {}
    for r in runs:
        if r.get("name") == RELEASE_CI_WORKFLOW and r.get("status") != "completed":
            rel_by_branch.setdefault(r.get("head_branch", ""), []).append(r)
    for branch, group in rel_by_branch.items():
        ordered = sorted(group, key=lambda r: (r.get("created_at", ""), int(r.get("id", 0))), reverse=True)
        tip_sha = develop_heads.get(branch)
        kept_latest = False
        for r in ordered:
            rid = int(r["id"])
            if rid in seen_ids:
                continue
            sha = r.get("head_sha", "")
            if tip_sha and sha != tip_sha:
                seen_ids.add(rid)
                selected.append((r, f"superseded-release-ci (head {sha[:8]} != {tip_sha[:8]})"))
            elif kept_latest:
                seen_ids.add(rid)
                selected.append((r, "duplicate-release-ci"))
            else:
                kept_latest = True

    # 3. PR workflow runs (CI / Desktop) for closed/merged PRs or superseded SHAs.
    # Keep at most the newest run per (workflow, head_branch, head_sha) on open PRs.
    latest_open_key: dict[tuple[str, str], int] = {}
    pr_runs = sorted(
        [
            r
            for r in runs
            if r.get("name") in PR_WORKFLOWS
            and r.get("event") == "pull_request"
            and r.get("status") != "completed"
        ],
        key=lambda r: (r.get("created_at", ""), int(r.get("id", 0))),
        reverse=True,
    )
    for r in pr_runs:
        rid = int(r["id"])
        if rid in seen_ids or r.get("name") in PROTECTED_WORKFLOWS:
            continue
        branch = r.get("head_branch", "")
        sha = r.get("head_sha", "")
        open_sha = open_prs.get(branch)
        if open_sha is None:
            seen_ids.add(rid)
            selected.append((r, "merged-or-closed-pr"))
            continue
        if include_non_latest_open_pr_runs and sha != open_sha:
            seen_ids.add(rid)
            selected.append((r, f"superseded-pr-commit ({sha[:8]} != {open_sha[:8]})"))
            continue
        key = (r.get("name", ""), branch)
        if key in latest_open_key:
            seen_ids.add(rid)
            selected.append((r, "duplicate-open-pr-run"))
        else:
            latest_open_key[key] = rid

    return selected


def gh_json(*args: str):
    out = subprocess.check_output(["gh", *args], text=True)
    return json.loads(out)


def fetch_active_runs(repo: str) -> list[dict]:
    runs: dict[int, dict] = {}
    for status in ("queued", "pending", "in_progress", "waiting"):
        page = 1
        while page <= 20:
            data = gh_json("api", f"repos/{repo}/actions/runs?status={status}&per_page=100&page={page}")
            items = data.get("workflow_runs", [])
            for item in items:
                runs[int(item["id"])] = item
            if len(items) < 100:
                break
            page += 1
    return list(runs.values())


def fetch_open_prs(repo: str) -> dict[str, str]:
    prs = gh_json("pr", "list", "--repo", repo, "--state", "open", "--limit", "200", "--json", "headRefName,headRefOid")
    return {pr["headRefName"]: pr["headRefOid"] for pr in prs}


def fetch_develop_heads(repo: str) -> dict[str, str]:
    branches = gh_json("api", f"repos/{repo}/branches?per_page=100")
    return {
        b["name"]: b["commit"]["sha"]
        for b in branches
        if b["name"].startswith("develop/")
    }


def cancel_run(repo: str, run_id: int) -> tuple[bool, str]:
    proc = subprocess.run(
        ["gh", "api", "--method", "POST", f"repos/{repo}/actions/runs/{run_id}/cancel"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode == 0:
        return True, "cancelled"
    # GitHub returns 409 if already completed or cancelling; treat gracefully.
    return False, (proc.stderr or proc.stdout).strip()


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", default="", help="owner/repo (defaults to current gh repo)")
    parser.add_argument("--execute", action="store_true", help="Actually cancel selected runs (default: dry-run)")
    args = parser.parse_args(argv)

    repo = args.repo or gh_json("repo", "view", "--json", "nameWithOwner")["nameWithOwner"]
    runs = fetch_active_runs(repo)
    open_prs = fetch_open_prs(repo)
    develop_heads = fetch_develop_heads(repo)

    targets = select_stale_runs(runs, open_prs=open_prs, develop_heads=develop_heads)
    by_reason: dict[str, int] = {}
    for _, reason in targets:
        bucket = reason.split(" ", 1)[0]
        by_reason[bucket] = by_reason.get(bucket, 0) + 1

    print(
        f"Active runs scanned: {len(runs)} | Open PRs protected: {len(open_prs)} | "
        f"Selected stale runs: {len(targets)} {by_reason}"
    )
    for run, reason in targets:
        print(
            f"  {'CANCEL' if args.execute else 'DRYRUN'} id={run['id']} "
            f"[{run.get('status')}] {run.get('name'):24s} {run.get('head_branch','')[:38]:38s} "
            f"created={run.get('created_at')} reason={reason}"
        )

    if not args.execute:
        print("Dry-run complete. Re-run with --execute to cancel the listed runs.")
        return 0

    cancelled = 0
    errors = 0
    for run, _ in targets:
        ok, msg = cancel_run(repo, int(run["id"]))
        if ok:
            cancelled += 1
        else:
            errors += 1
            print(f"  WARN id={run['id']}: {msg}", file=sys.stderr)
    print(f"Finished: cancelled={cancelled}, warnings={errors}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
