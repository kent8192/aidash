"""Thin stdlib HTTP client for the Aidash App API (`/api/app`)."""

from __future__ import annotations

import json
import os
from pathlib import Path
from typing import Any, Mapping
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode
from urllib.request import ProxyHandler, Request, build_opener

DEFAULT_API_URL = "http://api.aidash.internal/"
DEFAULT_TIMEOUT_SECONDS = 60.0
# A Script tool or an Agent answers within 600 s. The client waits longer, so the
# server's own answer arrives before the connection is given up.
WAIT_TIMEOUT_SECONDS = 660.0
_STREAM_CHUNK_BYTES = 64 * 1024


class AidashError(RuntimeError):
    """Error raised when an Aidash App API or SDK call fails."""

    def __init__(
        self,
        message: str,
        *,
        code: str | None = None,
        details: Any = None,
        status: int | None = None,
    ) -> None:
        super().__init__(message)
        self.code = code
        self.details = details
        self.status = status


class GraphQLError(AidashError):
    """Error raised when the App API GraphQL response contains errors."""

    def __init__(self, errors: list[dict[str, Any]], *, status: int = 200) -> None:
        first = errors[0] if errors else {}
        message = str(first.get("message") or "GraphQL request failed")
        extensions = first.get("extensions") or {}
        code = extensions.get("code")
        details = extensions.get("details")
        super().__init__(
            message,
            code=str(code) if code is not None else None,
            details=details,
            status=status,
        )
        self.errors = errors


class SchemaValidationError(AidashError):
    """Error raised when a value does not conform to its JSON Schema."""

    def __init__(self, message: str, *, path: str = "$") -> None:
        super().__init__(f"{path}: {message}", code="SCHEMA_VALIDATION_FAILED")
        self.path = path


def _env_first(*names: str) -> str | None:
    for name in names:
        value = os.environ.get(name)
        if value:
            return value
    return None


def _build_proxy_handler(proxy_url: str | None) -> ProxyHandler:
    if proxy_url:
        return ProxyHandler({"http": proxy_url, "https": proxy_url})
    env_proxies: dict[str, str] = {}
    http_proxy = _env_first("HTTP_PROXY", "http_proxy")
    https_proxy = _env_first("HTTPS_PROXY", "https_proxy")
    if http_proxy:
        env_proxies["http"] = http_proxy
    if https_proxy:
        env_proxies["https"] = https_proxy
    # Passing an explicit empty dict prevents urllib from querying OS proxy settings
    # when no proxy environment variable is configured.
    return ProxyHandler(env_proxies)


