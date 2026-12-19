"""Event publishing and scheduling operations via the Aidash App API."""

from __future__ import annotations

from typing import Any

from .client import AidashError, AppClient, get_client

_MUTATION_SEND_EVENT = """
mutation SendEvent(
  $node: String,
  $topic: String!,
  $payload: JSON!,
  $key: String,
  $idempotencyKey: String
) {
  sendEvent(
    node: $node,
    topic: $topic,
    payload: $payload,
    key: $key,
    idempotencyKey: $idempotencyKey
  ) {
    id
    topic
    status
  }
}
"""

_MUTATION_SEND_EVENT_LATER = """
mutation SendEventLater(
  $node: String,
  $topic: String!,
  $payload: JSON!,
  $delaySeconds: Int,
  $runAt: String,
  $key: String,
  $idempotencyKey: String
) {
  sendEventLater(
    node: $node,
    topic: $topic,
    payload: $payload,
    delaySeconds: $delaySeconds,
    runAt: $runAt,
    key: $key,
    idempotencyKey: $idempotencyKey
  ) {
    id
    topic
    status
    runAt
  }
}
"""

_MUTATION_CANCEL_EVENT = """
mutation CancelEvent(
  $node: String,
  $id: ID!,
  $idempotencyKey: String
) {
  cancelEvent(
    node: $node,
    id: $id,
    idempotencyKey: $idempotencyKey
  ) {
    id
    cancelled
  }
}
"""


def send(
    topic: str,
    payload: Any,
    *,
    node: str | None = None,
    key: str | None = None,
    idempotency_key: str | None = None,
    client: AppClient | None = None,
) -> dict[str, Any]:
    """Emit an event to `topic` immediately."""
    if not topic:
        raise AidashError("topic is required", code="INVALID")
    c = client or get_client()
    variables = {
        "node": c.resolve_node(node, required=False),
        "topic": topic,
        "payload": payload,
        "key": key,
        "idempotencyKey": idempotency_key,
    }
    return c.graphql(
        _MUTATION_SEND_EVENT,
        variables,
        idempotency_key=idempotency_key,
    )["sendEvent"]


def send_later(
    topic: str,
    payload: Any,
    *,
    delay_seconds: int | None = None,
    run_at: str | None = None,
    node: str | None = None,
    key: str | None = None,
    idempotency_key: str | None = None,
    client: AppClient | None = None,
) -> dict[str, Any]:
    """Schedule an event for future delivery by `delay_seconds` or ISO-8601 `run_at`."""
    if not topic:
        raise AidashError("topic is required", code="INVALID")
    if (delay_seconds is None) == (run_at is None):
        raise AidashError(
            "specify exactly one of delay_seconds or run_at",
            code="INVALID",
        )
    if delay_seconds is not None and delay_seconds < 0:
        raise AidashError("delay_seconds must be non-negative", code="INVALID")
    c = client or get_client()
    variables = {
        "node": c.resolve_node(node, required=False),
        "topic": topic,
        "payload": payload,
        "delaySeconds": delay_seconds,
        "runAt": run_at,
        "key": key,
        "idempotencyKey": idempotency_key,
    }
    return c.graphql(
        _MUTATION_SEND_EVENT_LATER,
        variables,
        idempotency_key=idempotency_key,
    )["sendEventLater"]


def cancel(
    event_id: str,
    *,
    node: str | None = None,
    idempotency_key: str | None = None,
    client: AppClient | None = None,
) -> dict[str, Any]:
    """Cancel a previously scheduled event by ID."""
    if not event_id:
        raise AidashError("event_id is required", code="INVALID")
    c = client or get_client()
    variables = {
        "node": c.resolve_node(node, required=False),
        "id": event_id,
        "idempotencyKey": idempotency_key,
    }
    return c.graphql(
        _MUTATION_CANCEL_EVENT,
        variables,
        idempotency_key=idempotency_key,
    )["cancelEvent"]
