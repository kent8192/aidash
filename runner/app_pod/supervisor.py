#!/usr/bin/env python3
"""App Pod supervisor for Tenant Apps (#1658).

- Launches the App Server of the mounted package with Deno via `host.ts`, over a
  private Unix socket. It may reach only the App API, through the Egress gateway
  that `HTTP_PROXY` names, and read only its package.
- Answers `GET /_health` once the App Server serves.
- Proxies every other request to it, and strips Aidash's internal headers from
  the responses.
- Ends when the App Server ends, so that Kubernetes starts both again, and lets
  open requests finish when it is told to stop.

Aidash checked the package before it sent it, and `receive.py` checked its digest.
A screen's bundled tools run through `call_tool.py`.
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
import pathlib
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
from urllib.parse import urlparse

DEFAULT_API_URL = "http://api.aidash.internal/"
DEFAULT_API_HOST = "api.aidash.internal"
DEFAULT_PKG_DIR = "/app/pkg"
DEFAULT_HOST_TS = pathlib.Path(__file__).resolve().parent / "host.ts"

MAX_REQUEST_BODY_BYTES = 64 * 1024 * 1024
TERMINATE_GRACE_SECONDS = 0.5
HEALTH_TIMEOUT_SECONDS = 90.0
# An idle connection must not hold up the end of the Pod for longer.
CLIENT_TIMEOUT_SECONDS = 30.0
# Accommodates the maximum 600s wait supported by `runAgent` in the App API.
PROXY_TIMEOUT_SECONDS = 610.0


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
    """The mounted package cannot be served."""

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
    entry = manifest.get("entry", "server.ts")
    entry_path = resolve_inside_package(pkg_dir, entry)
    if not entry_path.is_file():
        raise PodValidationError("missing_entry", f"Entry module not found: {entry}", 500)
    return manifest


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
    # Deno itself sends fetches through the proxy. The app cannot read its address.
    if proxy := os.environ.get("HTTP_PROXY"):
        env["HTTP_PROXY"] = proxy
    if is_override:
        cmd.append("--allow-env=AIDASH_API_URL")
        env["AIDASH_API_URL"] = api_url
    cmd.extend([str(host_ts), str(pkg_dir), str(sock_path), entry])
    return cmd, env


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
        host_ts: pathlib.Path = DEFAULT_HOST_TS,
    ) -> None:
        self.pkg_dir = pkg_dir.resolve()
        self.api_url = api_url
        self.deno_bin = deno_bin
        self.host_ts = host_ts.resolve()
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
                else:
                    # An unread pipe would block the app once it is full.
                    print(line, end="", file=sys.stderr, flush=True)

        def _watch_stderr() -> None:
            assert self.proc is not None and self.proc.stderr is not None
            for line in self.proc.stderr:
                if len(stderr_lines) < 50:
                    stderr_lines.append(line.rstrip())
                print(line, end="", file=sys.stderr, flush=True)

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
        timeout = CLIENT_TIMEOUT_SECONDS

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
                conn = UnixHTTPConnection(runtime.sock_path, timeout=PROXY_TIMEOUT_SECONDS)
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
    # Closing the server then waits for the requests it has (#1658 d12).
    server.daemon_threads = False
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

    def _watch_app() -> None:
        proc = runtime.proc
        if proc is not None:
            proc.wait()
            server.shutdown()

    threading.Thread(target=_watch_app, daemon=True).start()
    signal.signal(signal.SIGTERM, _shutdown)
    signal.signal(signal.SIGINT, _shutdown)
    try:
        server.serve_forever(poll_interval=0.2)
    finally:
        server.server_close()
        ended = not runtime.is_healthy()
        runtime.stop()
    return 1 if ended else 0


if __name__ == "__main__":
    raise SystemExit(main())