class AppClient:
    """Thin stdlib HTTP client for Aidash GraphQL and Drive content endpoints."""

    def __init__(
        self,
        *,
        api_url: str | None = None,
        token: str | None = None,
        node: str | None = None,
        proxy_url: str | None = None,
        timeout: float = DEFAULT_TIMEOUT_SECONDS,
    ) -> None:
        self._api_url = api_url
        self._token = token
        self._node = node
        self._proxy_url = proxy_url
        self._timeout = timeout

    @property
    def api_url(self) -> str:
        raw = self._api_url if self._api_url is not None else os.environ.get("AIDASH_API_URL")
        return (raw or DEFAULT_API_URL).rstrip("/")

    @property
    def token(self) -> str | None:
        if self._token is not None:
            return self._token or None
        raw = os.environ.get("AIDASH_APP_TOKEN")
        return raw or None

    @property
    def default_node(self) -> str | None:
        if self._node is not None:
            return self._node or None
        raw = os.environ.get("AIDASH_NODE")
        return raw or None

    def resolve_node(self, node: str | None, *, required: bool = True) -> str | None:
        resolved = node if node is not None else self.default_node
        if required and not resolved:
            raise AidashError(
                "node is required (pass node=... or set AIDASH_NODE)",
                code="INVALID",
            )
        return resolved

    def _headers(
        self,
        *,
        extra: Mapping[str, str] | None = None,
        idempotency_key: str | None = None,
    ) -> dict[str, str]:
        headers: dict[str, str] = {}
        token = self.token
        if token:
            headers["Authorization"] = f"Bearer {token}"
        if idempotency_key:
            headers["Idempotency-Key"] = idempotency_key
        if extra:
            headers.update(extra)
        return headers

    def _open(self, request: Request, *, timeout: float | None = None) -> Any:
        opener = build_opener(_build_proxy_handler(self._proxy_url))
        try:
            return opener.open(request, timeout=max(self._timeout, timeout or 0.0))
        except HTTPError as err:
            raw_body = err.read().decode("utf-8", errors="replace")
            message = f"HTTP {err.code} from {request.full_url}"
            code = None
            details = None
            if raw_body:
                try:
                    parsed = json.loads(raw_body)
                except ValueError:
                    message = f"{message}: {raw_body[:500]}"
                else:
                    if isinstance(parsed, dict):
                        if isinstance(parsed.get("errors"), list) and parsed["errors"]:
                            raise GraphQLError(parsed["errors"], status=err.code) from err
                        if parsed.get("error"):
                            message = f"{message}: {parsed['error']}"
                        code = parsed.get("code")
                        details = parsed.get("details")
                    else:
                        message = f"{message}: {raw_body[:500]}"
            raise AidashError(
                message,
                code=str(code) if code is not None else None,
                details=details,
                status=err.code,
            ) from err
        except TimeoutError as err:
            raise AidashError(
                f"no answer from {request.full_url} in time",
                code="NETWORK_ERROR",
            ) from err
        except URLError as err:
            raise AidashError(
                f"network error calling {request.full_url}: {err.reason}",
                code="NETWORK_ERROR",
            ) from err

    def graphql(
        self,
        query: str,
        variables: Mapping[str, Any] | None = None,
        *,
        idempotency_key: str | None = None,
        timeout: float | None = None,
    ) -> dict[str, Any]:
        """Execute a GraphQL query or mutation against `POST /api/app`.

        `timeout` raises the client's own limit for a call the server holds open.
        """
        payload: dict[str, Any] = {"query": query}
        if variables is not None:
            payload["variables"] = {k: v for k, v in variables.items() if v is not None}
        body = json.dumps(payload).encode("utf-8")
        request = Request(
            f"{self.api_url}/api/app",
            data=body,
            method="POST",
            headers=self._headers(
                extra={"Content-Type": "application/json", "Accept": "application/json"},
                idempotency_key=idempotency_key,
            ),
        )
        with self._open(request, timeout=timeout) as response:
            raw = response.read().decode("utf-8")
            status = getattr(response, "status", 200)
        try:
            decoded = json.loads(raw)
        except ValueError as err:
            raise AidashError(
                f"invalid JSON in App API response: {err}",
                code="INVALID_RESPONSE",
                status=status,
            ) from err
        if not isinstance(decoded, dict):
            raise AidashError(
                "App API GraphQL response must be a JSON object",
                code="INVALID_RESPONSE",
                status=status,
            )
        errors = decoded.get("errors")
        if isinstance(errors, list) and errors:
            raise GraphQLError(errors, status=status)
        data = decoded.get("data")
        if not isinstance(data, dict):
            raise AidashError(
                "App API GraphQL response is missing a data object",
                code="INVALID_RESPONSE",
                status=status,
            )
        return data

    def get_content(
        self,
        path: str,
        *,
        params: Mapping[str, Any] | None = None,
        dest: str | Path | None = None,
    ) -> bytes | dict[str, Any]:
        """Stream bytes from a read-only App API content endpoint.

        When `dest` is provided, writes the response directly to disk in chunks
        (supporting files larger than 16 MiB) and returns metadata dict.
        """
        normalized = path if path.startswith("/") else f"/{path}"
        url = f"{self.api_url}{normalized}"
        if params:
            filtered = {k: v for k, v in params.items() if v is not None}
            if filtered:
                url = f"{url}?{urlencode(filtered)}"
        request = Request(url, method="GET", headers=self._headers())
        with self._open(request) as response:
            status = getattr(response, "status", 200)
            content_type = response.headers.get("Content-Type") if response.headers else None
            if dest is None:
                return response.read()
            target = Path(dest)
            target.parent.mkdir(parents=True, exist_ok=True)
            total = 0
            with target.open("wb") as handle:
                while True:
                    chunk = response.read(_STREAM_CHUNK_BYTES)
                    if not chunk:
                        break
                    handle.write(chunk)
                    total += len(chunk)
            return {
                "path": str(target),
                "bytes": total,
                "content_type": content_type,
                "status": status,
            }


def get_client() -> AppClient:
    """Create an `AppClient` bound to the current environment variables."""
    return AppClient()
