"""Inspect and invoke pinned Script tools via the Aidash App API."""

from __future__ import annotations

from typing import Any

from .client import WAIT_TIMEOUT_SECONDS, AidashError, AppClient, get_client

_QUERY_SCRIPT_TOOL = """
query ScriptTool($node: String!, $id: String!, $version: String!) {
  scriptTool(node: $node, id: $id, version: $version) {
    id
    version
    language
    replay
    declaredEffects
    pure
    inputSchema
    outputSchema
    image
    bundledApp
    dependencies
    tests
  }
}
"""

_MUTATION_CALL_SCRIPT_TOOL = """
mutation CallScriptTool(
  $node: String!,
  $toolRef: String!,
  $input: JSON,
  $idempotencyKey: String
) {
  callScriptTool(
    node: $node,
    toolRef: $toolRef,
    input: $input,
    idempotencyKey: $idempotencyKey
  ) {
    invocationId
    tool
    status
    deduplicated
    replay
    imageDigest
    output
    error
    logs
  }
}
"""


def get(
    id: str,
    version: str,
    *,
    node: str | None = None,
    client: AppClient | None = None,
) -> dict[str, Any]:
    """Fetch metadata for a pinned registered Script tool via GraphQL `scriptTool`."""
    if not id or not isinstance(id, str):
        raise AidashError("script tool id is required", code="INVALID")
    if not version or not isinstance(version, str):
        raise AidashError("script tool version is required", code="INVALID")
    c = client or get_client()
    variables = {
        "node": c.resolve_node(node, required=True),
        "id": id,
        "version": version,
    }
    return c.graphql(_QUERY_SCRIPT_TOOL, variables)["scriptTool"]


def call(
    ref: str,
    input: Any,
    idempotency_key: str | None = None,
    *,
    node: str | None = None,
    client: AppClient | None = None,
) -> Any:
    """Run a registered Script tool by exact version ref and return its output.

    Raises `AidashError` when the call did not succeed. `code` is
    `SCRIPT_TOOL_<STATUS>` and `details` is the whole call record.
    """
    if not ref or not isinstance(ref, str):
        raise AidashError("tool ref is required (e.g. name@version)", code="INVALID")
    c = client or get_client()
    variables: dict[str, Any] = {
        "node": c.resolve_node(node, required=True),
        "toolRef": ref,
        "input": input,
        "idempotencyKey": idempotency_key,
    }
    result = c.graphql(
        _MUTATION_CALL_SCRIPT_TOOL,
        variables,
        timeout=WAIT_TIMEOUT_SECONDS,
        keep_nulls=("input",),
    )["callScriptTool"]
    status = result["status"]
    if status != "succeeded":
        reason = result.get("error") or f"the call is {status}"
        raise AidashError(
            f"Script tool {ref} did not succeed: {reason}",
            code=f"SCRIPT_TOOL_{status.upper()}",
            details=result,
        )
    return result["output"]
