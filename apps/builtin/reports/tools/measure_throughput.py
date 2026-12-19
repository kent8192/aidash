#!/usr/bin/env python3
"""Bundled throughput measurement Script tool (aidash.reports.measure-throughput@1.0.0).

Contract: JSON on stdin -> JSON on stdout. Uses Python standard library only,
zero model calls, zero shell, zero external services, and zero Agent calls (#1868).
"""

from __future__ import annotations

import json
import math
import sys
from datetime import datetime, timezone
from typing import Any

DEFAULT_SCRIPT_TOOL_VERSION = "aidash.reports.measure-throughput@1.0.0"
VALID_AGGREGATIONS = frozenset({"count", "sum", "average", "latest"})
DONE_STATUSES = frozenset({"done", "completed", "succeeded"})


def _parse_iso(raw: str | None) -> datetime | None:
    if raw is None:
        return None
    if not isinstance(raw, str) or not raw.strip():
        return None
    text = raw.strip()
    if text.endswith("Z"):
        text = text[:-1] + "+00:00"
    dt = datetime.fromisoformat(text)
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return dt


def _round_value(value: float) -> int | float:
    rounded = round(value, 4)
    if rounded.is_integer():
        return int(rounded)
    return rounded


def measure_throughput(payload: dict[str, Any]) -> dict[str, Any]:
    if not isinstance(payload, dict):
        raise ValueError("Input must be a JSON object.")

    indicator_id = payload.get("indicator_id")
    node = payload.get("node")
    measured_at = payload.get("measured_at")
    tasks = payload.get("tasks")

    if not isinstance(indicator_id, str) or not indicator_id.strip():
        raise ValueError("'indicator_id' must be a non-empty string.")
    if not isinstance(node, str) or not node.strip():
        raise ValueError("'node' must be a non-empty string.")
    if not isinstance(measured_at, str) or not measured_at.strip():
        raise ValueError("'measured_at' must be a non-empty ISO-8601 timestamp string.")
    if not isinstance(tasks, list):
        raise ValueError("'tasks' must be an array.")

    aggregation = payload.get("aggregation", "count")
    if aggregation not in VALID_AGGREGATIONS:
        raise ValueError(
            f"Invalid aggregation {aggregation!r}; expected one of {sorted(VALID_AGGREGATIONS)}."
        )

    unit = payload.get("unit", "tasks")
    if not isinstance(unit, str):
        raise ValueError("'unit' must be a string.")

    period_start = payload.get("period_start")
    period_end = payload.get("period_end")
    start_dt = _parse_iso(period_start) if period_start is not None else None
    end_dt = _parse_iso(period_end) if period_end is not None else None

    script_tool_version = payload.get("script_tool_version", DEFAULT_SCRIPT_TOOL_VERSION)
    if not isinstance(script_tool_version, str) or not script_tool_version.strip():
        raise ValueError("'script_tool_version' must be a non-empty string.")

    matched: list[tuple[datetime | None, float | None]] = []
    for idx, task in enumerate(tasks):
        if not isinstance(task, dict):
            raise ValueError(f"tasks[{idx}] must be an object.")
        status = str(task.get("status", "")).lower().strip()
        if status not in DONE_STATUSES:
            continue
        completed_dt = _parse_iso(task.get("completed_at"))
        if start_dt is not None or end_dt is not None:
            if completed_dt is None:
                continue
            if start_dt is not None and completed_dt < start_dt:
                continue
            if end_dt is not None and completed_dt > end_dt:
                continue

        raw_val = task.get("value")
        num_val: float | None = None
        if raw_val is not None:
            if isinstance(raw_val, bool) or not isinstance(raw_val, (int, float)):
                raise ValueError(f"tasks[{idx}].value must be a number or null.")
            if not math.isfinite(float(raw_val)):
                raise ValueError(f"tasks[{idx}].value must be finite.")
            num_val = float(raw_val)
        matched.append((completed_dt, num_val))

    value: int | float | None
    sample_count = len(matched)
    if aggregation == "count":
        value = sample_count
    else:
        numeric = [
            (dt, val) for dt, val in matched if val is not None
        ]
        sample_count = len(numeric)
        if not numeric:
            value = None
        elif aggregation == "sum":
            value = _round_value(sum(val for _, val in numeric))
        elif aggregation == "average":
            value = _round_value(sum(val for _, val in numeric) / len(numeric))
        else:  # latest
            numeric.sort(
                key=lambda item: item[0] or datetime.min.replace(tzinfo=timezone.utc)
            )
            value = _round_value(numeric[-1][1])

    record_payload = {
        "indicator_id": indicator_id.strip(),
        "value": value,
        "unit": unit,
        "status": "ok",
        "measured_at": measured_at.strip(),
        "sample_count": sample_count,
        "source_kind": "script_tool",
        "script_tool_version": script_tool_version.strip(),
    }

    return {
        "indicator_id": indicator_id.strip(),
        "node": node.strip(),
        "value": value,
        "unit": unit,
        "sample_count": sample_count,
        "status": "ok",
        "measured_at": measured_at.strip(),
        "period_start": period_start,
        "period_end": period_end,
        "script_tool_version": script_tool_version.strip(),
        "record_payload": record_payload,
        "uses_model": False,
    }


def main() -> int:
    try:
        raw = sys.stdin.read()
        payload = json.loads(raw or "{}")
        result = measure_throughput(payload)
    except Exception as exc:  # noqa: BLE001 - structured CLI boundary
        sys.stderr.write(json.dumps({"status": "failed", "error": str(exc), "uses_model": False}) + "\n")
        return 1
    sys.stdout.write(json.dumps(result) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
