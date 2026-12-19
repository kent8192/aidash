"""Invoke pinned Script tools via the Aidash App API."""

from __future__ import annotations

from typing import Any

from .client import AidashError, AppClient, get_client

_MUTATION_CALL_TOOL = """
mutation CallTool(
  $ref: String!,
  $input: JSON!,
  $idempotencyKey: String
) {
  callTool(
    ref: $ref,
    input: $input,
    idempotencyKey: $idempotencyKey
  ) {
    output
    version
    invocationId
  }
}
"""


def call(
    ref: str,
    input: Any,
    idempotency_key: str | None = None,
    *,
    client: AppClient | None = None,
) -> Any:
    """Invoke a registered Script tool by exact version ref (e.g. `normalize-invoice@1.2.0`)."""
    if not ref or not isinstance(ref, str):
        raise AidashError("tool ref is required (e.g. name@version)", code="INVALID")
    c = client or get_client()
    variables = {
        "ref": ref,
        "input": input,
        "idempotencyKey": idempotency_key,
    }
    result = c.graphql(
        _MUTATION_CALL_TOOL,
        variables,
        idempotency_key=idempotency_key,
    )["callTool"]
    return result.get("output") if isinstance(result, dict) and "output" in result else result
