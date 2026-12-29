#!/usr/bin/env python3
"""Compare two collaboration (conducted_scenarios) executables built with the same queue trial.

Build each with cargo test -p aidash-server --test collaboration --no-run
and retain separate copies. Apply only the measuring fixture to an older base.
Run on an idle host with the test PostgreSQL image available.

    python3 scripts/transaction_trials.py BASE_EXE CANDIDATE_EXE private/queue-run \
        --base-sha SHA --candidate-sha SHA

The five adjacent pairs alternate order. Each process creates a fresh database.
A run failing a functional assertion, a timeout or missing measurements cannot
pass. This checks normal queue throughput and cross-Tenant HTTP latency. The
race suite and the sustained OCR workload are independent acceptance checks.
"""

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import re
import statistics
import subprocess
import time

TEST = "conducted_scenarios::scenarios::scaling::measure_queue_and_unrelated_tenant"
MIN_SAMPLES = 200
PAIRS = 5
ORDER = [("base", "candidate") if n % 2 == 0 else ("candidate", "base") for n in range(PAIRS)]


def summarize(trial):
    if (trial["items"], trial["completed"]) != (32, 4):
        raise ValueError("unexpected workload")
    times = sorted(trial["observer_us"])
    if len(times) < MIN_SAMPLES:
        raise ValueError(f"only {len(times)} warm samples, need {MIN_SAMPLES}")
    durations = [trial[key] for key in ("elapsed_us", "dispatch_us", "observer_first_us")]
    if any(type(t) is not int or t <= 0 for t in durations + times):
        raise ValueError("each duration must be a positive integer in microseconds")
    if trial["dispatch_us"] > trial["elapsed_us"]:
        raise ValueError("dispatch outlasted the trial")
    return {
        "items_per_second": trial["completed"] * 1_000_000 / trial["elapsed_us"],
        "observer_count": len(times),
        "observer_first_us": trial["observer_first_us"],
        "dispatch_us": trial["dispatch_us"],
        **{f"p{p}_us": times[math.ceil(p * len(times) / 100) - 1] for p in (50, 95, 99)},
        "max_us": times[-1],
    }


def compare(pairs):
    if len(pairs) != PAIRS:
        raise ValueError("expected five full pairs")
    ratios = {
        key: [pair["candidate"][key] / pair["base"][key] for pair in pairs]
        for key in ("items_per_second", "p99_us")
    }
    medians = {key: statistics.median(values) for key, values in ratios.items()}
    return {
        "pairs": pairs,
        "ratios": ratios,
        "median_ratios": medians,
        "passed": medians["items_per_second"] >= 0.95 and medians["p99_us"] <= 1.10,
    }


def identify(executable, revision):
    if not re.fullmatch(r"[a-f0-9]{40}", revision):
        raise ValueError("supply the full git commit of each build")
    with executable.open("rb") as binary:
        digest = hashlib.file_digest(binary, "sha256").hexdigest()
    return {"git_sha": revision, "sha256": digest}


def run(executable, directory, name):
    log = directory / f"{name}.log"
    environment = os.environ.copy()
    environment.setdefault("RUST_MIN_STACK", "8388608")
    with log.open("x") as output:
        subprocess.run(
            [executable, "--ignored", "--exact", TEST, "--nocapture", "--test-threads=1"],
            stdout=output,
            stderr=subprocess.STDOUT,
            timeout=900,
            env=environment,
            check=True,
        )
    lines = [line for line in log.read_text().splitlines() if "AIDASH_QUEUE_TRIAL " in line]
    if len(lines) != 1:
        raise ValueError(f"expected one measurement in {log}, found {len(lines)}")
    return summarize(json.loads(lines[0].split("AIDASH_QUEUE_TRIAL ", 1)[1]))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--base-sha", required=True)
    parser.add_argument("--candidate-sha", required=True)
    args = parser.parse_args()
    paths = {"base": args.base.resolve(), "candidate": args.candidate.resolve()}
    builds = {
        "base": identify(paths["base"], args.base_sha),
        "candidate": identify(paths["candidate"], args.candidate_sha),
    }
    args.output.mkdir(mode=0o700, parents=True)
    manifest = {
        "builds": builds,
        "minimum_warm_samples": MIN_SAMPLES,
        "order": ORDER,
        "host": platform.platform(),
        "cpus": os.cpu_count(),
        "start": time.time(),
    }
    (args.output / "manifest.json").write_text(json.dumps(manifest, indent=2))
    pairs = []
    for n, order in enumerate(ORDER, 1):
        pair = {}
        for role in order:
            name = f"{n}-{role}"
            # A rebuild during the campaign invalidates the comparison.
            if identify(paths[role], builds[role]["git_sha"]) != builds[role]:
                raise ValueError(f"{role} executable changed during the run")
            observation = {"start": time.time(), "load": os.getloadavg()}
            pair[role] = dict(observation, **run(paths[role], args.output, name))
            print(name, pair[role], flush=True)
        pairs.append(pair)
    result = compare(pairs)
    (args.output / "summary.json").write_text(json.dumps(result, indent=2))
    print(result["median_ratios"])
    return 0 if result["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
