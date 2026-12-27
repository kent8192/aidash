#!/usr/bin/env python3
"""Measure one three-Space cold install on a dedicated rig (#909).

Run four times, once per configured Space limit (32, 128) and observed
host condition (busy, quiet). Leave unrelated workloads running. Point
--collector at the isolated gateway's Collector Prometheus export (ADR 0195).
Set OTEL_METRIC_EXPORT_INTERVAL to at most the sampling interval in ms.
Wait for pool gauges before starting. Supply a local launcher executable
that runs one cold install to completion in the named existing Space and
returns its exit code. It receives SPACE, TOOL and the JSON package manifest
as separate arguments. Use fresh directories and caches, disable lifecycle
scripts and keep the same registry snapshot in all four runs.

Example:
python3 scripts/egress_transaction_trial.py --limit 32 --load busy \
  --collector http://localhost:8889/metrics ./install-in-space one two three

JSON reports the actual load averages, concurrent connections, pool use,
and cumulative histogram differences per interval. Compare total lock and
store begin seconds, pool saturation and check frequency before selecting
a load reduction. A missing series is unknown. No setting is changed.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor, wait
import json
import math
import os
import re
import subprocess
import time
from urllib.request import urlopen

PACKAGES = ("next", "react", "react-dom", "typescript", "prisma", "eslint", "jest")
MANIFEST = json.dumps({"private": True, "dependencies": dict.fromkeys(PACKAGES, "*")})
TIMERS = ("host_connection_check", "debit", "refund", "budget_lock", "store_begin")
GAUGES = ("open_connections_total", "waiting_connections")
COUNTERS = (
    "debit_retries_total",
    "host_connection_failures_total",
    "settle_failures_total",
)
METRIC = re.compile(r"aidash_(egress|db_pool)_(\w+)(?:\{(.*)\})?\s+(\S+)(?:\s+\d+)?$")
LABEL = re.compile(r'(\w+)="((?:[^"\\]|\\.)*)"')


def parse(text):
    """Reject ambiguous targets instead of mixing replicas or leaking labels."""
    sample = {}
    for line in text.splitlines():
        match = METRIC.fullmatch(line)
        if not match:
            continue
        family, name, labels, value = match.groups()
        if family == "db_pool":
            if name not in ("connections", "max_connections"):
                continue
        elif name not in GAUGES + COUNTERS and not any(
            name == f"{timer}_seconds_{suffix}"
            for timer in TIMERS
            for suffix in ("sum", "count")
        ):
            continue
        tags = dict(LABEL.findall(labels or ""))
        key = name
        for tag in ("pool", "state", "operation", "kind", "stage", "outcome"):
            if tag in tags:
                key += "/" + tags[tag]
        number = float(value)
        if key in sample or not math.isfinite(number) or number < 0:
            raise ValueError(f"ambiguous or invalid series {name}")
        sample[key] = number
    if not any(key.startswith("max_connections/") for key in sample):
        raise ValueError("no pool capacity in Collector export")
    return sample


def interval(previous, current):
    """Compute deltas before averaging. Counters can appear on first use."""
    if previous.keys() - current.keys():
        raise ValueError("series disappeared during trial")
    gauges, deltas, timers = {}, {}, {}
    for key, value in current.items():
        name, _, label = key.partition("/")
        if name in GAUGES + ("connections", "max_connections"):
            gauges[key] = value
            continue
        delta = value - previous.get(key, 0)
        if delta < 0:
            raise ValueError("counter reset during trial")
        if name in COUNTERS:
            deltas[key] = delta
        else:
            timer, suffix = name.split("_seconds_")
            group = timer + ("/" + label if label else "")
            timers.setdefault(group, {})[suffix] = delta
    for timer in timers.values():
        if timer.keys() != {"sum", "count"}:
            raise ValueError("partial histogram")
        timer["mean"] = timer["sum"] / timer["count"] if timer["count"] else None
    return dict(gauges=gauges, counters=deltas, seconds=timers)


def measure(args):
    def scrape():
        with urlopen(args.collector, timeout=10) as response:
            return parse(response.read().decode())

    def install(space, tool):
        return subprocess.run(
            [args.launcher, space, tool, MANIFEST],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=900,
        ).returncode

    if len(set(args.spaces)) != 3 or not 0 < args.interval <= 60:
        raise ValueError(
            "supply distinct Spaces and a sampling interval of up to 60 seconds"
        )
    baseline = previous = scrape()
    start = time.monotonic()
    samples = []
    report = dict(
        limit=args.limit, load=args.load, load_start=os.getloadavg(), samples=samples
    )
    tools = ["pnpm", "pnpm", "bun"]
    with ThreadPoolExecutor(max_workers=3) as pool:
        jobs = [
            pool.submit(install, space, tool) for space, tool in zip(args.spaces, tools)
        ]
        while True:
            final = all(job.done() for job in jobs)
            if final:
                # Let the final OTLP export reach the Collector.
                time.sleep(args.interval)
            else:
                wait(jobs, timeout=args.interval)
            current = scrape()
            samples.append(
                dict(
                    elapsed=time.monotonic() - start,
                    load=os.getloadavg(),
                    **interval(previous, current),
                )
            )
            previous = current
            if final:
                break
    report["installs"] = [dict(tool=t, exit=j.result()) for t, j in zip(tools, jobs)]
    report["total"] = interval(baseline, current)
    report["missing"] = [
        name
        for name in TIMERS
        if not any(
            key.partition("/")[0] == name and row["count"] > 0
            for key, row in report["total"]["seconds"].items()
        )
    ]
    if not any(row["gauges"].get("open_connections_total", 0) > 0 for row in samples):
        report["missing"].append("active tunnel sample")
    for key in current:
        if key.startswith("max_connections/"):
            pool = key.split("/")[1]
            for state in ("idle", "in_use"):
                gauge = f"connections/{pool}/{state}"
                if gauge not in current:
                    report["missing"].append(gauge)
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--limit", required=True, type=int, choices=(32, 128))
    parser.add_argument("--load", required=True, choices=("busy", "quiet"))
    parser.add_argument("--collector", required=True)
    parser.add_argument("--interval", type=float, default=5)
    parser.add_argument("launcher")
    parser.add_argument("spaces", nargs=3)
    try:
        report = measure(parser.parse_args())
    except (OSError, subprocess.TimeoutExpired) as error:
        parser.error(f"measurement failed ({type(error).__name__})")
    except ValueError as error:
        parser.error(str(error))
    print(json.dumps(report, indent=2))
    if any(row["exit"] for row in report["installs"]):
        return 1
    return 2 if report["missing"] else 0


if __name__ == "__main__":
    raise SystemExit(main())
