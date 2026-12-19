"""Inspect and invoke pinned Script tools via the Aidash App API."""

from __future__ import annotations

from typing import Any, Sequence

from .client import AidashError, AppClient, get_client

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
  $input: JSON!,
  $idempotencyKey: String,
  $callChain: [String!]!
) {
  callScriptTool(
    node: $node,
    toolRef: $toolRef,
    input: $input,
    idempotencyKey: $idempotencyKey,
    callChain: $callChain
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
    call_chain: Sequence[str] | None = None,
    client: AppClient | None = None,
) -> Any:
    """Invoke a registered Script tool by exact version ref (e.g. `normalize-invoice@1.2.0`)."""
    if not ref or not isinstance(ref, str):
        raise AidashError("tool ref is required (e.g. name@version)", code="INVALID")
    c = client or get_client()
    variables: dict[str, Any] = {
        "node": c.resolve_node(node, required=True),
        "toolRef": ref,
        "input": input,
        "idempotencyKey": idempotency_key,
        "callChain": list(call_chain) if call_chain is not None else [],
    }
    result = c.graphql(
        _MUTATION_CALL_SCRIPT_TOOL,
        variables,
        idempotency_key=idempotency_key,
    )["callScriptTool"]
    if isinstance(result, dict):
        if result.get("output") is not None:
            return result["output"]
        if (
            "output" in result
            and result.get("status") == "completed"
            and result.get("error") is None
        ):
            return None
    return result
