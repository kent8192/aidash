#!/usr/bin/env python3
"""Safely identify and optionally cancel stale queued/in-progress CI runs (ADR 0263).

Defaults to dry-run mode; pass --execute to cancel selected runs via `gh api`.

Never touches production or environment deployment workflows (`gcp-production.yml`,
`gcp-environments.yml`, `release-pr.yml`, `release-pr-execute.yml`), nor any
run on an open PR's current head commit, nor the current develop tip, nor
active or manually dispatched Deployment notifications runs.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from urllib.parse import quote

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
    open_prs: dict[int, dict],
    develop_heads: dict[str, str],
    include_non_latest_open_pr_runs: bool = True,
) -> list[tuple[dict, str]]:
    """Return [(run, reason)] for runs safe to cancel.

    `open_prs` maps PR number -> current REST PR record for all OPEN PRs.
    `develop_heads` maps branch name (e.g. 'develop/0.1.0') -> current tip SHA.
    """
    selected: list[tuple[dict, str]] = []
    seen_ids: set[int] = set()

    # 1. Duplicate queued Deployment notifications: keep only the newest 1.
    notif_runs = sorted(
        [
            r for r in runs
            if r.get("name") == NOTIFICATION_WORKFLOW
            and r.get("event") == "schedule"
            and r.get("status") in ("queued", "pending")
        ],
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
        for r in ordered:
            rid = int(r["id"])
            if rid in seen_ids:
                continue
            sha = r.get("head_sha", "")
            if tip_sha and sha != tip_sha:
                seen_ids.add(rid)
                selected.append((r, f"superseded-release-ci (head {sha[:8]} != {tip_sha[:8]})"))

    # 3. PR workflow runs with a provably closed PR or superseded head.
    # The API does not expose the PR action (e.g. no-op edited vs synchronize),
    # so never deduplicate runs on the current head. Branch names alone are not
    # identities: forks and different base branches can share them.
    for r in runs:
        if (
            r.get("name") not in PR_WORKFLOWS
            or r.get("event") != "pull_request"
            or r.get("status") == "completed"
        ):
            continue
        rid = int(r["id"])
        associations = r.get("pull_requests") or []
        repo_id = (r.get("head_repository") or {}).get("id")
        sha = r.get("head_sha")
        if (
            not associations or not repo_id or not sha
            or any(
                not pr.get("number")
                or ((pr.get("head") or {}).get("repo") or {}).get("id") != repo_id
                for pr in associations
            )
        ):
            continue  # Missing/ambiguous provenance: leave the run alone.
        live = [open_prs[pr["number"]] for pr in associations if pr["number"] in open_prs]
        if not live:
            selected.append((r, "merged-or-closed-pr"))
            continue
        # All associated open PRs must have a known, different head in this repo.
        if include_non_latest_open_pr_runs and all(
            (pr.get("head") or {}).get("sha")
            and (pr.get("head") or {}).get("sha") != sha
            and ((pr.get("head") or {}).get("repo") or {}).get("id") == repo_id
            for pr in live
        ):
            selected.append((r, f"superseded-pr-commit ({sha[:8]})"))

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


def fetch_open_prs(repo: str) -> dict[int, dict]:
    pages = gh_json("api", "--paginate", "--slurp", f"repos/{repo}/pulls?state=open&per_page=100")
    return {pr["number"]: pr for page in pages for pr in page}


def fetch_develop_heads(repo: str) -> dict[str, str]:
    pages = gh_json("api", "--paginate", "--slurp", f"repos/{repo}/branches?per_page=100")
    return {
        b["name"]: b["commit"]["sha"]
        for page in pages for b in page
        if b["name"].startswith("develop/")
    }


def confirm_stale(repo: str, run_id: int) -> bool:
    """Re-read the exact run and authoritative current PR/branch state."""
    run = gh_json("api", f"repos/{repo}/actions/runs/{run_id}")
    if run.get("status") not in ("queued", "pending", "in_progress", "waiting"):
        return False
    if run.get("name") == NOTIFICATION_WORKFLOW:
        # The pending schedule may have begun after selection, or the newer
        # schedule may no longer be queued. Re-evaluate against fresh runs.
        return any(
            candidate["id"] == run_id
            for candidate, _ in select_stale_runs(fetch_active_runs(repo), open_prs={}, develop_heads={})
            if candidate.get("name") == NOTIFICATION_WORKFLOW
        )
    prs = {}
    heads = {}
    if run.get("name") in PR_WORKFLOWS:
        for associated in run.get("pull_requests") or []:
            number = associated.get("number")
            if not number:
                return False
            current = gh_json("api", f"repos/{repo}/pulls/{number}")
            if current.get("state") == "open":
                prs[number] = current
            elif current.get("state") != "closed":
                return False
    elif run.get("name") == RELEASE_CI_WORKFLOW:
        branch = run.get("head_branch", "")
        if not branch.startswith("develop/"):
            return False
        current = gh_json("api", f"repos/{repo}/branches/{quote(branch, safe='')}")
        heads[branch] = current["commit"]["sha"]
    return bool(select_stale_runs([run], open_prs=prs, develop_heads=heads))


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
        if not confirm_stale(repo, int(run["id"])):
            print(f"  SKIP id={run['id']}: no longer proven stale")
            continue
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
