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
* usage: dispatch-ordered Usage Records with seconds (attempt start), outcome,
  input_tokens, cache_read_tokens, attempt_id, run_id, purpose and cache_diagnostic.
  Legacy records without identifiers only support descriptive totals.
* database: pg_stat_database counters at hours 0, 1, 2, 3. Include hour,
  database, postmaster_start, stats_reset, blks_hit, blks_read and deadlocks.

Keep lock, renewal, worker phase, host and provider logs alongside this export.
The throughput decision here is only one of the transaction release gates.
With --drive DIR, check the separate #1819 campaign. Use an immutable
Drive export and a JSON object with these fields instead of hourly rows.

* sha, roots (one ID per submission), items and attempts (independent ID
  inventories including all descendants), usage (as above plus root and model_id).
* books: frozen source path, sha256 and physical pages per book.
* settlements: root, item, task, receipt and terminal outcome (lower case).
* publications: root, item, task, receipt, book (source path), path, sha256,
  kind (ocr or skill). Supply inclusive first and last physical pages for
  each OCR span from independent read-back. All paths are relative to DIR.
* validated_skills: SHA-256 digests passed by the independent Skill validator.

Campaign status describes delivery reconciliation. The inventories, page
mapping and validator results must come from authorized observations. File
hashes alone cannot establish transcription accuracy or Skill quality.
Provider metrics have independent verdicts.

