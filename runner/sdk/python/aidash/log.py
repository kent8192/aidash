"""Structured JSON logging to stderr (never pollutes stdout JSON output)."""

from __future__ import annotations

from datetime import datetime, timezone
import json
import sys
from typing import Any


def _emit(level: str, message: str, fields: dict[str, Any]) -> None:
    record: dict[str, Any] = {
        "ts": datetime.now(timezone.utc).isoformat(),
        "level": level,
        "message": message,
    }
    if fields:
        record.update(fields)
    sys.stderr.write(json.dumps(record, separators=(",", ":")) + "\n")
    sys.stderr.flush()


def debug(message: str, **fields: Any) -> None:
    """Emit a debug JSON log line to stderr."""
    _emit("debug", message, fields)


def info(message: str, **fields: Any) -> None:
    """Emit an info JSON log line to stderr."""
    _emit("info", message, fields)


def warn(message: str, **fields: Any) -> None:
    """Emit a warning JSON log line to stderr."""
    _emit("warn", message, fields)


def error(message: str, **fields: Any) -> None:
    """Emit an error JSON log line to stderr."""
    _emit("error", message, fields)
