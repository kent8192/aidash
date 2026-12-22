"""Event publishing and scheduling operations via the Aidash App API."""

from __future__ import annotations

from datetime import datetime, timedelta, timezone
from typing import Any

from .client import AidashError, AppClient, get_client

_MUTATION_EMIT_EVENT = """
mutation EmitEvent(
  $node: String!,
  $topic: String!,
  $payload: JSON!,
  $key: String,
  $idempotencyKey: String,
  $deliverAt: String
) {
  emitEvent(
    node: $node,
    topic: $topic,
    payload: $payload,
    key: $key,
    idempotencyKey: $idempotencyKey,
    deliverAt: $deliverAt
  ) {
    eventId
    delayed
    deliverAt
    receivers
  }
}
"""

_MUTATION_CANCEL_EVENT = """
mutation CancelEvent($node: String!, $topic: String!, $key: String!) {
  cancelEvent(node: $node, topic: $topic, key: $key) {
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
    """Emit an event to `topic` immediately via GraphQL `emitEvent`."""
    if not topic or not topic.strip():
        raise AidashError("topic is required", code="INVALID")
    c = client or get_client()
    variables: dict[str, Any] = {
        "node": c.resolve_node(node, required=True),
        "topic": topic,
        "payload": payload,
        "key": key,
        "idempotencyKey": idempotency_key,
    }
    return c.graphql(_MUTATION_EMIT_EVENT, variables)["emitEvent"]


def send_later(
    topic: str,
    payload: Any,
    *,
    delay_seconds: int | None = None,
    deliver_at: str | None = None,
    node: str | None = None,
    key: str,
    idempotency_key: str | None = None,
    client: AppClient | None = None,
) -> dict[str, Any]:
    """Schedule a delayed event via GraphQL `emitEvent(deliverAt: ...)`."""
    if not topic or not topic.strip():
        raise AidashError("topic is required", code="INVALID")
    if not key or not isinstance(key, str) or not key.strip() or "\0" in key:
        raise AidashError("key is required for delayed events", code="INVALID")
    if (delay_seconds is None) == (deliver_at is None):
        raise AidashError(
            "specify exactly one of delay_seconds or deliver_at",
            code="INVALID",
        )
    if delay_seconds is not None:
        if isinstance(delay_seconds, bool) or not isinstance(delay_seconds, int) or delay_seconds < 0:
            raise AidashError("delay_seconds must be a non-negative integer", code="INVALID")
        resolved_deliver_at = (
            (datetime.now(timezone.utc) + timedelta(seconds=delay_seconds))
            .isoformat()
            .replace("+00:00", "Z")
        )
    else:
        resolved_deliver_at = deliver_at
    c = client or get_client()
    variables: dict[str, Any] = {
        "node": c.resolve_node(node, required=True),
        "topic": topic,
        "payload": payload,
        "key": key,
        "idempotencyKey": idempotency_key,
        "deliverAt": resolved_deliver_at,
    }
    return c.graphql(_MUTATION_EMIT_EVENT, variables)["emitEvent"]


def cancel(
    topic: str,
    key: str,
    *,
    node: str | None = None,
    idempotency_key: str | None = None,
    client: AppClient | None = None,
) -> dict[str, Any]:
    """Cancel a previously scheduled delayed event by `(topic, key)` via GraphQL `cancelEvent`."""
    if not topic or not topic.strip():
        raise AidashError("topic is required", code="INVALID")
    if not key or not isinstance(key, str) or not key.strip() or "\0" in key:
        raise AidashError("key is required", code="INVALID")
    c = client or get_client()
    variables = {
        "node": c.resolve_node(node, required=True),
        "topic": topic,
        "key": key,
    }
    return c.graphql(
        _MUTATION_CANCEL_EVENT,
        variables,
        idempotency_key=idempotency_key,
    )["cancelEvent"]
