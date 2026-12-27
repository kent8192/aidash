"""Inspect the acting Tenant and subject identity via GraphQL `me`."""

from __future__ import annotations

from typing import Any

from .client import AppClient, get_client

_QUERY_ME = "query Me { me { tenant subject } }"


def me(*, client: AppClient | None = None) -> dict[str, Any]:
    """Return `{tenant, subject}` for the person or Run this script acts for."""
    c = client or get_client()
    return c.graphql(_QUERY_ME)["me"]
