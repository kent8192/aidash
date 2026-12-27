"""Summarize a campaign samples.jsonl and optional original and rotated logs.

Pass one path per log, excluding replayed incident reports. No message text
or authorization material is printed.
"""

import argparse
import hashlib
from tempfile import NamedTemporaryFile
import json
import math
import os
from pathlib import Path
import re
import time
from uuid import UUID


def summarize(samples, root, now, max_age):
    latest = None
    error = False
    malformed = 0
    failed_at = -math.inf
    for line in samples:
        epoch = None
        try:
            row = json.loads(line)
            stamp = row["epoch"]
            if not math.isfinite(stamp) or stamp > now:
                raise ValueError
            epoch = stamp
            if row.get("error"):
                failed_at = max(failed_at, epoch)
                error = error or latest is None or failed_at >= latest[0]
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
                # A null list was not reported; an empty one is a measured zero.
                usage = counts.get("usage")
                if usage is not None and not isinstance(usage, list):
                    raise ValueError
                cache = None if usage is None else []
                for entry in usage or []:
                    # Keep missing reports distinct from measured zero hits.
                    cache.append({key: entry[key] for key in (
                        "upstream_model", "purpose", "outcome", "n", "inputs", "hits", "reported"
                    )})
                latest = (epoch, groups, cache)
                error = epoch <= failed_at
        except (ValueError, KeyError, TypeError, AttributeError):
            malformed += 1
            error = True
            if epoch is not None:
                failed_at = max(failed_at, epoch)
    age = now - latest[0] if latest else None
    available = latest is not None and age <= max_age and not error
    counted = available and latest[1] is not None
    return {
        "age_seconds": age,
        "cache": latest[2] if available else None,
        "collector_error": error,
        "malformed_rows": malformed,
        "run_groups": len(latest[1]) if counted else None,
        "runs": sum(group["n"] for group in latest[1]) if counted else None,
    }


def fingerprint(stream, end):
    # Detect copy-truncate even if the log has already grown past the cursor.
    stream.seek(max(0, end - 4096))
    return hashlib.sha256(stream.read(end - stream.tell())).hexdigest()


def count_events(paths, offsets=None):
    previous = json.loads(offsets.read_text()) if offsets and offsets.exists() else {}
    current = {}
    pattern = re.compile(rb"\b(?:WARN|ERROR|WARNING|Traceback)\b|panicked at|deadlock detected|settlement deferred")
    for path in paths:
        with path.open("rb") as stream:
            stat = os.fstat(stream.fileno())
            identity = f"{stat.st_dev}:{stat.st_ino}"
            if identity in current:
                continue
            cursor = previous.get(identity)
            count = 0
            if cursor and cursor["end"] <= stat.st_size and (
                fingerprint(stream, cursor["end"]) == cursor["fingerprint"]
            ):
                count = cursor["count"]
            else:
                stream.seek(0)
            end = stream.tell()
            for line in stream:
                if not line.endswith(b"\n"):
                    break
                count += bool(pattern.search(line))
                end = stream.tell()
            current[identity] = dict(end=end, count=count, fingerprint=fingerprint(stream, end))
    if offsets and current:
        with NamedTemporaryFile("w", dir=offsets.parent, delete=False) as tmp:
            json.dump(current, tmp)
        Path(tmp.name).replace(offsets)
    return sum(row["count"] for row in current.values()) if current else None


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("samples", type=Path)
    parser.add_argument("--root", type=UUID, required=True)
    parser.add_argument("--max-age", type=int, required=True)
    parser.add_argument("--log", type=Path, action="append", default=[])
    parser.add_argument("--offsets", type=Path, help="Persist log positions and counts across reports")
    args = parser.parse_args()
    if args.offsets and args.offsets.resolve() in {p.resolve() for p in [args.samples, *args.log]}:
        parser.error("offsets must be separate from inputs")
    with args.samples.open() as stream:
        report = summarize(stream, args.root, time.time(), args.max_age)
    report["warning_or_error_lines"] = count_events(args.log, args.offsets)
    print(json.dumps(report, allow_nan=False))
