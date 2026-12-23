"""Compare synthetic Native Run message projections. Dry-run unless --execute.

Generate the 24 matched requests with the summary_replay Rust example. Only
its synthetic fixture may be sent. Never pass production traces to this probe.
"""

import argparse
import collections
import hashlib
import json
import os
import secrets
import statistics
import time
import urllib.request
from pathlib import Path

ARMS = ("head", "tail", "append")
MODEL = "deepseek/deepseek-v4.1-flash-1017"
STEPS = 8
# Review any fixture changes before sending them to a paid external route.
FIXTURE_SHA256 = "6ed8591f70ea68f24d30aa78558160723987852c9816c2bde84d9f8c43fd553d"


def fixture_digest(records):
    digest = hashlib.sha256()
    for record in records:
        digest.update(json.dumps(record, sort_keys=True, separators=(",", ":")).encode() + b"\n")
    return digest.hexdigest()


def common_bytes(previous, body):
    """Byte prefix of canonical model messages, excluding unrelated wire settings."""

    def encode(value):
        return json.dumps(value["messages"], separators=(",", ":"), ensure_ascii=False).encode()

    a, b = encode(previous), encode(body)
    return next((i for i, (x, y) in enumerate(zip(a, b)) if x != y), min(len(a), len(b)))


def totals(rows):
    known = [r for r in rows if r.get("read") is not None and r.get("input") is not None]
    count = sum(r["input"] for r in known)
    read = sum(r["read"] for r in known)
    return {
        "n": len(rows),
        "measured": len(known),
        "input": count if known else None,
        "read": read if known else None,
        "hit": read / count if count else None,
        "uncached": count - read if known else None,
        "unmatched": sum(not r["matched"] for r in rows),
        "incorrect": sum(r["matched"] and not r["correct"] for r in rows),
    }


def report(rows):
    result = {}
    for arm in ARMS:
        samples = [r for r in rows if r["arm"] == arm]
        groups = collections.defaultdict(list)
        times = collections.defaultdict(list)
        for r in samples:
            times[r["repeat"]].append(r["seconds"])
            if r["step"]:
                event = (
                    ("both" if r["update"] else "compact")
                    if r["compact"]
                    else ("update" if r["update"] else "neither")
                )
                gap = "long" if r["gap"] >= 2 else "short"
                groups[event].append(r)
                groups[f"{event}_{gap}"].append(r)
        overall = totals(samples)
        expected = {(repeat, step) for repeat in range(len(ARMS)) for step in range(STEPS)}
        complete = (
            len(samples) == len(expected)
            and {(r["repeat"], r["step"]) for r in samples} == expected
            and overall["measured"] == len(samples)
            and not overall["unmatched"]
        )
        result[arm] = {
            "overall": overall,
            "groups": {k: totals(v) for k, v in groups.items()},
            "median_seconds": statistics.median(sum(t) for t in times.values())
            if complete
            else None,
        }
    base = result["head"]
    routes = {(r.get("provider"), r.get("model"), r.get("effort")) for r in rows if r["matched"]}
    schedules = [
        {(r["repeat"], r["step"], r["update"], r["compact"]) for r in rows if r["arm"] == arm}
        for arm in ARMS
    ]
    if (
        len(routes) != 1
        or not all(next(iter(routes))[:2])
        or any(result[arm]["median_seconds"] is None for arm in ARMS)
        or any(schedule != schedules[0] for schedule in schedules)
    ):
        result["winner"] = None
        return result

    def eligible(arm):
        candidate = result[arm]
        for item in (base, candidate):
            if item["groups"].get("update", {}).get("hit") is None:
                return False
        return (
            not candidate["overall"]["incorrect"]
            and candidate["median_seconds"] <= 1.10 * base["median_seconds"]
            and candidate["overall"]["uncached"] <= base["overall"]["uncached"]
            and candidate["groups"]["update"]["hit"] > base["groups"]["update"]["hit"]
        )

    result["winner"] = max(
        filter(eligible, ARMS[1:]), key=lambda a: result[a]["groups"]["update"]["hit"], default=None
    )
    return result


