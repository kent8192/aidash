#!/usr/bin/env python3
"""Determine the CI mode, required jobs, and Rust partitions for a workflow run (ADR 0264).

Modes:
- main:        main branch push or dispatch; runs release verification only.
- release:     release/* PR targeting main; runs release verification only.
- noop:        PR closed or body/title-only edit; runs no jobs.
- lightweight: Draft PR or stacked PR targeting a non-release branch; runs scope + Trunk only
               and fails CI Success explicitly so it cannot satisfy branch protection.
- full:        develop/** push (Release CI), non-main dispatch, or PR changing shared core
               paths / unknown paths; runs every required job and full LLVM coverage.
- scoped:      Ready PR targeting develop/** (or non-release PR targeting main) whose changed
               files stay within bounded subsystems; runs only affected jobs and uninstrumented
               Rust partitions, enforcing an exact match in CI Success.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys

# The builder and scope classifier must use the same Cargo target partition rule.
_PARTITION_CONTRACT = runpy.run_path(str(Path(__file__).with_name("rust-test-partitions.py")))
ALL_PARTITIONS = _PARTITION_CONTRACT["PARTITIONS"]
APP_TO_PARTITION = _PARTITION_CONTRACT["APP_TO_PARTITION"]

# Keep these in sync with the repeated file-call regression's git diff in CI.
ISOLATED_RUNNER_REPEAT_PATHS = frozenset({
    "crates/aidash-server-test-support/src/fixtures.rs",
    "server/src/apps/execution/repositories/capability_objects.rs",
})

ALL_FULL_JOBS = (
    "gcp-infrastructure",
    "lint",
    "rust-lint",
    "build-server-release",
    "collaboration-ui",
    "runner-rust",
    "isolated-runner",
    "build-test-postgres",
    "rust-tests",
    "rust-coverage",
    "infrastructure-tests",
    "licensing",
    "enterprise",
    "enterprise-web",
    "standalone-pages",
    "marketplace-web",
    "authentication-web",
    "standalone-services",
    "standalone-containers",
    "bruno",
    "acceptance",
    "browser",
)

DOC_EXACT = frozenset({
    "AGENTS.md",
    "CLAUDE.md",
    "COMMERCIAL-LICENSING.md",
    "CONTEXT.md",
    "CONTRIBUTING.md",
    "LICENSE",
    "README.md",
    "REUSE.toml",
    "THIRD_PARTY_NOTICES.md",
    ".gitignore",
    "design-qa.md",
})

# Paths under docs/ that executable tests read directly.
EXECUTABLE_DOC_PREFIXES = (
    "docs/evaluation/",
    "docs/operations/core-capabilities-evidence.json",
)

# Any change here forces full CI to keep false negatives at zero.
FULL_TRIGGER_EXACT = frozenset({
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "clippy.toml",
    "rustfmt.toml",
    "Makefile.toml",
    "Dockerfile",
    "compose.yaml",
    "codecov.yml",
    "deny.toml",
    "about.toml",
    "about.hbs",
    "eslint.config.mjs",
    "server/Cargo.toml",
    "server/build.rs",
    ".github/workflows/ci.yml",
    ".github/workflows/rust-group.yml",
    ".github/workflows/rust-partition.yml",
    ".github/workflows/gcp-check.yml",
    ".github/workflows/release-ci.yml",
})

FULL_TRIGGER_PREFIXES = (
    ".github/actions/",
    "scripts/",
    "deploy/",
    "tests/",
    "server/settings/",
    "server/tests/",
    "third_party/",
)

RELEASE_BIN_CONSUMERS = frozenset({"collaboration-ui", "bruno", "acceptance", "browser"})


def _is_pure_doc(path: str) -> bool:
    if any(path.startswith(prefix) for prefix in EXECUTABLE_DOC_PREFIXES):
        return False
    if path in DOC_EXACT or path.startswith(("LICENSES/", "instructions/", "notes/", "design/")):
        return True
    if path.startswith("docs/") and path.endswith((".md", ".png", ".svg", ".jpg", ".jpeg", ".webp")):
        return True
    return False


def _is_full_trigger(path: str) -> bool:
    if path in FULL_TRIGGER_EXACT:
        return True
    if any(path.startswith(prefix) for prefix in FULL_TRIGGER_PREFIXES):
        return True
    # Shared crates (everything under crates/ except the standalone ACP workspace).
    if path.startswith("crates/") and not path.startswith("crates/aidash-integrations/acp/"):
        return True
    # Server core outside server/src/apps/<app> and server/migrations/<app>.
    if path.startswith("server/src/"):
        if not path.startswith("server/src/apps/"):
            return True
        rest = path.removeprefix("server/src/apps/")
        app = rest.split("/", 1)[0].removesuffix(".rs")
        if app not in APP_TO_PARTITION:
            return True
    elif path.startswith("server/") and not path.startswith("server/migrations/"):
        return True
    return False


def _add_enterprise_jobs(jobs: set[str], path: str) -> None:
    jobs.update({"lint", "licensing", "rust-lint"})
    if path.startswith("enterprise/infra/gcp/"):
        jobs.add("gcp-infrastructure")
    elif path.startswith(("enterprise/marketplace/", "enterprise/auth/")):
        jobs.update({
            "enterprise",
            "marketplace-web",
            "authentication-web",
            "standalone-services",
            "standalone-containers",
        })
    elif path.startswith("enterprise/docs/") and path.endswith(".md"):
        pass
    else:
        jobs.update({
            "gcp-infrastructure",
            "enterprise",
            "enterprise-web",
            "marketplace-web",
            "authentication-web",
            "standalone-services",
            "standalone-containers",
        })


def _owned_partitions(app: str, target_partitions: dict[str, set[str]]) -> set[str]:
    owned = {APP_TO_PARTITION[app]}
    for target_path, target_scope in target_partitions.items():
        if target_path.startswith(f"server/src/apps/{app}/"):
            owned.update(target_scope)
    return owned


def _add_server_app_jobs(
    jobs: set[str],
    partitions: set[str],
    path: str,
    target_partitions: dict[str, set[str]],
    *,
    root: Path | None = None,
) -> None:
    jobs.update({"lint", "licensing", "rust-lint", "rust-tests"})
    partitions.add("server-unit")

    for consumer in _PARTITION_CONTRACT["transitive_server_app_consumers"](path, root=root or _PARTITION_CONTRACT["ROOT"]):
        _add_consumer_partitions(jobs, partitions, consumer, target_partitions)

    if path.startswith("server/migrations/"):
        rest = path.removeprefix("server/migrations/")
        app = rest.split("/", 1)[0]
        partitions.add("persistence")
        if app in APP_TO_PARTITION:
            partitions.update(_owned_partitions(app, target_partitions))
        jobs.add("bruno")
        return

    rest = path.removeprefix("server/src/apps/")
    app = rest.split("/", 1)[0].removesuffix(".rs")
    # Production changes and shared test modules can affect every partition
    # owned by this app. Direct targets use the declared Cargo name, not the
    # filename (e.g. startup_suite.rs is the persistence target `startup`).
    if path in target_partitions:
        partitions.add(APP_TO_PARTITION[app])
        partitions.update(target_partitions[path])
    else:
        partitions.update(_owned_partitions(app, target_partitions))

    is_test_only = "/tests/" in path or path.endswith("/tests.rs")
    if path.startswith("server/src/apps/execution/capabilities/") or path in ISOLATED_RUNNER_REPEAT_PATHS:
        jobs.add("isolated-runner")

    if not is_test_only:
        jobs.add("bruno")
        if app == "federation":
            jobs.add("acceptance")


def _add_consumer_partitions(
    jobs: set[str],
    partitions: set[str],
    consumer: str,
    target_partitions: dict[str, set[str]],
) -> None:
    if not consumer.startswith("server/src/apps/"):
        return
    rest = consumer.removeprefix("server/src/apps/")
    app = rest.split("/", 1)[0].removesuffix(".rs")
    if app not in APP_TO_PARTITION:
        return
    jobs.update({"lint", "licensing", "rust-lint", "rust-tests"})
    partitions.add("server-unit")
    if consumer in target_partitions:
        partitions.add(APP_TO_PARTITION[app])
        partitions.update(target_partitions[consumer])
    else:
        partitions.update(_owned_partitions(app, target_partitions))
    if consumer.startswith("server/src/apps/execution/capabilities/"):
        jobs.add("isolated-runner")


def compute_scope(
    *,
    event_name: str,
    ref: str,
    base_ref: str = "",
    head_ref: str = "",
    pr_draft: bool = False,
    pr_action: str = "",
    pr_base_changed: bool = False,
    changed_files: list[str] | None = None,
    develop_desktop_ci: bool = False,
) -> dict[str, object]:
    """Compute the CI scope outputs deterministically."""

    def full_result() -> dict[str, object]:
        req = list(ALL_FULL_JOBS)
        if develop_desktop_ci:
            req.append("desktop")
        return _pack("full", req, list(ALL_PARTITIONS), with_coverage=True)

    # 1. Exact release/main verification modes (releases.py verify-ci contract).
    if ref == "refs/heads/main":
        return _pack("main", [], [], with_coverage=False)
    if event_name == "pull_request" and base_ref == "main" and head_ref.startswith("release/"):
        return _pack("release", [], [], with_coverage=False)

    # 2. PR no-op lifecycle events (closed, or title/body-only edit).
    if event_name == "pull_request":
        if pr_action == "closed":
            return _pack("noop", [], [], with_coverage=False)
        if pr_action == "edited" and not pr_base_changed:
            return _pack("noop", [], [], with_coverage=False)

    # 3. Non-PR full triggers: Release CI (workflow_call), develop push, manual dispatch.
    if event_name != "pull_request":
        return full_result()

    # 4. Draft PRs and stacked PRs (base not develop/* or main): lightweight only.
    is_release_base = base_ref.startswith("develop/") or base_ref == "main"
    if pr_draft or not is_release_base:
        return _pack("lightweight", ["lint"], [], with_coverage=False)

    # 5. Ready PR targeting develop/** (or non-release PR targeting main).
    if not changed_files:
        return full_result()

    jobs: set[str] = {"lint", "licensing"}
    partitions: set[str] = set()
    target_partitions = None

    def ensure_target_partitions() -> dict[str, set[str]] | None:
        nonlocal target_partitions
        if target_partitions is None:
            try:
                target_partitions = _PARTITION_CONTRACT["manifest_test_partitions"]()
            except (OSError, ValueError, KeyError, TypeError):
                return None
        return target_partitions

    for raw in changed_files:
        path = raw.strip()
        while path.startswith("./"):
            path = path.removeprefix("./")
        if not path:
            continue
        if _is_full_trigger(path):
            return full_result()
        if _is_pure_doc(path):
            continue

        # Any non-doc file directly included via #[path] or include*! into
        # server/src/apps/** must also validate its consuming server partitions.
        try:
            ext_consumers = _PARTITION_CONTRACT["transitive_server_app_consumers"](path)
        except (OSError, ValueError, KeyError, TypeError):
            return full_result()
        if ext_consumers and not path.startswith(("server/src/apps/", "server/migrations/")):
            resolved_targets = ensure_target_partitions()
            if resolved_targets is None:
                return full_result()
            for consumer in ext_consumers:
                _add_consumer_partitions(jobs, partitions, consumer, resolved_targets)

        if path.startswith("docs/evaluation/"):
            jobs.add("infrastructure-tests")
            continue
        if path == "docs/operations/core-capabilities-evidence.json":
            jobs.update({"collaboration-ui", "infrastructure-tests"})
            continue
        if path.startswith("web/"):
            # enterprise/web builds ../../web/src with Enterprise slot overrides.
            jobs.update({"collaboration-ui", "browser", "enterprise-web"})
            # The browser timezone fixture is also included directly by
            # crates/aidash-domain/src/setting_requests/tests.rs. Keep the
            # domain's parity check reachable when the fixture alone changes.
            if path == "web/src/collaboration/setting-time-zones.txt":
                jobs.update({"rust-lint", "rust-tests"})
                partitions.add("foundation")
            continue
        if path.startswith("runner/"):
            jobs.update({"runner-rust", "isolated-runner", "infrastructure-tests"})
            continue
        if path.startswith("crates/aidash-integrations/acp/"):
            jobs.update({"rust-lint", "infrastructure-tests"})
            continue
        if path.startswith("enterprise/"):
            _add_enterprise_jobs(jobs, path)
            continue
        if path.startswith("desktop/"):
            jobs.add("rust-lint")
            continue
        if path.startswith(".github/workflows/"):
            # Workflows outside the core full-trigger list still run lint, licensing,
            # and infrastructure contract tests; deployment workflows also run gcp checks.
            jobs.add("infrastructure-tests")
            if path in (
                ".github/workflows/deployment-notifications.yml",
                ".github/workflows/deployment-certificate.yml",
                ".github/workflows/gcp-environments.yml",
                ".github/workflows/gcp-production.yml",
                ".github/workflows/release-pr.yml",
                ".github/workflows/release-pr-execute.yml",
            ):
                jobs.add("gcp-infrastructure")
            continue
        if path.startswith(("server/src/apps/", "server/migrations/")):
            resolved_targets = ensure_target_partitions()
            if resolved_targets is None:
                return full_result()
            try:
                _add_server_app_jobs(jobs, partitions, path, resolved_targets)
            except (OSError, ValueError, KeyError, TypeError):
                return full_result()
            continue
        # Unknown path: fail closed to full CI so nothing slips past.
        return full_result()

    if jobs & {"marketplace-web", "authentication-web", "standalone-services"}:
        jobs.add("standalone-pages")
    if jobs & RELEASE_BIN_CONSUMERS:
        jobs.add("build-server-release")

    if partitions - {"foundation"}:
        jobs.add("build-test-postgres")

    ordered_partitions = [p for p in ALL_PARTITIONS if p in partitions]
    with_coverage = len(ordered_partitions) == len(ALL_PARTITIONS)
    if with_coverage:
        jobs.add("rust-coverage")

    ordered_jobs = [j for j in ALL_FULL_JOBS if j in jobs]
    if set(ordered_jobs) == set(ALL_FULL_JOBS):
        return full_result()
    return _pack("scoped", ordered_jobs, ordered_partitions, with_coverage=with_coverage)


def rust_groups(partitions: list[str]) -> list[dict[str, object]]:
    """Partitions that share one build. `foundation` never compiles the server, and the library
    tests compile only their own harness of it, so neither has anything to gain from waiting
    for the integration binaries (ADR 0280)."""
    grouped: dict[str, list[str]] = {}
    for partition in partitions:
        name = partition if partition in ("foundation", "server-unit") else "integration"
        grouped.setdefault(name, []).append(partition)
    return [{"name": name, "partitions": members} for name, members in grouped.items()]


def _pack(mode: str, required_jobs: list[str], partitions: list[str], *, with_coverage: bool) -> dict[str, object]:
    job_set = set(required_jobs)
    # GitHub Actions rejects empty matrix arrays even when a job's `if:` skips it.
    matrix_partitions = partitions if partitions else ["foundation"]
    partition_csv = "," + ",".join(partitions) + "," if partitions else ""
    return {
        "mode": mode,
        "required_jobs": json.dumps(required_jobs),
        "rust_groups": json.dumps(rust_groups(matrix_partitions)),
        "rust_partitions_csv": partition_csv,
        "with_coverage": "true" if with_coverage else "false",
        "run_gcp_infrastructure": "true" if "gcp-infrastructure" in job_set else "false",
        "run_lint": "true" if "lint" in job_set else "false",
        "run_rust_lint": "true" if "rust-lint" in job_set else "false",
        "run_build_server_release": "true" if "build-server-release" in job_set else "false",
        "run_collaboration_ui": "true" if "collaboration-ui" in job_set else "false",
        "run_runner_rust": "true" if "runner-rust" in job_set else "false",
        "run_isolated_runner": "true" if "isolated-runner" in job_set else "false",
        "run_build_test_postgres": "true" if "build-test-postgres" in job_set else "false",
        "run_rust_tests": "true" if "rust-tests" in job_set else "false",
        "run_rust_coverage": "true" if "rust-coverage" in job_set else "false",
        "run_infrastructure_tests": "true" if "infrastructure-tests" in job_set else "false",
        "run_licensing": "true" if "licensing" in job_set else "false",
        "run_enterprise": "true" if "enterprise" in job_set else "false",
        "run_enterprise_web": "true" if "enterprise-web" in job_set else "false",
        "run_standalone_pages": "true" if "standalone-pages" in job_set else "false",
        "run_marketplace_web": "true" if "marketplace-web" in job_set else "false",
        "run_authentication_web": "true" if "authentication-web" in job_set else "false",
        "run_standalone_services": "true" if "standalone-services" in job_set else "false",
        "run_standalone_containers": "true" if "standalone-containers" in job_set else "false",
        "run_bruno": "true" if "bruno" in job_set else "false",
        "run_acceptance": "true" if "acceptance" in job_set else "false",
        "run_browser": "true" if "browser" in job_set else "false",
    }


def detect_changed_files(base_sha: str, head_sha: str, *, cwd: Path | None = None) -> list[str] | None:
    """Return paths changed between base_sha and head_sha, or None when unavailable.

    Disables Git rename detection (`--no-renames -z`) so moving a shared-core
    source file into a docs path always emits both the deleted core path and the
    added destination path (ADR 0264).
    """
    if not base_sha or not head_sha:
        return None
    try:
        output = subprocess.check_output(
            ["git", "diff", "--no-renames", "--name-only", "-z", f"{base_sha}...{head_sha}", "--"],
            cwd=cwd,
            text=True,
            stderr=subprocess.PIPE,
        )
    except subprocess.CalledProcessError:
        try:
            output = subprocess.check_output(
                ["git", "diff", "--no-renames", "--name-only", "-z", base_sha, head_sha, "--"],
                cwd=cwd,
                text=True,
                stderr=subprocess.PIPE,
            )
        except subprocess.CalledProcessError:
            return None
    files = [entry for entry in output.split("\0") if entry]
    return files if files else None


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Emit GitHub Actions CI scope outputs.")
    parser.add_argument("--files-file", help="Newline-separated list of changed files (overrides git diff)")
    parser.add_argument("--github-output", default=os.environ.get("GITHUB_OUTPUT", ""))
    args = parser.parse_args(argv)

    event_name = os.environ.get("GITHUB_EVENT_NAME", "")
    ref = os.environ.get("GITHUB_REF", "")
    base_ref = os.environ.get("GITHUB_BASE_REF", "")
    head_ref = os.environ.get("GITHUB_HEAD_REF", "")
    pr_draft = os.environ.get("PR_DRAFT", "false").lower() == "true"
    pr_action = os.environ.get("PR_ACTION", "")
    pr_base_changed = os.environ.get("PR_BASE_CHANGED", "false").lower() == "true"
    develop_desktop_ci = os.environ.get("DEVELOP_DESKTOP_CI", "false").lower() == "true"

    changed: list[str] | None = None
    if args.files_file:
        changed = [line.strip() for line in Path(args.files_file).read_text().splitlines() if line.strip()]
    elif event_name == "pull_request" and not pr_draft and (base_ref.startswith("develop/") or base_ref == "main"):
        changed = detect_changed_files(
            os.environ.get("PR_BASE_SHA", ""),
            os.environ.get("PR_HEAD_SHA", "HEAD"),
        )

    outputs = compute_scope(
        event_name=event_name,
        ref=ref,
        base_ref=base_ref,
        head_ref=head_ref,
        pr_draft=pr_draft,
        pr_action=pr_action,
        pr_base_changed=pr_base_changed,
        changed_files=changed,
        develop_desktop_ci=develop_desktop_ci,
    )

    lines = [f"{key}={value}" for key, value in outputs.items()]
    if args.github_output:
        with open(args.github_output, "a", encoding="utf-8") as fh:
            fh.write("\n".join(lines) + "\n")
    for line in lines:
        print(line)
    return 0


if __name__ == "__main__":
    sys.exit(main())
