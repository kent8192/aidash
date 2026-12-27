"""Send a notification to the acting person's bell (`notify` Declared Effect, #1866)."""

from __future__ import annotations

from typing import Any

from .client import AidashError, AppClient, get_client

_MUTATION_NOTIFY = """
mutation Notify($title: String!, $body: String!, $link: String) {
  notify(title: $title, body: $body, link: $link) {
    id
    createdAt
  }
}
"""


def notify(
    title: str,
    body: str,
    link: str | None = None,
    *,
    client: AppClient | None = None,
) -> dict[str, Any]:
    """Notify the person this script acts for. No recipient parameter exists (#1866)."""
    if not title or not isinstance(title, str):
        raise AidashError("title is required", code="INVALID")
    if body is None or not isinstance(body, str):
        raise AidashError("body must be a string", code="INVALID")
    c = client or get_client()
    return c.graphql(
        _MUTATION_NOTIFY,
        {"title": title, "body": body, "link": link},
    )["notify"]
