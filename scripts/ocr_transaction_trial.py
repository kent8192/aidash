#!/usr/bin/env python3
"""Summarize a three-hour single-book OCR trial (#1737).

Run this offline against a sanitized JSON export. Include the source commit,
book SHA-256, physical page count, model, authentication method (no secrets),
concurrency, covered seconds, interruptions, exhaustion and safety violations.
Supply the following arrays, with times relative to the same UTC origin.

* submitted: one row per committed Item, with item, page and source_digest
  from the original request. Include pending and unsuccessful Items.
* completions: seconds, page, item, task from committed successful settlements
  joined to the original page request and the final completed projection. Include
  the Journal receipt (Subnode and sequence) to distinguish repeated reads of
  one settlement from two committed settlements for the same Task. Older
  exports without receipts report the ratio but cannot certify a pass.
* usage: seconds (attempt start), outcome, input_tokens and cache_read_tokens.
* database: pg_stat_database counters at hours 0, 1, 2, 3. Include hour,
  database, postmaster_start, stats_reset, blks_hit, blks_read and deadlocks.

Keep lock, renewal, worker phase, host and provider logs alongside this export.
The throughput decision here is only one of the transaction release gates.
Exit codes are 0 for pass, 1 for failure and 2 for inconclusive or bad input.
"""

import argparse
from collections import Counter
import json
import math
from pathlib import Path
import re
import sys

HOUR = 3600
END = 3 * HOUR


def nonnegative(value):
    return type(value) is int and value >= 0


