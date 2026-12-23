#!/usr/bin/env python3
"""Unit and integration tests for runner/app_pod/supervisor.py and host.ts."""

from __future__ import annotations

import http.client
import json
import os
import pathlib
import shutil
import socket
import sys
import tempfile
import threading
import time
import unittest

APP_POD_DIR = pathlib.Path(__file__).resolve().parent
if str(APP_POD_DIR) not in sys.path:
    sys.path.insert(0, str(APP_POD_DIR))

import supervisor  # noqa: E402


def _pid_exists(pid: int) -> bool:
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


def _write_test_app_pkg(root: pathlib.Path, tools: list[dict] | None = None) -> None:
    manifest = {
        "schema_version": 1,
        "id": "example.echo",
        "version": "1.0.0",
        "source": "builtin",
        "entry": "server.ts",
        "static_dir": "static",
        "declared_effects": ["records:read"],
        "bundled_tools": tools or [],
    }
    (root / "app.json").write_text(json.dumps(manifest), encoding="utf-8")
    (root / "static").mkdir(exist_ok=True)
    (root / "server.ts").write_text(
        """
export default {
  async fetch(request: Request): Promise<Response> {
    const token = request.headers.get("x-aidash-viewer-token") ?? "";
    const htmx = request.headers.get("hx-request") ?? "";
    return new Response(
      JSON.stringify({
        method: request.method,
        path: new URL(request.url).pathname,
        saw_token: token === "viewer-secret-xyz",
        saw_htmx: htmx === "true",
      }),
      {
        status: 200,
        headers: {
          "content-type": "application/json",
          "x-aidash-viewer-token": token,
          "x-aidash-internal-token": "must-strip",
          "x-app-ok": "1",
        },
      },
    );
  },
};
""",
        encoding="utf-8",
    )


