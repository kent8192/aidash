"""Summarize a campaign samples.jsonl and optional original and rotated logs.

Pass one path per log, excluding replayed incident reports. No message text
or authorization material is printed.
"""

import argparse
import json
import math
from pathlib import Path
import re
import time
from uuid import UUID


def summarize(samples, root, now, max_age):
    latest = None
    error = False
    malformed = 0
    for line in samples:
        try:
            row = json.loads(line)
            epoch = row["epoch"]
            if not math.isfinite(epoch) or epoch > now:
                raise ValueError
            if row.get("error"):
                error = True
                continue
            if "counts" not in row:
                continue
            counts = row["counts"]
            if UUID(counts["root"]) != root:
                continue
            groups = counts["runs"]
            if groups is not None and (not isinstance(groups, list) or any(
                type(group["n"]) is not int or group["n"] < 0 for group in groups
            )):
                raise ValueError
            if latest is None or epoch > latest[0]:
                latest = (epoch, groups or [])
                error = False
        except (ValueError, KeyError, TypeError, AttributeError):
            malformed += 1
            error = True
    age = now - latest[0] if latest else None
    available = latest is not None and age <= max_age and not error
    return {
        "age_seconds": age,
        "collector_error": error,
        "malformed_rows": malformed,
        "run_groups": len(latest[1]) if available else None,
        "runs": sum(group["n"] for group in latest[1]) if available else None,
    }


def count_events(paths):
    # Count source records, not repeated scans of the collector's incident file.
    seen = set()
    total = 0
    pattern = re.compile(rb"\b(?:WARN|ERROR|WARNING|Traceback)\b|panicked at|deadlock detected|settlement deferred")
    for path in paths:
        stat = path.stat()
        identity = (stat.st_dev, stat.st_ino)
        if identity in seen:
            continue
        seen.add(identity)
        with path.open("rb") as stream:
            total += sum(bool(pattern.search(line)) for line in stream)
    return total if seen else None


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("samples", type=Path)
    parser.add_argument("--root", type=UUID, required=True)
    parser.add_argument("--max-age", type=int, required=True)
    parser.add_argument("--log", type=Path, action="append", default=[])
    args = parser.parse_args()
    with args.samples.open() as stream:
        report = summarize(stream, args.root, time.time(), args.max_age)
    report["warning_or_error_lines"] = count_events(args.log)
    print(json.dumps(report, allow_nan=False))