def window(row):
    seconds = row["seconds"]
    if type(seconds) not in (int, float) or not math.isfinite(seconds):
        raise ValueError("missing or invalid observation time")
    return int(seconds // HOUR) if 0 <= seconds < END else None


def database_delta(start, end):
    """A cache reset, restart or missing boundary cannot provide an interval."""
    if not start or not end:
        return None
    for key in ("database", "postmaster_start", "stats_reset"):
        if key not in start or key not in end or start[key] != end[key]:
            return None
    if not start["database"] or not start["postmaster_start"]:
        return None
    counts = {}
    for key in ("blks_hit", "blks_read", "deadlocks"):
        if not nonnegative(start.get(key)) or not nonnegative(end.get(key)):
            return None
        counts[key] = end[key] - start[key]
        if counts[key] < 0:
            return None
    total = counts["blks_hit"] + counts["blks_read"]
    counts["buffer_hit_ratio"] = counts["blks_hit"] / total if total else None
    return counts


def provider_stats(usage):
    """A ratio of token totals weights a large prompt by its actual size."""
    cached = tokens = measured = invalid = 0
    outcomes = Counter()
    for row in usage:
        outcomes[row["outcome"]] += 1
        if row["outcome"] != "completed":
            continue
        read, total = row.get("cache_read_tokens"), row.get("input_tokens")
        if read is None or total is None:
            continue
        if not nonnegative(read) or not nonnegative(total) or read > total:
            invalid += 1
            continue
        if total:
            measured += 1
            cached += read
            tokens += total
    return {
        "outcomes": dict(outcomes),
        "measured": measured,
        "invalid": invalid,
        "cached_tokens": cached,
        "measured_input_tokens": tokens,
        "input_cache_ratio": cached / tokens if tokens else None,
    }


def submitted_pages(trial, failures, holds):
    """Require one independent request for every physical page in this book."""
    requested = {}
    seen = set()
    for row in trial.get("submitted", []):
        item = row["item"]
        page, digest = row.get("page"), row.get("source_digest")
        if not isinstance(item, str) or not item:
            raise ValueError("expected a submitted Item identifier")
        if item in seen:
            failures.append(f"duplicate Item {item}")
        seen.add(item)
        if digest and digest != trial["book_sha256"]:
            failures.append(f"wrong source for Item {item}")
        if page is None or not digest:
            holds.append(f"cannot verify request for Item {item}")
        if page is None:
            continue
        if not nonnegative(page) or not 1 <= page <= trial["page_count"]:
            failures.append(f"invalid page for Item {item}")
        elif page in requested:
            failures.append(f"duplicate request for page {page}")
        else:
            requested[page] = item
    if len(requested) != trial["page_count"]:
        holds.append("missing full-book enrollment")
    return requested


def summarize(trial):
    if not re.fullmatch(r"[0-9a-f]{40}", trial["sha"]):
        raise ValueError("expected the full commit SHA")
    if not re.fullmatch(r"[0-9a-f]{64}", trial["book_sha256"]):
        raise ValueError("expected one full book digest")
    if not trial["model"] or not trial["authentication"]:
        raise ValueError("identify the model and authentication method")
    if not nonnegative(trial["page_count"]) or not trial["page_count"]:
        raise ValueError("expected a physical page count")
    if (
        not nonnegative(trial["covered_seconds"])
        or type(trial["exhausted"]) is not bool
    ):
        raise ValueError("invalid coverage or exhaustion flag")
    if not all(isinstance(trial[key], list) for key in ("interruptions", "violations")):
        raise ValueError("report interruptions and safety violations explicitly")
    failures = list(trial["violations"])
    holds = list(trial["interruptions"])
    if trial["concurrency"] != 8:
        holds.append("requires concurrency eight")
    if trial["covered_seconds"] < END:
        holds.append("incomplete three-hour window")
    requested = submitted_pages(trial, failures, holds)
    completed = [0, 0, 0]
    pages, items, tasks = {}, {}, {}
    receipts = {}
    missing_receipts = set()
    for row in sorted(trial["completions"], key=lambda value: value["seconds"]):
        hour = window(row)
        if hour is None:
            continue
        page, item, task = row["page"], row["item"], row["task"]
        if (
            not nonnegative(page)
            or not 1 <= page <= trial["page_count"]
            or not item
            or not task
        ):
            raise ValueError("a completed item needs a valid source page and Task")
        receipt = row.get("receipt")
        if receipt is None:
            missing_receipts.add(page)
        else:
            if not isinstance(receipt, str) or not receipt.strip():
                raise ValueError("expected a Journal receipt identifier")
            owner = receipts.setdefault(receipt, (page, item, task))
            if owner != (page, item, task):
                failures.append(f"receipt reused across completions for page {page}")
                continue
        if page in pages:
            previous_item, previous_task, previous_receipt = pages[page]
            if (item, task) == (previous_item, previous_task) and (
                receipt is None or previous_receipt in (None, receipt)
            ):
                # Keep any known identity across mixed legacy and current reads.
                pages[page] = (item, task, receipt or previous_receipt)
                continue
        if page in requested and requested[page] != item:
            failures.append(f"wrong Item completed page {page}")
            continue
        if page in pages or item in items or task in tasks:
            failures.append(f"conflicting completion for page {page}")
            continue
        pages[page] = (item, task, receipt)
        items[item] = tasks[task] = page
        completed[hour] += 1
    if missing_receipts:
        holds.append(f"missing Journal receipts for {len(missing_receipts)} pages")
    if trial["exhausted"] or len(pages) == trial["page_count"]:
        holds.append("workload exhausted")
    if not completed[0]:
        holds.append("no first-hour completions")
    usage = [[], [], []]
    for row in trial["usage"]:
        if (hour := window(row)) is not None:
            usage[hour].append(row)
    snapshots = {}
    for row in trial["database"]:
        point = row["hour"]
        if not nonnegative(point) or point > 3 or point in snapshots:
            raise ValueError("ambiguous database snapshot")
        snapshots[point] = row
    hours = []
    for i, count in enumerate(completed):
        delta = database_delta(snapshots.get(i), snapshots.get(i + 1))
        hours.append(
            {
                "hour": i + 1,
                "completed": count,
                "database": delta,
                "provider": provider_stats(usage[i]),
            }
        )
    if failures:
        status = "fail"
    elif holds:
        status = "inconclusive"
    else:
        status = "pass" if 10 * completed[2] >= 7 * completed[0] else "fail"
    return {
        "sha": trial["sha"],
        "submitted_pages": len(requested),
        "page_count": trial["page_count"],
        "hours": hours,
        "hour3_over_hour1": completed[2] / completed[0] if completed[0] else None,
        "status": status,
        "interruptions": holds,
        "violations": failures,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("export", type=Path)
    args = parser.parse_args()
    try:
        result = summarize(json.loads(args.export.read_text(encoding="utf-8")))
    except (ValueError, KeyError, TypeError, OSError) as error:
        print(f"Invalid evidence: {error}", file=sys.stderr)
        return 2
    print(json.dumps(result, indent=2))
    return {"pass": 0, "fail": 1, "inconclusive": 2}[result["status"]]


if __name__ == "__main__":
    raise SystemExit(main())