class PolicyAndCommandTests(unittest.TestCase):
    def test_deno_command_uses_hardened_defaults(self) -> None:
        cmd, env = supervisor.build_deno_command(
            deno_bin="deno",
            host_ts=pathlib.Path("/opt/aidash/app_pod/host.ts"),
            pkg_dir=pathlib.Path("/app/pkg"),
            sock_path=pathlib.Path("/tmp/pod/app.sock"),
        )
        self.assertIn("--no-prompt", cmd)
        self.assertIn("--cached-only", cmd)
        self.assertIn("--allow-net=api.aidash.internal,unix:/tmp/pod/app.sock", cmd)
        self.assertIn("--allow-read=/app/pkg,/tmp/pod/app.sock", cmd)
        self.assertIn("--allow-write=/tmp/pod/app.sock", cmd)
        self.assertFalse(any(arg.startswith("--allow-env") for arg in cmd))
        self.assertFalse(any(arg.startswith("--allow-run") for arg in cmd))
        self.assertNotIn("AIDASH_API_URL", env)

    def test_api_url_rejects_external_host(self) -> None:
        with self.assertRaises(supervisor.PodValidationError) as ctx:
            supervisor.api_net_allowlist("https://evil.example.com/")
        self.assertEqual(ctx.exception.code, "invalid_api_url")

    def test_pure_deno_tool_gets_zero_permissions(self) -> None:
        cmd, env = supervisor.build_tool_command(
            tool={
                "name": "calc",
                "language": "typescript",
                "entry_path": pathlib.Path("/app/pkg/tools/calc.ts"),
                "declared_effects": [],
            },
            python_bin="python3",
            deno_bin="deno",
            api_url="http://api.aidash.internal/",
            viewer_token="vt-secret",
        )
        self.assertEqual(
            cmd, ["deno", "run", "--no-prompt", "--cached-only", "/app/pkg/tools/calc.ts"]
        )
        self.assertNotIn("AIDASH_VIEWER_TOKEN", env)
        self.assertNotIn("AIDASH_API_URL", env)

    def test_rejects_shell_and_forbidden_effects(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            pkg = pathlib.Path(tmp)
            (pkg / "sh_tool.sh").write_text("#!/bin/sh\necho {}\n", encoding="utf-8")
            (pkg / "ext.py").write_text("print('{}')\n", encoding="utf-8")
            manifest = {
                "id": "example.bad",
                "entry": "server.ts",
                "bundled_tools": [
                    {"name": "run-sh", "language": "shell", "entry": "sh_tool.sh", "declared_effects": []},
                    {"name": "call-ext", "language": "python", "entry": "ext.py", "declared_effects": ["external:github"]},
                    {"name": "call-agent", "language": "python", "entry": "ext.py", "declared_effects": ["agent:researcher"]},
                ],
            }
            for tool_name, expected_code in [
                ("run-sh", "shell_tool_forbidden"),
                ("call-ext", "forbidden_effect"),
                ("call-agent", "forbidden_effect"),
            ]:
                with self.subTest(tool=tool_name):
                    with self.assertRaises(supervisor.PodValidationError) as ctx:
                        supervisor.validate_bundled_tool(manifest, pkg, tool_name)
                    self.assertEqual(ctx.exception.status, 403)
                    self.assertEqual(ctx.exception.code, expected_code)

    def test_events_effect_is_known(self) -> None:
        self.assertEqual(supervisor.validate_effects_list(["events:emit"]), ["events:emit"])
        with self.assertRaises(supervisor.PodValidationError) as ctx:
            supervisor.validate_declared_effect("events:read")
        self.assertEqual(ctx.exception.code, "invalid_effect")

    def test_manifest_rejects_external_and_agent_effects(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            pkg = pathlib.Path(tmp)
            (pkg / "server.ts").write_text("export default { fetch: () => new Response('ok') };\n", encoding="utf-8")
            for effect in ("external:slack", "agent:default"):
                (pkg / "app.json").write_text(
                    json.dumps({"id": "bad", "entry": "server.ts", "declared_effects": [effect]}),
                    encoding="utf-8",
                )
                with self.assertRaises(supervisor.PodValidationError) as ctx:
                    supervisor.load_app_manifest(pkg)
                self.assertEqual(ctx.exception.code, "forbidden_effect")


class SupervisorHttpTests(unittest.TestCase):
    def _start_server(self, pkg: pathlib.Path, *, start_deno: bool = False):
        runtime = supervisor.AppPodRuntime(pkg_dir=pkg)
        if start_deno:
            runtime.start()
        server = supervisor.create_server("127.0.0.1", 0, runtime)
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        thread.start()
        return runtime, server, port, thread

    def _stop_server(self, runtime, server, thread) -> None:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2.0)
        runtime.stop()

    def test_health_reports_starting_when_deno_not_ready(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            pkg = pathlib.Path(tmp)
            _write_test_app_pkg(pkg)
            runtime, server, port, thread = self._start_server(pkg, start_deno=False)
            try:
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                conn.request("GET", "/_health")
                resp = conn.getresponse()
                data = json.loads(resp.read().decode("utf-8"))
                conn.close()
                self.assertEqual(resp.status, 503)
                self.assertEqual(data["status"], "starting")
                self.assertFalse(data["deno_ready"])
            finally:
                self._stop_server(runtime, server, thread)

    def test_tool_refusals_and_abort_on_client_disconnect(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            pkg = pathlib.Path(tmp)
            pid_file = pkg / "child.pid"
            (pkg / "echo.py").write_text(
                "import json, sys\nprint(json.dumps({'echo': json.load(sys.stdin)}))\n",
                encoding="utf-8",
            )
            (pkg / "slow.py").write_text(
                f"import os, pathlib, time\n"
                f"pathlib.Path({str(pid_file)!r}).write_text(str(os.getpid()))\n"
                f"time.sleep(30)\n"
                f"print('{{}}')\n",
                encoding="utf-8",
            )
            (pkg / "bad.sh").write_text("#!/bin/sh\necho '{}'\n", encoding="utf-8")
            _write_test_app_pkg(
                pkg,
                tools=[
                    {"name": "echo", "language": "python", "entry": "echo.py", "declared_effects": []},
                    {"name": "slow", "language": "python", "entry": "slow.py", "declared_effects": []},
                    {"name": "bad-shell", "language": "shell", "entry": "bad.sh", "declared_effects": []},
                    {"name": "bad-ext", "language": "python", "entry": "echo.py", "declared_effects": ["external:stripe"]},
                    {"name": "bad-agent", "language": "python", "entry": "echo.py", "declared_effects": ["agent:planner"]},
                ],
            )
            runtime, server, port, thread = self._start_server(pkg, start_deno=False)
            try:
                # Valid pure Python tool succeeds.
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                conn.request("POST", "/_tools/echo", body=json.dumps({"x": 7}), headers={"Content-Type": "application/json"})
                resp = conn.getresponse()
                body = json.loads(resp.read().decode("utf-8"))
                conn.close()
                self.assertEqual(resp.status, 200)
                self.assertEqual(body, {"echo": {"x": 7}})

                # Forbidden tools return 403.
                for name, expected_code in [
                    ("bad-shell", "shell_tool_forbidden"),
                    ("bad-ext", "forbidden_effect"),
                    ("bad-agent", "forbidden_effect"),
                ]:
                    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                    conn.request("POST", f"/_tools/{name}", body="{}", headers={"Content-Type": "application/json"})
                    resp = conn.getresponse()
                    err = json.loads(resp.read().decode("utf-8"))
                    conn.close()
                    self.assertEqual(resp.status, 403)
                    self.assertEqual(err["error"], expected_code)

                # Aborting the HTTP client socket kills the running bundled tool child.
                sock = socket.create_connection(("127.0.0.1", port), timeout=5)
                req = (
                    b"POST /_tools/slow HTTP/1.1\r\n"
                    b"Host: 127.0.0.1\r\n"
                    b"Content-Type: application/json\r\n"
                    b"Content-Length: 2\r\n\r\n{}"
                )
                sock.sendall(req)

                deadline = time.monotonic() + 5.0
                while not pid_file.exists() and time.monotonic() < deadline:
                    time.sleep(0.02)
                self.assertTrue(pid_file.exists(), "slow tool did not start")
                child_pid = int(pid_file.read_text(encoding="utf-8").strip())

                sock.close()

                kill_deadline = time.monotonic() + 5.0
                while _pid_exists(child_pid) and time.monotonic() < kill_deadline:
                    time.sleep(0.05)
                self.assertFalse(_pid_exists(child_pid), f"child pid {child_pid} survived client disconnect")
            finally:
                self._stop_server(runtime, server, thread)

    def test_deno_proxy_forwards_token_and_strips_response_headers(self) -> None:
        if shutil.which("deno") is None:
            self.skipTest("deno is not installed")
        with tempfile.TemporaryDirectory() as tmp:
            pkg = pathlib.Path(tmp)
            _write_test_app_pkg(pkg)
            runtime, server, port, thread = self._start_server(pkg, start_deno=True)
            try:
                # /_health returns 200 when Deno is ready.
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                conn.request("GET", "/_health")
                resp = conn.getresponse()
                health = json.loads(resp.read().decode("utf-8"))
                conn.close()
                self.assertEqual(resp.status, 200)
                self.assertEqual(health["status"], "ok")
                self.assertTrue(health["deno_ready"])

                # Proxy forwards X-Aidash-Viewer-Token & HX-Request, strips internal tokens on response.
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                conn.request(
                    "GET",
                    "/view",
                    headers={
                        "X-Aidash-Viewer-Token": "viewer-secret-xyz",
                        "HX-Request": "true",
                    },
                )
                resp = conn.getresponse()
                payload = json.loads(resp.read().decode("utf-8"))
                resp_headers = {k.lower(): v for k, v in resp.getheaders()}
                conn.close()
                self.assertEqual(resp.status, 200)
                self.assertEqual(
                    payload,
                    {"method": "GET", "path": "/view", "saw_token": True, "saw_htmx": True},
                )
                self.assertEqual(resp_headers.get("x-app-ok"), "1")
                self.assertNotIn("x-aidash-viewer-token", resp_headers)
                self.assertNotIn("x-aidash-internal-token", resp_headers)
            finally:
                self._stop_server(runtime, server, thread)


if __name__ == "__main__":
    unittest.main()
