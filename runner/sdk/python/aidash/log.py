"""Structured JSON logging to stderr and GraphQL `writeLog` recording."""

from __future__ import annotations

from datetime import datetime, timezone
import json
import sys
from typing import Any

from .client import AidashError, AppClient, get_client

_VALID_LEVELS = frozenset({"debug", "info", "warn", "error"})
_MAX_LOG_MESSAGE_BYTES = 8192

_MUTATION_WRITE_LOG = """
mutation WriteLog($input: WriteLogInput!) {
  writeLog(input: $input) {
    recorded
    timestamp
  }
}
"""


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


def write(
    level: str,
    message: str,
    *,
    invocation_id: str | None = None,
    fields: dict[str, Any] | None = None,
    client: AppClient | None = None,
) -> dict[str, Any]:
    """Record a structured log entry via GraphQL `writeLog(input: WriteLogInput!)`."""
    normalized = level.strip().lower() if isinstance(level, str) else ""
    if normalized not in _VALID_LEVELS:
        raise AidashError(
            f"unsupported log level '{level}'; expected debug, info, warn, or error",
            code="INVALID",
        )
    if (
        not isinstance(message, str)
        or not message
        or len(message.encode("utf-8")) > _MAX_LOG_MESSAGE_BYTES
        or "\0" in message
    ):
        raise AidashError(
            f"log message must be 1..={_MAX_LOG_MESSAGE_BYTES} bytes without NUL",
            code="INVALID",
        )
    gql_input: dict[str, Any] = {
        "level": normalized,
        "message": message,
    }
    if invocation_id is not None:
        gql_input["invocationId"] = invocation_id
    if fields is not None:
        gql_input["fields"] = fields
    c = client or get_client()
    return c.graphql(_MUTATION_WRITE_LOG, {"input": gql_input})["writeLog"]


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
