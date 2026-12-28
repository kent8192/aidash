#!/usr/bin/env python3
"""Unit and integration tests for runner/app_pod/supervisor.py and host.ts."""

from __future__ import annotations

import base64
import hashlib
import http.client
import io
import json
import os
import pathlib
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import unittest
import zipfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

APP_POD_DIR = pathlib.Path(__file__).resolve().parent
if str(APP_POD_DIR) not in sys.path:
    sys.path.insert(0, str(APP_POD_DIR))

import receive  # noqa: E402
import supervisor  # noqa: E402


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


def _archive(files: dict[str, str]) -> tuple[bytes, str]:
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w") as package:
        for name, text in files.items():
            info = tarfile.TarInfo(name)
            info.size = len(text.encode())
            package.addfile(info, io.BytesIO(text.encode()))
    return out.getvalue(), hashlib.sha256(out.getvalue()).hexdigest()


class ReceiveTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = pathlib.Path(tmp.name)

    def test_a_package_appears_whole_and_only_once(self) -> None:
        waiting = threading.Thread(target=receive.wait, args=(self.root,), daemon=True)
        waiting.start()
        archive, digest = _archive({"app.json": "{}", "static/app.css": "a"})
        for _ in range(2):
            receive.receive(self.root, digest, archive)
        waiting.join(timeout=5)
        self.assertFalse(waiting.is_alive())
        self.assertEqual((self.root / "files/static/app.css").read_text(), "a")
        self.assertEqual([path.name for path in self.root.iterdir()], ["files"])

    def test_another_or_unsafe_package_leaves_nothing(self) -> None:
        archive, digest = _archive({"../out": "x"})
        for sent, named in [(archive, "0" * 64), (archive, digest)]:
            with self.assertRaises(receive.Refused):
                receive.receive(self.root, named, sent)
        self.assertEqual(list(self.root.iterdir()), [])
        link = io.BytesIO()
        with tarfile.open(fileobj=link, mode="w") as package:
            info = tarfile.TarInfo("app.json")
            info.type, info.linkname = tarfile.SYMTYPE, "/etc/passwd"
            package.addfile(info)
        with self.assertRaises(receive.Refused):
            receive.receive(self.root, hashlib.sha256(link.getvalue()).hexdigest(), link.getvalue())


class _Gateway(BaseHTTPRequestHandler):
    """Records what reaches the Egress gateway."""

    seen: list[tuple[str, str | None]] = []

    def do_GET(self) -> None:  # noqa: N802
        self.seen.append((self.path, self.headers.get("Authorization")))
        self.send_response(200)
        self.send_header("Content-Length", "2")
        self.end_headers()
        self.wfile.write(b"{}")

    def log_message(self, *args: object) -> None:
        pass


