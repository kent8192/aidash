"""Workspace Script SDK. Each command consumes and produces one JSON value."""

from __future__ import annotations

import json
import sys
from typing import Any, Callable

from . import log
from .client import AidashError, ScriptContext, WorkspaceClient, script_context

__all__ = [
    "AidashError", "ScriptContext", "WorkspaceClient", "script_context",
    "duty_filter", "duty_poll", "log", "run_script",
]


def run_script(handler: Callable[[Any], Any]) -> None:
    print(json.dumps(handler(json.load(sys.stdin)), allow_nan=False))


def _event(value: Any) -> dict[str, Any]:
    key = value.get("external_event_key") if isinstance(value, dict) else None
    if not isinstance(key, str) or not key.strip() or "payload" not in value:
        raise ValueError("expected an external_event_key and payload")
    return {"external_event_key": key, "payload": value["payload"]}


def duty_filter(predicate: Callable[[Any], bool]) -> None:
    """Only the event payload informs eligibility. The host owns delivery."""
    def decide(event: Any) -> bool:
        result = predicate(_event(event)["payload"])
        if type(result) is not bool:
            raise ValueError("a Duty filter must return a boolean")
        return result

    run_script(decide)


def duty_poll(watcher: Callable[[Any], dict[str, Any]]) -> None:
    """Poll once from the supplied cursor. Preserve ordering and replay keys."""
    def poll(request: Any) -> dict[str, Any]:
        result = watcher(request["cursor"])
        if not isinstance(result.get("events"), list) or "cursor" not in result:
            raise ValueError("a Duty poll must return events and a cursor")
        return {"events": [_event(e) for e in result["events"]], "cursor": result["cursor"]}

    run_script(poll)
