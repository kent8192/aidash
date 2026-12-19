#!/usr/bin/env python3
"""Refuse a push that adds a non-merge commit to an integration branch.

An integration branch (`*-final-integration`) combines component branches for
trials and is never merged itself. A fix committed on it directly has to be
ported back to a component branch by hand, and fixes were lost that way
(#1821, #1822). Fix the component branch the bug came from, then merge it into
the integration branch.

Trunk runs this before every push and passes Git's pre-push lines in
TRUNK_GIT_STDIN_FILE. Set AIDASH_ALLOW_INTEGRATION_COMMIT=1 to push such a
commit anyway, for example a temporary fix the component branch cannot take.
"""

import os
import subprocess
import sys

ZERO = "0" * 40
SUFFIX = "-final-integration"


def direct_commits(lines, git=None):
    """First-parent non-merge commits each push line adds to an integration branch."""
    git = git or (lambda *args: subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout)
    found = []
    for line in lines:
        parts = line.split()
        if len(parts) != 4:
            continue
        _, local, remote_ref, remote = parts
        if local == ZERO or not remote_ref.startswith("refs/heads/") or not remote_ref.endswith(SUFFIX):
            continue
        # A new remote branch is compared with every branch the remote already has.
        exclude = ["--remotes"] if remote == ZERO else [remote]
        rows = git("log", "--first-parent", "--no-merges", "--format=%h %s", local, "--not", *exclude)
        found.extend(f"{remote_ref.removeprefix('refs/heads/')}: {row}" for row in rows.splitlines() if row)
    return found


def main():
    if os.environ.get("AIDASH_ALLOW_INTEGRATION_COMMIT") == "1":
        return 0
    path = os.environ.get("TRUNK_GIT_STDIN_FILE")
    with open(path) if path else sys.stdin as stream:
        found = direct_commits(stream.read().splitlines())
    if not found:
        return 0
    print("An integration branch takes only merges. Commit the fix on the component branch", file=sys.stderr)
    print("the bug came from, then merge that branch here. Commits refused:", file=sys.stderr)
    for row in found:
        print("  " + row, file=sys.stderr)
    print("Set AIDASH_ALLOW_INTEGRATION_COMMIT=1 to push them anyway.", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())