class ProcessTests(unittest.TestCase):
    """The supervisor as its container runs it, behind an Egress gateway."""

    def setUp(self) -> None:
        if shutil.which("deno") is None:
            self.skipTest("deno is not installed")
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.package = pathlib.Path(tmp.name)
        _Gateway.seen = []
        gateway = ThreadingHTTPServer(("127.0.0.1", 0), _Gateway)
        threading.Thread(target=gateway.serve_forever, daemon=True).start()
        self.addCleanup(gateway.server_close)
        self.addCleanup(gateway.shutdown)
        self.proxy = f"http://127.0.0.1:{gateway.server_address[1]}"

    def _run(self, server: str, tools: list[dict] | None = None) -> tuple[subprocess.Popen, int]:
        _write_test_app_pkg(self.package, tools)
        (self.package / "server.ts").write_text(server, encoding="utf-8")
        with socket.socket() as free:
            free.bind(("127.0.0.1", 0))
            port = free.getsockname()[1]
        env = {**os.environ, "HTTP_PROXY": self.proxy, "AIDASH_APP_PKG_DIR": str(self.package)}
        env.pop("AIDASH_API_URL", None)
        proc = subprocess.Popen(
            [sys.executable, "-I", str(APP_POD_DIR / "supervisor.py"), "--host", "127.0.0.1", "--port", str(port)],
            env=env,
            stderr=subprocess.DEVNULL,
        )
        self.addCleanup(lambda: proc.poll() is None and proc.kill())
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            try:
                if self._get(port, "/_health")[0] == 200:
                    return proc, port
            except OSError:
                time.sleep(0.1)
        self.fail("the App Server did not start")

    def _get(self, port: int, path: str) -> tuple[int, bytes]:
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=20)
        try:
            conn.request("GET", path)
            response = conn.getresponse()
            return response.status, response.read()
        finally:
            conn.close()

    def test_the_app_reaches_the_api_through_the_gateway_and_nothing_else(self) -> None:
        proc, port = self._run(
            """
export default { async fetch(request: Request): Promise<Response> {
  const target = new URL(request.url).pathname === "/api"
    ? "http://api.aidash.internal/graphql" : "http://example.com/";
  try { return new Response(await (await fetch(target)).text()); }
  catch (error) { return new Response((error as Error).name, { status: 418 }); }
} };
"""
        )
        self.assertEqual(self._get(port, "/api"), (200, b"{}"))
        self.assertEqual(self._get(port, "/other"), (418, b"NotCapable"))
        self.assertEqual([path for path, _ in _Gateway.seen], ["http://api.aidash.internal/graphql"])
        proc.terminate()
        self.assertEqual(proc.wait(timeout=20), 0)

    def test_open_requests_finish_when_the_pod_ends(self) -> None:
        proc, port = self._run(
            """
export default { async fetch(): Promise<Response> {
  console.log("x".repeat(200_000));
  await new Promise((done) => setTimeout(done, 1500));
  return new Response("done");
} };
"""
        )
        answers: list[tuple[int, bytes]] = []
        request = threading.Thread(target=lambda: answers.append(self._get(port, "/slow")))
        request.start()
        time.sleep(0.5)
        proc.terminate()
        request.join(timeout=20)
        self.assertEqual(answers, [(200, b"done")])
        self.assertEqual(proc.wait(timeout=20), 0)

    def test_the_pod_ends_with_its_app(self) -> None:
        proc, port = self._run(
            """
export default { fetch(): Response {
  setTimeout(() => { throw new Error("gone"); }, 0);
  return new Response("last");
} };
"""
        )
        self._get(port, "/")
        self.assertEqual(proc.wait(timeout=20), 1)

    def test_a_bundled_tool_calls_the_api_as_the_viewer(self) -> None:
        tools = [
            {"name": "ask", "runtime": "python", "entry": "ask.py", "declared_effects": ["records:read"]},
            {"name": "double", "runtime": "deno", "entry": "double.ts", "declared_effects": []},
            {"name": "where", "runtime": "python", "entry": "where.py", "declared_effects": ["records:read"]},
            {"name": "leak", "runtime": "python", "entry": "leak.py", "declared_effects": ["records:read"]},
        ]
        _write_test_app_pkg(self.package, tools)
        (self.package / "ask.py").write_text(
            "import json, os, sys, urllib.request\n"
            "asked = json.load(sys.stdin)\n"
            "import aidash\n"
            "request = urllib.request.Request('http://api.aidash.internal/graphql',"
            " headers={'Authorization': 'Bearer ' + os.environ['AIDASH_APP_TOKEN']})\n"
            "urllib.request.urlopen(request).read()\n"
            "print(json.dumps([asked, os.environ['AIDASH_NODE']]))\n"
        )
        (self.package / "where.py").write_text(
            "import json, os\nimport tiny\nprint(json.dumps([tiny.NAME, os.environ.get('AIDASH_API_URL')]))\n"
        )
        (self.package / "leak.py").write_text(
            "import os, sys\nsys.exit('token ' + os.environ['AIDASH_APP_TOKEN'])\n"
        )
        (self.package / "double.ts").write_text(
            "const n = await new Response(Deno.stdin.readable).json();\nconsole.log(JSON.stringify(n * 2));\n"
        )
        env = {**os.environ, "HTTP_PROXY": self.proxy, "AIDASH_APP_PKG_DIR": str(self.package)}

        def run(tool: str, value: object, **more: object) -> dict:
            request = {
                "tool": tool, "input": value, "token": "viewer-secret", "node": "able-oak-abcd1234", "seconds": 30, **more,
            }
            done = subprocess.run(
                [sys.executable, "-I", str(APP_POD_DIR / "call_tool.py")],
                input=json.dumps(request).encode(), env=env, capture_output=True, check=True, timeout=60,
            )
            return json.loads(done.stdout)

        self.assertEqual(run("ask", {"q": 1}), {"outcome": "succeeded", "output": [{"q": 1}, "able-oak-abcd1234"]})
        self.assertEqual(_Gateway.seen, [("http://api.aidash.internal/graphql", "Bearer viewer-secret")])
        self.assertEqual(run("double", 21), {"outcome": "succeeded", "output": 42})
        # A tool imports the packages it declares, and calls the App API where the
        # app's own server does.
        env["AIDASH_API_URL"] = "http://127.0.0.1:8000/"
        wheel = io.BytesIO()
        with zipfile.ZipFile(wheel, "w") as archive:
            archive.writestr("tiny.py", "NAME = 'tiny'\n")
        tiny = {
            "ecosystem": "pypi", "name": "tiny", "version": "1.0.0", "filename": "tiny-1.0.0-py3-none-any.whl",
            "size": len(wheel.getvalue()), "digest": hashlib.sha256(wheel.getvalue()).hexdigest(),
            "data": base64.b64encode(wheel.getvalue()).decode(),
        }
        self.assertEqual(run("where", {}, dependencies=[tiny])["output"], ["tiny", "http://127.0.0.1:8000/"])
        self.assertEqual(run("where", {}, dependencies=[{**tiny, "digest": "0" * 64}])["code"], "tool_failed")
        self.assertEqual(run("where", {})["code"], "tool_failed")
        leaked = run("leak", {})
        self.assertEqual(leaked["code"], "tool_failed")
        self.assertNotIn("viewer-secret", leaked["message"])
        self.assertEqual(run("missing", {})["code"], "tool_not_found")


if __name__ == "__main__":
    unittest.main()
