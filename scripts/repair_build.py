"""Run a benchmark repair build on dedicated storage (macOS or Linux).

python3 scripts/repair_build.py --workspace /path/to/build-root \
    --journal /path/to/journal --reserve-gib 30 -p aidash-server

The reserve is a stop threshold, not a quota. Use an existing build root.
"""

import argparse
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time


def check_reserve(journal, reserve):
    free = shutil.disk_usage(journal).free
    if free < reserve:
        raise RuntimeError(f"journal has {free} bytes free, requires {reserve}")


def group_has_work(job):
    """Whether any live process is left in the job's private group."""
    job.poll()
    try:
        os.killpg(job.pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        # macOS answers EPERM for a group that holds only zombies.
        return False
    return True


def end_group(job, seconds=5):
    """Stop everything this invocation started, including children that ignore SIGTERM."""
    for sig in (signal.SIGTERM, signal.SIGKILL):
        if not group_has_work(job):
            break
        try:
            os.killpg(job.pid, sig)
        except (ProcessLookupError, PermissionError):
            break
        deadline = time.monotonic() + seconds
        while group_has_work(job) and time.monotonic() < deadline:
            time.sleep(0.05)
    if group_has_work(job):
        print(f"process group {job.pid} survived SIGKILL", file=sys.stderr, flush=True)
    else:
        job.wait()


def build(root, journal, reserve, package, *, interrupted=lambda: None):
    def check_interruption():
        if signum := interrupted():
            raise SystemExit(128 + signum)

    def monitor(command, stdout=None):
        check_interruption()
        job = subprocess.Popen(command, env=env, stdout=stdout, start_new_session=True)
        try:
            while True:
                check_interruption()
                try:
                    code = job.wait(timeout=1)
                    check_interruption()
                    break
                except subprocess.TimeoutExpired:
                    check_reserve(journal, reserve)
            check_reserve(journal, reserve)
            if not group_has_work(job):
                return code
            raise RuntimeError(f"Cargo exited with {code} but group {job.pid} still has work")
        except BaseException:
            # Only signal this invocation's private group, never a shared cache daemon.
            end_group(job)
            raise

    root = root.resolve(strict=True)
    journal = journal.resolve(strict=True)
    if not root.is_dir() or not journal.is_dir() or reserve <= 0:
        raise ValueError("supply existing directories and a positive reserve")
    paths = {"target_directory": root / "target", "build_directory": root / "build"}
    # A compiler cache daemon can start rustc outside the group we monitor.
    # Empty overrides also disable wrappers from Cargo configuration files.
    env = dict(os.environ, CARGO_TARGET_DIR=str(paths["target_directory"]),
               CARGO_BUILD_BUILD_DIR=str(paths["build_directory"]),
               RUSTC_WRAPPER="", RUSTC_WORKSPACE_WRAPPER="")
    # A pipe held by a surviving descendant could block EOF after Cargo exits.
    command = ["cargo", "metadata", "--format-version", "1", "--no-deps"]
    with tempfile.TemporaryFile(dir=root) as output:
        if code := monitor(command, output):
            raise subprocess.CalledProcessError(code, command)
        output.seek(0)
        metadata = json.load(output)
    for key, expected in paths.items():
        actual = metadata.get(key)
        if not actual or Path(actual).resolve() != expected:
            raise RuntimeError(f"{key}: expected {expected}, got {actual}")
        print(f"{key}: {actual}", flush=True)
    print(f"journal: {journal} (device {journal.stat().st_dev})", flush=True)
    check_reserve(journal, reserve)
    return monitor(["cargo", "build", "-p", package])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--workspace", type=Path, required=True)
    parser.add_argument("--journal", type=Path, required=True)
    parser.add_argument("--reserve-gib", type=int, required=True)
    parser.add_argument("-p", "--package", required=True)
    args = parser.parse_args()
    # A signal during Popen must not strand a child before we own its PID.
    # Record it and unwind from inside the monitored region, including when
    # another signal arrives during cleanup.
    stopped = None

    def interrupt(signum, frame):
        nonlocal stopped
        stopped = signum

    for sig in (signal.SIGHUP, signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, interrupt)
    return build(args.workspace, args.journal, args.reserve_gib * 2**30, args.package,
                 interrupted=lambda: stopped)


if __name__ == "__main__":
    sys.exit(main())
