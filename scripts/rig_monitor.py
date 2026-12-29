"""Watch local campaign processes without starting services or submitting work.

Use the directory containing opened.json and submitted. Supply current PIDs
on every restart. Only fresh samples for this root report a Run count. The STOP marker ends observation. Read the JSON lines on
stdout for per-process identity and sample age. A missing process alone says
nothing about its exit cause.
"""

import argparse
import fcntl
import json
from pathlib import Path
import subprocess
import time
from uuid import UUID

from rig_report import summarize


def identity(pid):
    if pid <= 0:
        raise ValueError("expected a positive PID")
    result = subprocess.run(["ps", "-p", str(pid), "-o", "stat=,lstart="],
                            capture_output=True, text=True, timeout=5)
    if result.returncode == 1 and not result.stdout.strip() and not result.stderr:
        return None
    result.check_returncode()
    state, started = result.stdout.strip().split(maxsplit=1)
    return None if state.startswith("Z") else started


def root_of(home):
    if not (home / "submitted").is_file():
        raise ValueError("missing submission marker")
    return UUID(json.loads((home / "opened.json").read_text())["id"])


def observe(home, root, processes, interval, max_age=300):
    with (home / ".observation.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if any(pid <= 0 for pid in processes.values()):
            raise ValueError("expected a positive PID")
        initial = {}
        while not (home / "STOP").exists():
            if root_of(home) != root:
                raise ValueError("campaign root mismatch")
            states = {}
            for role, pid in processes.items():
                try:
                    current = identity(pid)
                    # A failed probe isn't evidence of process loss, even at startup.
                    initial.setdefault(role, current)
                    states[role] = ("missing" if not current else
                                    "present" if current == initial[role] else "replaced")
                except (OSError, subprocess.SubprocessError, ValueError):
                    states[role] = "unknown"
            try:
                age = time.time() - (home / "samples.jsonl").stat().st_mtime
            except OSError:
                age = None
            # A fresh mtime can be another campaign or a collector error.
            # Read only the original root's observations, never start a session.
            try:
                with (home / "samples.jsonl").open() as samples:
                    report = summarize(samples, root, time.time(), max_age)
            except (OSError, UnicodeError):
                report = {"age_seconds": None, "runs": None, "collector_error": True}
            if root_of(home) != root:
                raise ValueError("campaign root mismatch")
            yield {"root": str(root), "processes": states, "sample_file_age_seconds": age,
                   "sample_age_seconds": report["age_seconds"], "runs": report["runs"],
                   "collector_error": report["collector_error"]}
            time.sleep(interval)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("home", type=Path)
    parser.add_argument("--root", type=UUID, required=True)
    parser.add_argument("--max-age", type=int, default=300, help="maximum sample age in seconds")
    roles = ["supervisor", "worker", "server"]
    for role in roles:
        parser.add_argument("--" + role, type=int, required=True)
    args = parser.parse_args()
    try:
        for row in observe(args.home, args.root, {r: getattr(args, r) for r in roles}, 5, args.max_age):
            print(json.dumps(row), flush=True)
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Observation failed: {error}\n")


if __name__ == "__main__":
    main()
