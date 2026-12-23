#!/usr/bin/env python3
"""App Pod supervisor for Tenant Apps (#1658).

Responsibilities:
- Expose `GET /_health` readiness reporting.
- Launch the mounted `/app/pkg` Deno App Server via `host.ts` with
  `--no-prompt --cached-only --allow-net=api.aidash.internal --allow-read=/app/pkg,...`
  over a private Unix domain socket inside `/tmp`.
- Proxy HTTP requests to the App Server, forwarding `X-Aidash-Viewer-Token` and
  HTMX headers while stripping internal token headers from all responses.
- Expose a loopback-only bundled Script tool runner (`POST /_tools/<name>`)
  supporting Python (`python3 -I`) and TypeScript (Deno, zero permissions for
  `pure` tools). Rejects `shell` tools and `external:*` / `agent:*` effects, and
  terminates child process groups immediately if the HTTP client disconnects.
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
import pathlib
import select
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any
from urllib.parse import unquote, urlparse

DEFAULT_API_URL = "http://api.aidash.internal/"
DEFAULT_API_HOST = "api.aidash.internal"
DEFAULT_PKG_DIR = "/app/pkg"
DEFAULT_HOST_TS = pathlib.Path(__file__).resolve().parent / "host.ts"

MAX_REQUEST_BODY_BYTES = 64 * 1024 * 1024
MAX_TOOL_OUTPUT_BYTES = 8 * 1024 * 1024
POLL_INTERVAL_SECONDS = 0.05
TERMINATE_GRACE_SECONDS = 0.5
HEALTH_TIMEOUT_SECONDS = 15.0

AIDASH_DATA_KINDS = frozenset(
    {"tasks", "runs", "drive", "people", "duties", "decisions", "spend", "settings"}
)
ALLOWED_BUNDLED_LANGUAGES = frozenset({"python", "typescript", "deno"})
FORBIDDEN_SHELL_LANGUAGES = frozenset({"shell", "sh", "bash", "zsh"})
LOOPBACK_IPS = frozenset({"127.0.0.1", "::1", "::ffff:127.0.0.1"})

HOP_BY_HOP_HEADERS = frozenset(
    {
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    }
)

STRIPPED_RESPONSE_HEADERS = frozenset(
    {
        "x-aidash-viewer-token",
        "x-aidash-run-token",
        "x-aidash-internal-token",
        "x-aidash-credential",
        "x-aidash-placement-token",
        "x-aidash-viewer-id",
        "proxy-authorization",
    }
)


class PodValidationError(ValueError):
    """Raised when an app manifest or bundled Script tool violates App Pod policy."""

    def __init__(self, code: str, message: str, status: int = 403) -> None:
        super().__init__(message)
        self.code = code
        self.message = message
        self.status = status


def strip_internal_headers(headers: list[tuple[str, str]]) -> list[tuple[str, str]]:
    """Drop hop-by-hop and internal Aidash token headers from outgoing responses."""
    cleaned: list[tuple[str, str]] = []
    for name, value in headers:
        lower = name.lower()
        if lower in STRIPPED_RESPONSE_HEADERS or lower in HOP_BY_HOP_HEADERS:
            continue
        cleaned.append((name, value))
    return cleaned


def validate_declared_effect(effect: Any) -> str:
    """Validate one unified Declared Effect for an App Pod or bundled Script tool."""
    if not isinstance(effect, str) or not effect or any(c.isspace() for c in effect):
        raise PodValidationError("invalid_effect", f"Invalid declared effect: {effect!r}", 400)
    if effect.startswith("external:"):
        raise PodValidationError(
            "forbidden_effect",
            f"Bundled tools and App Pods cannot declare external effect {effect!r}.",
            403,
        )
    if effect.startswith("agent:"):
        raise PodValidationError(
            "forbidden_effect",
            f"Bundled tools and App Pods cannot declare agent effect {effect!r}.",
            403,
        )
    if effect in {"records:read", "records:write", "notify", "events:emit"}:
        return effect
    if effect.startswith("aidash:"):
        kind = effect.split(":", 1)[1]
        if kind in AIDASH_DATA_KINDS:
            return effect
        raise PodValidationError("invalid_effect", f"Unknown aidash data kind: {effect!r}", 400)
    if effect.startswith("model:"):
        model_name = effect.split(":", 1)[1]
        if model_name:
            return effect
        raise PodValidationError("invalid_effect", f"Empty model name in effect: {effect!r}", 400)
    raise PodValidationError("invalid_effect", f"Unknown declared effect: {effect!r}", 400)


def validate_effects_list(effects: Any) -> list[str]:
    if effects is None:
        return []
    if not isinstance(effects, list):
        raise PodValidationError("invalid_effect", "declared_effects must be a list.", 400)
    return [validate_declared_effect(item) for item in effects]


def resolve_inside_package(pkg_dir: pathlib.Path, rel_path: str) -> pathlib.Path:
    if not isinstance(rel_path, str) or not rel_path or "\0" in rel_path:
        raise PodValidationError("invalid_path", f"Invalid package path: {rel_path!r}", 400)
    candidate_rel = pathlib.PurePosixPath(rel_path)
    if candidate_rel.is_absolute() or ".." in candidate_rel.parts:
        raise PodValidationError(
            "invalid_path", f"Package path escapes root: {rel_path!r}", 400
        )
    root = pkg_dir.resolve()
    resolved = (root / rel_path).resolve()
    if not resolved.is_relative_to(root):
        raise PodValidationError(
            "invalid_path", f"Package path resolves outside root: {rel_path!r}", 400
        )
    return resolved


def load_app_manifest(pkg_dir: pathlib.Path) -> dict[str, Any]:
    manifest_path = resolve_inside_package(pkg_dir, "app.json")
    if not manifest_path.is_file():
        raise PodValidationError("missing_manifest", f"Missing app.json in {pkg_dir}", 500)
    try:
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise PodValidationError("invalid_manifest", f"Failed to parse app.json: {exc}", 500) from exc
    if not isinstance(manifest, dict):
        raise PodValidationError("invalid_manifest", "app.json must be a JSON object.", 500)
    validate_effects_list(manifest.get("declared_effects", []))
    entry = manifest.get("entry", "server.ts")
    entry_path = resolve_inside_package(pkg_dir, entry)
    if not entry_path.is_file():
        raise PodValidationError("missing_entry", f"Entry module not found: {entry}", 500)
    return manifest


def validate_bundled_tool(
    manifest: dict[str, Any], pkg_dir: pathlib.Path, tool_name: str
) -> dict[str, Any]:
    """Find and policy-check a bundled Script tool declared in app.json."""
    tools = manifest.get("bundled_tools", [])
    if not isinstance(tools, list):
        raise PodValidationError("invalid_manifest", "bundled_tools must be a list.", 500)

    app_id = str(manifest.get("id", ""))
    matched: dict[str, Any] | None = None
    for item in tools:
        if not isinstance(item, dict):
            continue
        name = item.get("name")
        if not isinstance(name, str) or not name:
            continue
        qualified = f"{app_id}.{name}" if app_id else name
        if tool_name == name or tool_name == qualified:
            matched = item
            break

    if matched is None:
        raise PodValidationError(
            "tool_not_found", f"Bundled tool {tool_name!r} is not declared.", 404
        )

    raw_lang = matched.get("language", matched.get("runtime", ""))
    lang = raw_lang.lower().strip() if isinstance(raw_lang, str) else ""
    if lang in FORBIDDEN_SHELL_LANGUAGES:
        raise PodValidationError(
            "shell_tool_forbidden",
            f"Bundled tool {tool_name!r} uses forbidden shell runtime {raw_lang!r}.",
            403,
        )
    if lang not in ALLOWED_BUNDLED_LANGUAGES:
        raise PodValidationError(
            "unsupported_language",
            f"Bundled tool {tool_name!r} uses unsupported runtime {raw_lang!r}.",
            400,
        )

    effects = validate_effects_list(matched.get("declared_effects", []))
    entry = matched.get("entry")
    if not isinstance(entry, str) or not entry:
        raise PodValidationError(
            "invalid_tool", f"Bundled tool {tool_name!r} is missing an entry path.", 400
        )
    entry_path = resolve_inside_package(pkg_dir, entry)
    if not entry_path.is_file():
        raise PodValidationError(
            "missing_tool_entry", f"Bundled tool entry not found: {entry}", 404
        )
    return {
        "name": matched["name"],
        "language": lang,
        "entry_path": entry_path,
        "declared_effects": effects,
    }


def api_net_allowlist(api_url: str) -> tuple[str, bool]:
    """Return (deno --allow-net host spec, is_custom_loopback_override)."""
    parsed = urlparse(api_url)
    host = (parsed.hostname or "").lower()
    if host == DEFAULT_API_HOST:
        if parsed.port and parsed.port != (443 if parsed.scheme == "https" else 80):
            return f"{DEFAULT_API_HOST}:{parsed.port}", True
        return DEFAULT_API_HOST, False
    if host in {"127.0.0.1", "::1", "localhost"}:
        port = parsed.port or (443 if parsed.scheme == "https" else 80)
        return f"{host}:{port}", True
    raise PodValidationError(
        "invalid_api_url",
        f"App Pod API URL host must be {DEFAULT_API_HOST!r} (or loopback for local tests), got {host!r}.",
        400,
    )


def build_deno_command(
    *,
    deno_bin: str,
    host_ts: pathlib.Path,
    pkg_dir: pathlib.Path,
    sock_path: pathlib.Path,
    entry: str = "server.ts",
    api_url: str = DEFAULT_API_URL,
) -> tuple[list[str], dict[str, str]]:
    """Build the hardened Deno command and child env for hosting the App Server."""
    allow_net, is_override = api_net_allowlist(api_url)
    cmd = [
        deno_bin,
        "run",
        "--no-prompt",
        "--cached-only",
        f"--allow-net={allow_net},unix:{sock_path}",
        f"--allow-read={pkg_dir},{sock_path}",
        f"--allow-write={sock_path}",
    ]
    env = {
        "PATH": os.environ.get("PATH", "/usr/local/bin:/usr/bin:/bin"),
        "TMPDIR": os.environ.get("TMPDIR", "/tmp"),
        "DENO_DIR": os.environ.get("DENO_DIR", "/tmp/deno-dir"),
    }
    if is_override:
        cmd.append("--allow-env=AIDASH_API_URL")
        env["AIDASH_API_URL"] = api_url
    cmd.extend([str(host_ts), str(pkg_dir), str(sock_path), entry])
    return cmd, env


def build_tool_command(
    *,
    tool: dict[str, Any],
    python_bin: str,
    deno_bin: str,
    api_url: str,
    viewer_token: str,
) -> tuple[list[str], dict[str, str]]:
    """Build the isolated subprocess command and env for a bundled Script tool."""
    lang = tool["language"]
    entry_path: pathlib.Path = tool["entry_path"]
    effects: list[str] = tool["declared_effects"]
    is_pure = len(effects) == 0

    env = {
        "PATH": os.environ.get("PATH", "/usr/local/bin:/usr/bin:/bin"),
        "TMPDIR": os.environ.get("TMPDIR", "/tmp"),
        "DENO_DIR": os.environ.get("DENO_DIR", "/tmp/deno-dir"),
    }

    if lang == "python":
        cmd = [python_bin, "-I", str(entry_path)]
        if not is_pure:
            env["AIDASH_API_URL"] = api_url
            if viewer_token:
                env["AIDASH_VIEWER_TOKEN"] = viewer_token
        return cmd, env

    # TypeScript via Deno: zero permissions when pure.
    cmd = [deno_bin, "run", "--no-prompt", "--cached-only"]
    if not is_pure:
        allow_net, _ = api_net_allowlist(api_url)
        cmd.append(f"--allow-net={allow_net}")
        cmd.append("--allow-env=AIDASH_API_URL,AIDASH_VIEWER_TOKEN")
        env["AIDASH_API_URL"] = api_url
        if viewer_token:
            env["AIDASH_VIEWER_TOKEN"] = viewer_token
    cmd.append(str(entry_path))
    return cmd, env


def terminate_process_group(
    proc: subprocess.Popen[bytes], grace_seconds: float = TERMINATE_GRACE_SECONDS
) -> None:
    """Terminate a subprocess and its entire process group cleanly."""
    if proc.poll() is not None:
        return
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except ProcessLookupError:
        return
    deadline = time.monotonic() + grace_seconds
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            return
        time.sleep(0.02)
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    try:
        proc.wait(timeout=2.0)
    except subprocess.TimeoutExpired:
        pass


def client_disconnected(sock: socket.socket) -> bool:
    """Detect EOF or RST on an HTTP socket while waiting to emit a response."""
    try:
        readable, _, errored = select.select([sock], [], [sock], 0)
        if errored:
            return True
        if not readable:
            return False
        peek = sock.recv(1, socket.MSG_PEEK)
        return peek == b""
    except (BlockingIOError, InterruptedError):
        return False
    except OSError:
        return True


def _drain_stream(stream: Any, limit: int, chunks: list[bytes], overflow: list[bool]) -> None:
    total = 0
    try:
        while True:
            chunk = stream.read(65536)
            if not chunk:
                break
            if total < limit:
                keep = chunk[: limit - total]
                chunks.append(keep)
                total += len(keep)
                if len(keep) < len(chunk):
                    overflow[0] = True
            else:
                overflow[0] = True
    finally:
        try:
            stream.close()
        except OSError:
            pass


def _write_stdin(stream: Any, payload: bytes) -> None:
    try:
        if payload:
            stream.write(payload)
        stream.flush()
    except OSError:
        pass
    finally:
        try:
            stream.close()
        except OSError:
            pass


def run_bundled_tool_process(
    *,
    cmd: list[str],
    env: dict[str, str],
    input_bytes: bytes,
    conn: socket.socket | None,
    timeout_seconds: float | None = None,
    viewer_token: str = "",
) -> tuple[str, int, bytes]:
    """Run a bundled tool subprocess and kill it immediately on client disconnect.

    Returns a tuple `(status, http_code, json_body_bytes)` where `status` is one
    of `"ok"`, `"canceled"`, `"timeout"`, or `"error"`.
    """
    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
        start_new_session=True,
        shell=False,
    )
    stdout_chunks: list[bytes] = []
    stderr_chunks: list[bytes] = []
    stdout_overflow = [False]
    stderr_overflow = [False]

    writer = threading.Thread(
        target=_write_stdin, args=(proc.stdin, input_bytes), daemon=True
    )
    out_reader = threading.Thread(
        target=_drain_stream,
        args=(proc.stdout, MAX_TOOL_OUTPUT_BYTES, stdout_chunks, stdout_overflow),
        daemon=True,
    )
    err_reader = threading.Thread(
        target=_drain_stream,
        args=(proc.stderr, 65536, stderr_chunks, stderr_overflow),
        daemon=True,
    )
    writer.start()
    out_reader.start()
    err_reader.start()

    deadline = (time.monotonic() + timeout_seconds) if timeout_seconds is not None else None
    try:
        while proc.poll() is None:
            if conn is not None and client_disconnected(conn):
                terminate_process_group(proc)
                return ("canceled", 499, b"")
            if deadline is not None and time.monotonic() >= deadline:
                terminate_process_group(proc)
                err_body = json.dumps(
                    {"error": "tool_timeout", "message": "Bundled tool exceeded timeout."}
                ).encode("utf-8")
                return ("timeout", 504, err_body)
            time.sleep(POLL_INTERVAL_SECONDS)
    finally:
        if proc.poll() is None:
            terminate_process_group(proc)
        writer.join(timeout=1.0)
        out_reader.join(timeout=1.0)
        err_reader.join(timeout=1.0)

    raw_out = b"".join(stdout_chunks)
    raw_err = b"".join(stderr_chunks).decode("utf-8", errors="replace")
    if viewer_token:
        raw_err = raw_err.replace(viewer_token, "[redacted]")

    if stdout_overflow[0]:
        return (
            "error",
            502,
            json.dumps(
                {"error": "output_too_large", "message": "Tool stdout exceeded 8 MiB."}
            ).encode("utf-8"),
        )
    if proc.returncode != 0:
        return (
            "error",
            502,
            json.dumps(
                {
                    "error": "tool_failed",
                    "exit_code": proc.returncode,
                    "message": raw_err.strip() or f"Tool exited with code {proc.returncode}.",
                }
            ).encode("utf-8"),
        )
    try:
        parsed = json.loads(raw_out.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        return (
            "error",
            502,
            json.dumps(
                {
                    "error": "invalid_tool_output",
                    "message": "Bundled tool did not emit valid JSON on stdout.",
                }
            ).encode("utf-8"),
        )
    return ("ok", 200, json.dumps(parsed).encode("utf-8"))


class UnixHTTPConnection(http.client.HTTPConnection):
    """HTTP/1.1 client speaking to the Deno host over a private Unix socket."""

    def __init__(self, sock_path: pathlib.Path, timeout: float = 60.0) -> None:
        super().__init__("localhost", timeout=timeout)
        self._sock_path = str(sock_path)

    def connect(self) -> None:
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        sock.connect(self._sock_path)
        self.sock = sock


class AppPodRuntime:
    """Owns the Deno App Server child process and package manifest state."""

    def __init__(
        self,
        *,
        pkg_dir: pathlib.Path,
        api_url: str = DEFAULT_API_URL,
        deno_bin: str = "deno",
        python_bin: str = sys.executable,
        host_ts: pathlib.Path = DEFAULT_HOST_TS,
        tool_timeout_seconds: float | None = None,
    ) -> None:
        self.pkg_dir = pkg_dir.resolve()
        self.api_url = api_url
        self.deno_bin = deno_bin
        self.python_bin = python_bin
        self.host_ts = host_ts.resolve()
        self.tool_timeout_seconds = tool_timeout_seconds
        self.manifest = load_app_manifest(self.pkg_dir)
        self._tmp_dir = pathlib.Path(tempfile.mkdtemp(prefix="aidash-app-pod-")).resolve()
        os.chmod(self._tmp_dir, 0o700)
        self.sock_path = self._tmp_dir / "app.sock"
        self.proc: subprocess.Popen[str] | None = None
        self.ready = False

    def start(self, wait_timeout: float = HEALTH_TIMEOUT_SECONDS) -> None:
        entry = str(self.manifest.get("entry", "server.ts"))
        cmd, env = build_deno_command(
            deno_bin=self.deno_bin,
            host_ts=self.host_ts,
            pkg_dir=self.pkg_dir,
            sock_path=self.sock_path,
            entry=entry,
            api_url=self.api_url,
        )
        self.proc = subprocess.Popen(
            cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            text=True,
            start_new_session=True,
            shell=False,
        )
        ready_event = threading.Event()
        stderr_lines: list[str] = []

        def _watch_stdout() -> None:
            assert self.proc is not None and self.proc.stdout is not None
            for line in self.proc.stdout:
                if line.strip() == "READY":
                    ready_event.set()
                    break

        def _watch_stderr() -> None:
            assert self.proc is not None and self.proc.stderr is not None
            for line in self.proc.stderr:
                if len(stderr_lines) < 50:
                    stderr_lines.append(line.rstrip())

        threading.Thread(target=_watch_stdout, daemon=True).start()
        threading.Thread(target=_watch_stderr, daemon=True).start()

        deadline = time.monotonic() + wait_timeout
        while time.monotonic() < deadline:
            if ready_event.is_set() and self.sock_path.exists():
                self.ready = True
                return
            if self.proc.poll() is not None:
                break
            time.sleep(0.05)

        detail = "\n".join(stderr_lines).strip()
        self.stop()
        raise RuntimeError(f"Deno App Server failed to start: {detail or 'timeout'}")

    def is_healthy(self) -> bool:
        return self.ready and self.proc is not None and self.proc.poll() is None

    def stop(self) -> None:
        self.ready = False
        if self.proc is not None:
            if self.proc.poll() is None:
                try:
                    os.killpg(self.proc.pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass
                deadline = time.monotonic() + TERMINATE_GRACE_SECONDS
                while time.monotonic() < deadline and self.proc.poll() is None:
                    time.sleep(0.02)
                if self.proc.poll() is None:
                    try:
                        os.killpg(self.proc.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                try:
                    self.proc.wait(timeout=2.0)
                except subprocess.TimeoutExpired:
                    pass
            for stream in (self.proc.stdout, self.proc.stderr):
                if stream is not None:
                    try:
                        stream.close()
                    except OSError:
                        pass
            self.proc = None
        shutil.rmtree(self._tmp_dir, ignore_errors=True)


def make_handler(runtime: AppPodRuntime) -> type[BaseHTTPRequestHandler]:
    class AppPodRequestHandler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            # Do not log request lines or headers that could carry sensitive values.
            return

        def _send_bytes(
            self,
            status: int,
            body: bytes,
            content_type: str = "application/json",
            extra_headers: list[tuple[str, str]] | None = None,
        ) -> None:
            headers = strip_internal_headers(extra_headers or [])
            try:
                self.send_response(status)
                has_ct = any(k.lower() == "content-type" for k, _ in headers)
                if not has_ct:
                    self.send_header("Content-Type", content_type)
                for name, value in headers:
                    if name.lower() == "content-length":
                        continue
                    self.send_header(name, value)
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Connection", "close")
                self.close_connection = True
                self.end_headers()
                if self.command != "HEAD" and body:
                    self.wfile.write(body)
                self.wfile.flush()
            except OSError:
                pass

        def _send_json_error(self, status: int, code: str, message: str) -> None:
            payload = json.dumps({"error": code, "message": message}).encode("utf-8")
            self._send_bytes(status, payload, "application/json")

        def _read_request_body(self) -> bytes | None:
            raw_len = self.headers.get("Content-Length")
            if raw_len is None:
                return b""
            try:
                length = int(raw_len)
            except ValueError:
                self._send_json_error(400, "invalid_content_length", "Invalid Content-Length header.")
                return None
            if length < 0 or length > MAX_REQUEST_BODY_BYTES:
                self._send_json_error(413, "payload_too_large", "Request body exceeds 64 MiB limit.")
                return None
            if length == 0:
                return b""
            return self.rfile.read(length)

        def _handle_health(self) -> None:
            healthy = runtime.is_healthy()
            body = json.dumps(
                {
                    "status": "ok" if healthy else "starting",
                    "deno_ready": healthy,
                    "app_id": runtime.manifest.get("id"),
                    "version": runtime.manifest.get("version"),
                }
            ).encode("utf-8")
            self._send_bytes(200 if healthy else 503, body, "application/json")

        def _handle_tool(self, tool_name: str) -> None:
            client_ip = self.client_address[0]
            if client_ip not in LOOPBACK_IPS:
                self._send_json_error(
                    403, "loopback_only", "Bundled tool endpoint accepts loopback callers only."
                )
                return
            if self.command != "POST":
                self._send_json_error(405, "method_not_allowed", "Use POST to invoke bundled tools.")
                return
            body = self._read_request_body()
            if body is None:
                return
            if body:
                try:
                    json.loads(body.decode("utf-8"))
                except (UnicodeDecodeError, json.JSONDecodeError):
                    self._send_json_error(400, "invalid_json", "Tool input must be valid JSON.")
                    return
            else:
                body = b"{}"

            try:
                tool = validate_bundled_tool(runtime.manifest, runtime.pkg_dir, tool_name)
                viewer_token = self.headers.get("X-Aidash-Viewer-Token", "")
                cmd, env = build_tool_command(
                    tool=tool,
                    python_bin=runtime.python_bin,
                    deno_bin=runtime.deno_bin,
                    api_url=runtime.api_url,
                    viewer_token=viewer_token,
                )
            except PodValidationError as exc:
                self._send_json_error(exc.status, exc.code, exc.message)
                return

            status, code, payload = run_bundled_tool_process(
                cmd=cmd,
                env=env,
                input_bytes=body,
                conn=self.connection,
                timeout_seconds=runtime.tool_timeout_seconds,
                viewer_token=viewer_token,
            )
            if status == "canceled":
                self.close_connection = True
                return
            self._send_bytes(code, payload, "application/json")

        def _proxy_to_deno(self) -> None:
            if not runtime.is_healthy():
                self._send_json_error(503, "app_not_ready", "App Server is not ready.")
                return
            body = self._read_request_body()
            if body is None:
                return
            forward_headers: dict[str, str] = {}
            for name, value in self.headers.items():
                lower = name.lower()
                if lower in HOP_BY_HOP_HEADERS or lower in {"host", "content-length"}:
                    continue
                forward_headers[name] = value

            conn: UnixHTTPConnection | None = None
            try:
                conn = UnixHTTPConnection(runtime.sock_path, timeout=60.0)
                conn.request(
                    self.command,
                    self.path,
                    body=body if body else None,
                    headers=forward_headers,
                )
                upstream = conn.getresponse()
                resp_body = upstream.read() if self.command != "HEAD" else b""
                resp_headers = list(upstream.getheaders())
                self._send_bytes(
                    upstream.status,
                    resp_body,
                    extra_headers=resp_headers,
                )
            except OSError as exc:
                self._send_json_error(502, "upstream_error", f"Failed to reach App Server: {exc}")
            finally:
                if conn is not None:
                    conn.close()

        def _dispatch(self) -> None:
            parsed = urlparse(self.path)
            if parsed.path == "/_health" and self.command in {"GET", "HEAD"}:
                self._handle_health()
                return
            if parsed.path.startswith("/_tools/"):
                tool_name = unquote(parsed.path[len("/_tools/") :])
                self._handle_tool(tool_name)
                return
            self._proxy_to_deno()

        def do_GET(self) -> None:  # noqa: N802
            self._dispatch()

        def do_HEAD(self) -> None:  # noqa: N802
            self._dispatch()

        def do_POST(self) -> None:  # noqa: N802
            self._dispatch()

        def do_PUT(self) -> None:  # noqa: N802
            self._dispatch()

        def do_PATCH(self) -> None:  # noqa: N802
            self._dispatch()

        def do_DELETE(self) -> None:  # noqa: N802
            self._dispatch()

        def do_OPTIONS(self) -> None:  # noqa: N802
            self._dispatch()

    return AppPodRequestHandler


def create_server(
    host: str, port: int, runtime: AppPodRuntime
) -> ThreadingHTTPServer:
    server = ThreadingHTTPServer((host, port), make_handler(runtime))
    server.daemon_threads = True
    return server


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Aidash App Pod supervisor")
    parser.add_argument("--host", default=os.environ.get("AIDASH_APP_HOST", "0.0.0.0"))
    parser.add_argument("--port", type=int, default=int(os.environ.get("AIDASH_APP_PORT", "8080")))
    parser.add_argument(
        "--pkg-dir",
        type=pathlib.Path,
        default=pathlib.Path(os.environ.get("AIDASH_APP_PKG_DIR", DEFAULT_PKG_DIR)),
    )
    parser.add_argument(
        "--api-url",
        default=os.environ.get("AIDASH_API_URL", DEFAULT_API_URL),
    )
    parser.add_argument("--deno-bin", default=os.environ.get("DENO_BIN", "deno"))
    args = parser.parse_args(argv)

    runtime = AppPodRuntime(
        pkg_dir=args.pkg_dir,
        api_url=args.api_url,
        deno_bin=args.deno_bin,
    )
    runtime.start()
    server = create_server(args.host, args.port, runtime)

    def _shutdown(_signum: int, _frame: Any) -> None:
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, _shutdown)
    signal.signal(signal.SIGINT, _shutdown)
    try:
        server.serve_forever(poll_interval=0.2)
    finally:
        server.server_close()
        runtime.stop()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