With --reader FILE, check one gpt-6-luna Item assigned pages 11–40
(#1512, #1496). FILE is its exported transcription. Supply:

* sha, model, item, run, source_digest (PDF SHA-256), outcome (lower case),
  receipt (Journal settlement ID) and reads (all successful page_image
  calls with item, run, source_digest, call ID in call and physical page in
  page). Replaying pixels during inference does not count as a new call.
* review: item, run, source_digest, sha256 of FILE, pages (one page and
  boolean verified per physical page) and boolean reread_loop. An independent
  reviewer compares each transcription with the source and checks the Run
  history for a loop. A legitimate second read alone is not a loop. Use null
  for absent review or unresolved verdicts.

Exit codes are 0 for pass, 1 for failure and 2 for inconclusive or bad input.
"""

import argparse
from collections import Counter, defaultdict
import hashlib
import json
import math
from pathlib import Path
import re
import sys

from fixed_task_evaluation import (
    pre_dispatch,
    prefix_metrics,
    settled_attempts,
    validate_previous_inputs,
)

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


def reconcile_usage(rows):
    """Check prior links across hour boundaries before grouping dispatches."""
    if not isinstance(rows, list):
        raise ValueError("expected a Usage Record array")
    for row in rows:
        if "attempt_id" in row and not (
            isinstance(row["attempt_id"], str) and row["attempt_id"].strip()
        ):
            raise ValueError("invalid attempt identity")
    records = settled_attempts(rows)
    if any(r.get("attempt_id") for r in records) and not all(
        r.get("attempt_id") for r in records
    ):
        raise ValueError("partial attempt identity inventory")
    if all(r.get("attempt_id") for r in records):
        validate_previous_inputs(records)
    return records


def provider_stats(usage):
    """A ratio of token totals weights a large prompt by its actual size."""
    cached = tokens = measured = invalid = 0
    outcomes = Counter()
    missing_ids = sum(not r.get("attempt_id") for r in usage)
    missing = sum(
        not row.get("cache_diagnostic") for row in usage if not pre_dispatch(row)
    )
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
        "missing_diagnostics": missing,
        "missing_ids": missing_ids,
        "pre_dispatch": sum(pre_dispatch(r) for r in usage),
        "cache": None if invalid or missing_ids else prefix_metrics(usage),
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
    records = reconcile_usage(trial["usage"])
    for row in records:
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
        "provider": provider_stats([r for batch in usage for r in batch]),
        "hour3_over_hour1": completed[2] / completed[0] if completed[0] else None,
        "status": status,
        "interruptions": holds,
        "violations": failures,
    }


def campaign(trial, drive, *, expected=(37, 11201)):
    """Reconcile the independent inventories with one committed Root (#1819)."""
    if not re.fullmatch(r"[0-9a-f]{40}", trial["sha"]):
        raise ValueError("expected the full commit SHA")
    failures, holds = [], []
    root = next(iter(trial["roots"]), None)
    if not isinstance(root, str) or not root.strip() or trial["roots"] != [root]:
        failures.append("expected one Root submission including recovery")

    def inventory(field):
        values = trial[field]
        if not isinstance(values, list) or not all(
            isinstance(v, str) and v.strip() for v in values
        ):
            raise ValueError(f"invalid {field} inventory")
        if not values or len(values) != len(set(values)):
            failures.append(f"empty or repeated {field}")
        return set(values)

    items, attempts = inventory("items"), inventory("attempts")
    records = reconcile_usage(trial["usage"])
    if {r.get("attempt_id") for r in records} != attempts:
        holds.append("usage does not match the attempt inventory")
    for row in records:
        if row["root"] != root:
            failures.append("foreign inference attempt")
        if row["outcome"] not in ("completed", "rejected", "unknown"):
            holds.append("unsettled inference attempt")

    settled, receipts, tasks = {}, {}, {}
    for row in trial["settlements"]:
        item, task, receipt = row["item"], row["task"], row["receipt"]
        if row["outcome"] not in ("completed", "failed", "cancelled"):
            holds.append("nonterminal item")
        if (
            row["root"] != root
            or item not in items
            or not all(isinstance(v, str) and v.strip() for v in (task, receipt))
        ):
            failures.append("unmatched settlement")
            continue
        if (
            settled.setdefault(item, row) != row
            or receipts.setdefault(receipt, item) != item
            or tasks.setdefault(task, item) != item
        ):
            failures.append("conflicting settlement")
    if settled.keys() != items:
        holds.append("outstanding items")

    seen_files = {}
    directory = drive.resolve(strict=True)

    def verified(row):
        path = Path(row["path"])
        actual = (directory / path).resolve()
        if (
            str(path) != row["path"]
            or ".." in path.parts
            or path.is_absolute()
            or not actual.is_relative_to(directory)
            or not actual.is_file()
        ):
            return False
        if actual not in seen_files:
            with actual.open("rb") as stream:
                seen_files[actual] = hashlib.file_digest(stream, "sha256").hexdigest()
        return actual.stat().st_size > 0 and seen_files[actual] == row["sha256"]

    books, pages, skills = {}, set(), set()
    for book in trial["books"]:
        count = book["pages"]
        if not nonnegative(count) or not count or count > expected[1]:
            raise ValueError("invalid physical page count")
        if book["path"] in books or not verified(book):
            failures.append("duplicate or unverified source")
        books[book["path"]] = count
    if (len(books), sum(books.values())) != expected:
        holds.append("incomplete source manifest")
    sources = set(seen_files.values())
    validated = set(trial["validated_skills"])
    for row in trial["publications"]:
        book = row["book"]
        owner = settled.get(row["item"])
        if (
            book not in books
            or not owner
            or owner["outcome"] != "completed"
            or any(owner[k] != row[k] for k in ("root", "task", "receipt"))
            or row["sha256"] in sources
            or not verified(row)
        ):
            failures.append("unverified Drive publication")
            continue
        if row["kind"] == "skill":
            if row["sha256"] in validated:
                skills.add(book)
            else:
                holds.append("no successful Skill validation for this version")
        elif row["kind"] == "ocr":
            first, last = row["first"], row["last"]
            if not (
                nonnegative(first)
                and nonnegative(last)
                and 1 <= first <= last <= books[book]
            ):
                raise ValueError("invalid physical page range")
            for page in range(first, last + 1):
                if (book, page) in pages:
                    failures.append("duplicate page delivery")
                pages.add((book, page))
        else:
            raise ValueError("unknown publication kind")
    if len(pages) != expected[1] or skills != books.keys():
        holds.append("missing pages or Skills")
    if not any(r["outcome"] == "completed" for r in records):
        holds.append("no completed inference")
    return {
        "sha": trial["sha"],
        "root": root,
        "books": len(books),
        "verified_pages": len(pages),
        "books_with_validated_skills": len(skills),
        "settlements": dict(Counter(row["outcome"] for row in settled.values())),
        "provider": provider_stats(records),
        "by_model": group_usage(records, "model_id"),
        "by_purpose": group_usage(records, "purpose"),
        "by_run": group_usage(records, "run_id"),
        "by_agent": group_usage(records, "agent_id"),
        "violations": failures,
        "interruptions": holds,
        "status": "fail" if failures else "inconclusive" if holds else "pass",
    }


def group_usage(records, field):
    groups = defaultdict(list)
    for row in records:
        groups[row.get(field) or "unknown"].append(row)
    return {key: provider_stats(rows) for key, rows in groups.items()}


def reader_trial(trial, output):
    """Score the specific 11–40 reader case independently of throughput."""
    if not re.fullmatch(r"[0-9a-f]{40}", trial["sha"]) or not re.fullmatch(
        r"[0-9a-f]{64}", trial["source_digest"]
    ):
        raise ValueError("expected a full commit SHA and source SHA-256")
    if trial["model"] != "gpt-6-luna":
        raise ValueError("this trial requires gpt-6-luna")
    scope = ("item", "run", "source_digest")
    if not all(isinstance(trial[k], str) and trial[k].strip() for k in scope):
        raise ValueError("missing reader identity")
    expected = set(range(11, 41))
    failures, holds = [], []
    if trial["outcome"] in ("failed", "cancelled"):
        failures.append("reader stopped without completing the item")
    elif trial["outcome"] != "completed":
        holds.append("reader has no final outcome")
    receipt = trial.get("receipt")
    if not isinstance(receipt, str) or not receipt.strip():
        holds.append("no Journal settlement receipt")

    calls = {}
    for row in trial["reads"]:
        call, page = row["call"], row["page"]
        if not isinstance(call, str) or not call.strip() or not nonnegative(page):
            raise ValueError("expected page_image call identity and physical page")
        if any(row[k] != trial[k] for k in scope) or page not in expected:
            failures.append("read outside the assigned item")
        elif calls.setdefault(call, page) != page:
            failures.append("conflicting page_image receipt")
    unread = expected.difference(calls.values())
    if unread and trial["outcome"] == "completed":
        failures.append("completed item left pages unread")

    verified, reviewed = set(), set()
    review = trial.get("review")
    if review is None:
        holds.append("no independent review")
    elif any(review[k] != trial[k] for k in scope):
        failures.append("review belongs to another reader or source")
    else:
        with output.open("rb") as stream:
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        if not output.stat().st_size or digest != review["sha256"]:
            failures.append("transcription differs from the reviewed file")
        else:
            for row in review["pages"]:
                page = row["page"]
                if not nonnegative(page) or page not in expected or page in reviewed:
                    failures.append("duplicate or out-of-range page review")
                    continue
                reviewed.add(page)
                if row["verified"] is True:
                    verified.add(page)
                elif row["verified"] is False:
                    failures.append(f"page {page} unverified")
            if verified != expected:
                holds.append("incomplete page verification")
        if review.get("reread_loop") is True:
            failures.append("reader entered a re-read loop")
        elif review.get("reread_loop") is not False:
            holds.append("re-read loop assessment missing")
    return {
        "sha": trial["sha"],
        "run": trial["run"],
        "item": trial["item"],
        "verified_pages": len(verified),
        "unread_pages": sorted(unread),
        "rereads": len(calls) - len(set(calls.values())),
        "violations": failures,
        "interruptions": holds,
        "status": "fail" if failures else "inconclusive" if holds else "pass",
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("export", type=Path)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--reader", type=Path, help="check a reviewed 30-page Luna transcription"
    )
    mode.add_argument(
        "--drive", type=Path, help="verify a 37-book campaign against a Drive export"
    )
    args = parser.parse_args()
    try:
        trial = json.loads(args.export.read_text(encoding="utf-8"))
        if args.reader:
            result = reader_trial(trial, args.reader)
        elif args.drive:
            result = campaign(trial, args.drive)
        else:
            result = summarize(trial)
    except (
        ValueError,
        KeyError,
        AttributeError,
        TypeError,
        OSError,
        OverflowError,
    ) as error:
        print(f"Invalid evidence: {error}", file=sys.stderr)
        return 2
    print(json.dumps(result, indent=2))
    return {"pass": 0, "fail": 1, "inconclusive": 2}[result["status"]]


if __name__ == "__main__":
    raise SystemExit(main())
