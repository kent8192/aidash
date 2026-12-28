"""Send a notification to the acting person's bell (`notify` Declared Effect, #1866)."""

from __future__ import annotations

from typing import Any

from .client import AidashError, AppClient, get_client

_MUTATION_NOTIFY = """
mutation Notify($title: String!, $body: String!, $link: String, $idempotencyKey: String) {
  notify(title: $title, body: $body, link: $link, idempotencyKey: $idempotencyKey) {
    id
    createdAt
    deduplicated
  }
}
"""


def notify(
    title: str,
    body: str,
    link: str | None = None,
    *,
    idempotency_key: str | None = None,
    client: AppClient | None = None,
) -> dict[str, Any]:
    """Notify the person this script acts for. No recipient parameter exists (#1866).

    A repeat with the same ``idempotency_key`` sends nothing: ``deduplicated`` is true and the ID is the first notice's. The
    key belongs to the person and the Duty, so another firing of the Duty may repeat it.
    """
    if not title or not isinstance(title, str):
        raise AidashError("title is required", code="INVALID")
    if body is None or not isinstance(body, str):
        raise AidashError("body must be a string", code="INVALID")
    c = client or get_client()
    return c.graphql(
        _MUTATION_NOTIFY,
        {"title": title, "body": body, "link": link, "idempotencyKey": idempotency_key},
    )["notify"]
