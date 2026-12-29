"""Workspace requests run under the command's Egress identity."""

from __future__ import annotations

from dataclasses import dataclass
import json
import os
import re
from typing import Any, BinaryIO
from urllib.error import HTTPError, URLError
from urllib.parse import quote
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener

_DEFAULT_API = "http://api.aidash.internal"
PRODUCT_DATA = ("tasks", "files", "members", "agents", "duties", "usage")


class AidashError(RuntimeError):
    """HTTP failures retain the status and response, including version conflicts."""

    def __init__(self, message: str, *, status: int | None = None, details: Any = None):
        super().__init__(message)
        self.status = status
        self.details = details


def _required(value: str, field: str) -> str:
    if not isinstance(value, str) or not value.strip() or "\0" in value:
        raise ValueError(f"{field} is required")
    return value


def _version(value: int) -> int:
    if type(value) is not int or value < 1:
        raise ValueError("version must be a positive integer")
    return value


def _segment(value: str) -> str:
    _required(value, "path segment")
    if value in (".", "..") or any(c in value for c in "/\\%"):
        raise ValueError("expected one path segment")
    return quote(value, safe="")


@dataclass(frozen=True)
class ScriptContext:
    workspace_id: str
    operation_id: str | None
    run_id: str | None


def script_context() -> ScriptContext:
    """Read runner metadata separately from the untrusted JSON on stdin."""
    return ScriptContext(
        _required(os.getenv("AIDASH_WORKSPACE_ID", ""), "AIDASH_WORKSPACE_ID"),
        os.getenv("AIDASH_OPERATION_ID"),
        os.getenv("AIDASH_RUN_ID"),
    )


class _NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args: Any) -> None:
        return None


class WorkspaceClient:
    """One invocation, one Workspace. Retry writes with the same key and payload."""

    def __init__(self) -> None:
        self.context = script_context()
        origin = os.getenv("AIDASH_API_URL", _DEFAULT_API).rstrip("/")
        if origin != _DEFAULT_API and not re.fullmatch(
            r"https?://(?:127\.0\.0\.1|localhost|\[::1\])(?::[0-9]+)?", origin
        ):
            raise ValueError("expected the internal API or a loopback origin")
        self._base = f"{origin}/api/workspaces/{_segment(self.context.workspace_id)}"
        proxies = {
            scheme: proxy
            for scheme in ("http", "https")
            if (proxy := os.getenv(f"{scheme.upper()}_PROXY") or os.getenv(f"{scheme}_proxy"))
        }
        self._opener = build_opener(ProxyHandler(proxies), _NoRedirect())

    def _open(self, request: Request, *, timeout: int = 60) -> BinaryIO:
        try:
            return self._opener.open(request, timeout=timeout)
        except HTTPError as error:
            with error:
                raw = error.read()
            try:
                details = json.loads(raw)
            except ValueError:
                details = raw[:500].decode(errors="replace")
            raise AidashError(f"HTTP {error.code}", status=error.code, details=details) from error
        except (URLError, TimeoutError, ValueError) as error:
            raise AidashError(str(error)) from error

    def _request(
        self, method: str, path: str, body: dict[str, Any] | None = None, *, timeout: int = 60
    ) -> Any:
        request = Request(self._base + path, method=method, headers={"Accept": "application/json"})
        if body is not None:
            request.add_header("Content-Type", "application/json")
            request.data = json.dumps(body, allow_nan=False).encode()
        with self._open(request, timeout=timeout) as response:
            return json.load(response)

    def read_product(self, kind: str) -> Any:
        if kind not in PRODUCT_DATA:
            raise ValueError("unsupported product data")
        return self._request("GET", f"/{kind}")

    def task(self, task_id: str) -> Any:
        return self._request("GET", f"/tasks/{_segment(task_id)}")

    def artifacts(self, task_id: str) -> Any:
        return self._request("GET", f"/tasks/{_segment(task_id)}/artifacts")

    def artifact_content(self, artifact_id: str, version: int) -> BinaryIO:
        """Use as a context manager to stream an immutable version."""
        path = f"/artifacts/{_segment(artifact_id)}/versions/{_version(version)}/content"
        return self._open(Request(self._base + path))

    def collections(self) -> Any:
        return self._request("GET", "/collections")

    def records(self, slug: str) -> Any:
        return self._request("GET", f"/collections/{_segment(slug)}/records")

    def create_record(self, slug: str, data: dict[str, Any], *, idempotency_key: str) -> Any:
        """Version zero means that the Record must not yet exist."""
        if not isinstance(data, dict):
            raise ValueError("data must be an object")
        return self._request("POST", f"/collections/{_segment(slug)}/records", {
            "data": data,
            "expected_version": 0,
            "idempotency_key": _required(idempotency_key, "idempotency_key"),
        })

    def update_record(
        self, slug: str, record_id: str, patch: dict[str, Any], *,
        expected_version: int, idempotency_key: str,
    ) -> Any:
        """Merge only at the observed version. Never advance it on retry."""
        if not isinstance(patch, dict):
            raise ValueError("patch must be an object")
        return self._request("PATCH", f"/collections/{_segment(slug)}/records/{_segment(record_id)}", {
            "patch": patch,
            "expected_version": _version(expected_version),
            "idempotency_key": _required(idempotency_key, "idempotency_key"),
        })

    def scripts(self) -> Any:
        return self._request("GET", "/scripts")

    def invoke_script(
        self, script_id: str, input: Any, *, version: str, idempotency_key: str,
    ) -> Any:
        return self._request("POST", f"/scripts/{_segment(script_id)}/invoke", {
            "version": _required(version, "version"),
            "input": input,
            "idempotency_key": _required(idempotency_key, "idempotency_key"),
        }, timeout=660)