def dispatch(body, effort):
    data = json.dumps(
        dict(
            body,
            model=MODEL,
            reasoning=({"effort": effort} if effort else {"enabled": False}),
            provider={"only": ["fireworks/ultrafast"], "allow_fallbacks": False, "zdr": True},
            transforms=[],
            max_tokens=768 if effort else 96,
            temperature=0,
            response_format={"type": "json_object"},
        )
    ).encode()
    request = urllib.request.Request(
        "https://openrouter.ai/api/v1/chat/completions",
        data=data,
        headers={
            "Content-Type": "application/json",
            "Authorization": "Bearer " + os.environ["OPENROUTER_API_KEY"],
        },
    )
    with urllib.request.urlopen(request, timeout=60) as response:
        return json.load(response)


def replay(fixtures, stream, execute, effort):
    rows = []
    for repeat in range(len(ARMS)):
        for arm in ARMS[repeat:] + ARMS[:repeat]:
            previous = None
            last_start = None
            # Do not prime another arm's prefix. The salt has the same length everywhere.
            salt = secrets.token_hex(12)
            for step in range(STEPS):
                fixture = fixtures[arm, step]
                body = fixture["body"]
                body["messages"][0]["content"] = salt + "\n" + fixture["system"]
                row = {k: fixture[k] for k in ("arm", "step", "compact", "update")}
                row.update(
                    repeat=repeat,
                    effort=effort,
                    prefix=common_bytes(previous, body) if previous else None,
                )
                previous = body
                if execute:
                    if step == 5:
                        time.sleep(2.1)
                    start = time.monotonic()
                    row.update(
                        gap=start - last_start if last_start is not None else None, matched=False
                    )
                    last_start = start
                    try:
                        response = dispatch(body, effort)
                        if response.get("error") or not response.get("choices"):
                            raise ValueError("provider returned no completion")
                    except (OSError, ValueError) as error:
                        row.update(error=type(error).__name__, status=getattr(error, "code", None))
                    else:
                        usage = response.get("usage") or {}
                        choice = response["choices"][0]
                        try:
                            answer = json.loads((choice.get("message") or {}).get("content") or "")
                        except (TypeError, ValueError):
                            answer = None
                        row.update(
                            matched=True,
                            model=response.get("model"),
                            input=usage.get("prompt_tokens"),
                            read=(usage.get("prompt_tokens_details") or {}).get("cached_tokens"),
                            provider=response.get("provider"),
                            cost=usage.get("cost"),
                            correct=choice.get("finish_reason") == "stop"
                            and answer == fixture["expected"],
                        )
                    row["seconds"] = time.monotonic() - start
                print(json.dumps(row), file=stream, flush=True)
                rows.append(row)
                if execute and not row["matched"]:
                    return rows
    return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("inputs", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--effort", choices=["medium"], help="enable reasoning in every arm")
    parser.add_argument(
        "--execute", action="store_true", help="send up to 72 paid synthetic requests"
    )
    args = parser.parse_args()
    if args.inputs.stat().st_size > 2_000_000:
        parser.error("input exceeds the fixed replay budget")
    records = [json.loads(line) for line in args.inputs.read_text().splitlines()]
    if args.execute and fixture_digest(records) != FIXTURE_SHA256:
        parser.error("paid replay accepts only the reviewed synthetic fixture")
    fixtures = {}
    for f in records:
        f["system"] = f["body"]["messages"][0]["content"]
        fixtures[f["arm"], f["step"]] = f
    for step in range(STEPS):
        page = [fixtures[arm, step] for arm in ARMS]
        for key in ("update", "compact", "expected", "system"):
            if any(f[key] != page[0][key] for f in page):
                parser.error(f"unmatched {key} at step {step}")
        if any(f["body"]["tools"] != page[0]["body"]["tools"] for f in page):
            parser.error("unmatched tools")
    with args.output.open("x") as stream:
        rows = replay(fixtures, stream, args.execute, args.effort)
    if args.execute:
        print(json.dumps(report(rows), indent=2))
        if len(rows) != STEPS * len(ARMS) ** 2 or not rows[-1]["matched"]:
            raise SystemExit("unmatched start; incomplete comparison")


if __name__ == "__main__":
    main()
