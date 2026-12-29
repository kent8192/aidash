"""Exercise Workspace Script requests over HTTP, including callers in the Runner."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import sys
import threading
import unittest
from unittest.mock import patch

RUNNER_DIR = Path(__file__).resolve().parent
sys.path[:0] = [str(RUNNER_DIR / "sdk" / "python"), str(RUNNER_DIR)]

import aidash  # noqa: E402
import script_exec  # noqa: E402

WS = "00000000-0000-0000-0000-000000000001"
BASE = f"/api/workspaces/{WS}"


class ScriptSdkTest(unittest.TestCase):
    def setUp(self) -> None:
        self.requests = []
        self.replies = []

        class Endpoint(BaseHTTPRequestHandler):
            def respond(handler):
                body = handler.rfile.read(int(handler.headers.get("Content-Length", 0)))
                self.requests.append((handler.command, handler.path, json.loads(body) if body else None))
                status, reply = self.replies.pop(0) if self.replies else (404, None)
                handler.send_response(status)
                if status == 302:
                    handler.send_header("Location", "/outside")
                handler.end_headers()
                handler.wfile.write(reply if isinstance(reply, bytes) else json.dumps(reply).encode())

            do_GET = do_POST = do_PATCH = respond

            def log_message(self, *args):
                pass

        server = HTTPServer(("127.0.0.1", 0), Endpoint)
        threading.Thread(target=server.serve_forever, args=(0.01,), daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        self.url = f"http://127.0.0.1:{server.server_port}"
        env = patch.dict(os.environ, {
            "AIDASH_API_URL": self.url, "AIDASH_WORKSPACE_ID": WS, "NO_PROXY": "127.0.0.1",
        })
        env.start()
        self.addCleanup(env.stop)
        self.client = aidash.WorkspaceClient()

    def test_standalone_script_reads_then_creates_conditionally(self) -> None:
        self.replies.extend([(200, [{"id": "job"}]), (201, {"id": "r", "version": 1})])
        result = script_exec.execute_script(
            language="python",
            source=(
                "import aidash\n"
                "def collect(data):\n"
                "    client = aidash.WorkspaceClient()\n"
                "    tasks = client.read_product('tasks')\n"
                "    aidash.log.info('read', count=len(tasks))\n"
                "    return client.create_record('jobs', tasks[0], idempotency_key=data['key'])\n"
                "aidash.run_script(collect)"
            ),
            stdin_text='{"key":"create-1","workspace_id":"foreign"}',
            effects=["aidash:tasks", "records:write"],
            workspace_id=WS,
            api_url=self.url,
        )
        self.assertEqual(result.exit_code, 0, result.error)
        self.assertEqual(result.output, {"id": "r", "version": 1})
        self.assertEqual(json.loads(result.stderr)["count"], 1)
        self.assertEqual(self.requests, [
            ("GET", BASE + "/tasks", None),
            ("POST", BASE + "/collections/jobs/records", {
                "expected_version": 0, "idempotency_key": "create-1", "data": {"id": "job"},
            }),
        ])

    def test_competing_writes_surface_conflict_and_retry_preserves_the_accepted_request(self) -> None:
        # Server responses are a transcript. The SDK contract is what crosses HTTP.
        accepted = {"id": "r", "version": 2}
        conflict = {"current_version": 2}
        self.replies.extend([(200, accepted), (409, conflict), (200, accepted)])

        def write(key):
            return self.client.update_record(
                "jobs", "r", {"assignee": key}, expected_version=1, idempotency_key=key,
            )

        with ThreadPoolExecutor(max_workers=2) as pool:
            writers = {key: pool.submit(write, key) for key in ("alice", "bob")}
        winner, loser = [req[2]["idempotency_key"] for req in self.requests]
        self.assertEqual(writers[winner].result(), accepted)
        with self.assertRaises(aidash.AidashError) as failed:
            writers[loser].result()
        self.assertEqual((failed.exception.status, failed.exception.details), (409, conflict))
        self.assertEqual(write(winner), accepted)
        self.assertEqual(self.requests, [
            ("PATCH", BASE + "/collections/jobs/records/r", {
                "expected_version": 1, "idempotency_key": key, "patch": {"assignee": key},
            })
            for key in (winner, loser, winner)
        ])

    def test_reads_and_pinned_invocation_stay_in_the_invocation_workspace(self) -> None:
        os.environ["AIDASH_WORKSPACE_ID"] = "different"
        self.replies.extend([(200, [])] * 3 + [(403, {"code": "denied"})])
        self.client.collections()
        self.client.records("sales team")
        self.client.scripts()
        with self.assertRaises(aidash.AidashError) as failed:
            self.client.invoke_script("import", None, version="1.2.0", idempotency_key="k")
        self.assertEqual(failed.exception.status, 403)
        self.assertEqual(self.requests, [
            ("GET", BASE + "/collections", None),
            ("GET", BASE + "/collections/sales%20team/records", None),
            ("GET", BASE + "/scripts", None),
            ("POST", BASE + "/scripts/import/invoke", {
                "input": None, "version": "1.2.0", "idempotency_key": "k",
            }),
        ])

    def test_streams_the_selected_artifact_version(self) -> None:
        self.replies.extend([(200, [{"id": "book", "version": 5}]), (200, b"\x00\xff")])
        artifact = self.client.artifacts("task")[0]
        with self.client.artifact_content(artifact["id"], artifact["version"]) as stream:
            self.assertEqual(stream.read(1), b"\x00")
            self.assertEqual(stream.read(), b"\xff")
        self.assertEqual(self.requests, [
            ("GET", BASE + "/tasks/task/artifacts", None),
            ("GET", BASE + "/artifacts/book/versions/5/content", None),
        ])

    def test_invalid_scope_and_unconditional_edits_never_reach_http(self) -> None:
        for version in (0, -1, True, 1.5, None):
            with self.assertRaises(ValueError):
                self.client.update_record("jobs", "r", {}, expected_version=version, idempotency_key="k")
        with self.assertRaises(ValueError):
            self.client.create_record("jobs", {}, idempotency_key="  ")
        with self.assertRaises(ValueError):
            self.client.read_product("../members")
        with self.assertRaises(ValueError):
            self.client.records("../outside")
        for workspace_id in ("", "..", "%2e%2e", "a/b"):
            os.environ["AIDASH_WORKSPACE_ID"] = workspace_id
            with self.assertRaises(ValueError):
                aidash.WorkspaceClient()
        self.assertEqual(self.requests, [])

    def test_redirect_cannot_switch_workspace(self) -> None:
        self.replies.append((302, {}))
        with self.assertRaises(aidash.AidashError) as failed:
            self.client.read_product("files")
        self.assertEqual(failed.exception.status, 302)
        self.assertEqual(self.requests, [("GET", BASE + "/files", None)])

    def test_cli_update_keeps_the_observed_version(self) -> None:
        self.replies.append((200, {"version": 4}))
        result = script_exec.execute_script(
            language="shell", workspace_id=WS, api_url=self.url, effects=["records:write"],
            source="aidash update-record jobs r --expected-version 3 --idempotency-key paid",
            stdin_text='{"paid":true}',
        )
        self.assertEqual(result.exit_code, 0, result.error)
        self.assertEqual(result.output, {"version": 4})
        self.assertEqual(self.requests, [
            ("PATCH", BASE + "/collections/jobs/records/r", {
                "expected_version": 3, "idempotency_key": "paid", "patch": {"paid": True},
            }),
        ])


if __name__ == "__main__":
    unittest.main()
