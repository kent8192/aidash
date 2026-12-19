"""Invoke Registry Agents or Generated Agents from a registered Script tool (#1657)."""

from __future__ import annotations

from typing import Any

from .client import AidashError, AppClient, get_client
from .model import validate_json_schema

_AGENT_RESULT_FIELDS = """
taskId
runId
status
eventTopic
eventKey
output
outputText
topologyParticipantAdded
"""

_MUTATION_RUN_AGENT = f"""
mutation RunAgent($input: ScriptAgentCallInput!, $timeoutSecs: Int) {{
  runAgent(input: $input, timeoutSecs: $timeoutSecs) {{
    {_AGENT_RESULT_FIELDS}
  }}
}}
"""

_MUTATION_START_AGENT = f"""
mutation StartAgent($input: ScriptAgentCallInput!) {{
  startAgent(input: $input) {{
    {_AGENT_RESULT_FIELDS}
  }}
}}
"""


def _validate_target(
    agent: str | None,
    policy_id: str | None,
    draft: dict[str, Any] | None,
) -> None:
    if (agent is None) == (policy_id is None):
        raise AidashError(
            "specify exactly one of agent (Registry Agent ref) or policy_id (Generation Policy)",
            code="INVALID",
        )
    if agent is not None and draft is not None:
        raise AidashError("draft is only valid with policy_id, not with agent", code="INVALID")


def _build_agent_input(
    *,
    node: str,
    agent: str | None,
    policy_id: str | None,
    reason: str | None,
    draft: dict[str, Any] | None,
    title: str,
    prompt: str,
    output_schema: dict[str, Any] | None,
    event_key: str | None,
    thread_id: str | None,
    idempotency_key: str | None,
) -> dict[str, Any]:
    if not title or not isinstance(title, str):
        raise AidashError("title is required", code="INVALID")
    if not prompt or not isinstance(prompt, str):
        raise AidashError("prompt is required", code="INVALID")
    gql_input: dict[str, Any] = {
        "node": node,
        "title": title,
        "prompt": prompt,
    }
    if agent is not None:
        gql_input["agent"] = agent
    if policy_id is not None:
        gql_input["policyId"] = policy_id
    if reason is not None:
        gql_input["reason"] = reason
    if draft is not None:
        gql_input["draft"] = draft
    if output_schema is not None:
        gql_input["outputSchema"] = output_schema
    if event_key is not None:
        gql_input["eventKey"] = event_key
    if thread_id is not None:
        gql_input["threadId"] = thread_id
    if idempotency_key is not None:
        gql_input["idempotencyKey"] = idempotency_key
    return gql_input


def run(
    agent: str | None = None,
    *,
    policy_id: str | None = None,
    reason: str | None = None,
    draft: dict[str, Any] | None = None,
    title: str,
    prompt: str,
    output_schema: dict[str, Any] | None = None,
    event_key: str | None = None,
    thread_id: str | None = None,
    node: str | None = None,
    idempotency_key: str | None = None,
    timeout_secs: int | None = None,
    client: AppClient | None = None,
) -> dict[str, Any]:
    """Run an approved Registry Agent or Generated Agent and wait for its answer."""
    _validate_target(agent, policy_id, draft)
    if timeout_secs is not None and (
        isinstance(timeout_secs, bool) or not isinstance(timeout_secs, int) or timeout_secs <= 0
    ):
        raise AidashError("timeout_secs must be a positive integer", code="INVALID")
    c = client or get_client()
    variables: dict[str, Any] = {
        "input": _build_agent_input(
            node=c.resolve_node(node, required=True),
            agent=agent,
            policy_id=policy_id,
            reason=reason,
            draft=draft,
            title=title,
            prompt=prompt,
            output_schema=output_schema,
            event_key=event_key,
            thread_id=thread_id,
            idempotency_key=idempotency_key,
        ),
        "timeoutSecs": timeout_secs,
    }
    result = c.graphql(
        _MUTATION_RUN_AGENT,
        variables,
        idempotency_key=idempotency_key,
    )["runAgent"]
    if output_schema is not None and isinstance(result, dict) and "output" in result:
        validate_json_schema(result["output"], output_schema)
    return result


def start(
    agent: str | None = None,
    *,
    event_key: str,
    policy_id: str | None = None,
    reason: str | None = None,
    draft: dict[str, Any] | None = None,
    title: str,
    prompt: str,
    output_schema: dict[str, Any] | None = None,
    thread_id: str | None = None,
    node: str | None = None,
    idempotency_key: str | None = None,
    client: AppClient | None = None,
) -> dict[str, Any]:
    """Start an Agent Run asynchronously; completion emits `agent.completed` under `event_key`."""
    _validate_target(agent, policy_id, draft)
    if not event_key or not isinstance(event_key, str) or not event_key.strip() or "\0" in event_key:
        raise AidashError("event_key is required for agent.start", code="INVALID")
    c = client or get_client()
    variables: dict[str, Any] = {
        "input": _build_agent_input(
            node=c.resolve_node(node, required=True),
            agent=agent,
            policy_id=policy_id,
            reason=reason,
            draft=draft,
            title=title,
            prompt=prompt,
            output_schema=output_schema,
            event_key=event_key,
            thread_id=thread_id,
            idempotency_key=idempotency_key,
        ),
    }
    return c.graphql(
        _MUTATION_START_AGENT,
        variables,
        idempotency_key=idempotency_key,
    )["startAgent"]
