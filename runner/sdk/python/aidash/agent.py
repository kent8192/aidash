"""Invoke Registry Agents or Generated Agents from a registered Script tool (#1657)."""

from __future__ import annotations

from typing import Any

from .client import AidashError, AppClient, get_client
from .model import validate_json_schema

_MUTATION_RUN_AGENT = """
mutation RunAgent(
  $agent: String,
  $policy: String,
  $draft: JSON,
  $input: JSON,
  $schema: JSON,
  $node: String,
  $idempotencyKey: String
) {
  runAgent(
    agent: $agent,
    policy: $policy,
    draft: $draft,
    input: $input,
    schema: $schema,
    node: $node,
    idempotencyKey: $idempotencyKey
  ) {
    runId
    output
    status
  }
}
"""

_MUTATION_START_AGENT = """
mutation StartAgent(
  $agent: String,
  $policy: String,
  $draft: JSON,
  $key: String!,
  $input: JSON,
  $schema: JSON,
  $node: String,
  $idempotencyKey: String
) {
  startAgent(
    agent: $agent,
    policy: $policy,
    draft: $draft,
    key: $key,
    input: $input,
    schema: $schema,
    node: $node,
    idempotencyKey: $idempotencyKey
  ) {
    runId
    key
    status
  }
}
"""


def _validate_target(agent: str | None, policy: str | None, draft: dict[str, Any] | None) -> None:
    if (agent is None) == (policy is None):
        raise AidashError(
            "specify either agent (Registry Agent ref) or policy (Generation Policy), not both",
            code="INVALID",
        )
    if policy is not None and draft is None:
        raise AidashError("draft is required when running a Generated Agent via policy", code="INVALID")
    if agent is not None and draft is not None:
        raise AidashError("draft is only valid with policy, not with agent", code="INVALID")


def run(
    agent: str | None = None,
    *,
    policy: str | None = None,
    draft: dict[str, Any] | None = None,
    input: Any = None,
    schema: dict[str, Any] | None = None,
    node: str | None = None,
    idempotency_key: str | None = None,
    client: AppClient | None = None,
) -> dict[str, Any]:
    """Run an approved Registry Agent or Generated Agent and wait for its answer."""
    _validate_target(agent, policy, draft)
    c = client or get_client()
    variables = {
        "agent": agent,
        "policy": policy,
        "draft": draft,
        "input": input,
        "schema": schema,
        "node": c.resolve_node(node, required=False),
        "idempotencyKey": idempotency_key,
    }
    result = c.graphql(
        _MUTATION_RUN_AGENT,
        variables,
        idempotency_key=idempotency_key,
    )["runAgent"]
    if schema is not None and isinstance(result, dict) and "output" in result:
        validate_json_schema(result["output"], schema)
    return result


def start(
    agent: str | None = None,
    *,
    key: str,
    policy: str | None = None,
    draft: dict[str, Any] | None = None,
    input: Any = None,
    schema: dict[str, Any] | None = None,
    node: str | None = None,
    idempotency_key: str | None = None,
    client: AppClient | None = None,
) -> dict[str, Any]:
    """Start an Agent Run asynchronously; completion emits `agent.completed` under `key`."""
    _validate_target(agent, policy, draft)
    if not key or not isinstance(key, str):
        raise AidashError("key is required for agent.start", code="INVALID")
    c = client or get_client()
    variables = {
        "agent": agent,
        "policy": policy,
        "draft": draft,
        "key": key,
        "input": input,
        "schema": schema,
        "node": c.resolve_node(node, required=False),
        "idempotencyKey": idempotency_key,
    }
    return c.graphql(
        _MUTATION_START_AGENT,
        variables,
        idempotency_key=idempotency_key,
    )["startAgent"]
