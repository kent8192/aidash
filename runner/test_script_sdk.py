"""Unit tests for the Python, TypeScript/Deno, and shell `aidash` Script SDK (#1657)."""

from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
from typing import Any
import unittest
from unittest.mock import patch
from urllib.parse import parse_qs, urlparse

RUNNER_DIR = Path(__file__).resolve().parent
SDK_PYTHON_DIR = RUNNER_DIR / "sdk" / "python"
SDK_BIN = RUNNER_DIR / "sdk" / "bin" / "aidash"
SDK_TS_MOD = RUNNER_DIR / "sdk" / "ts" / "aidash" / "mod.ts"
SDK_TS_MAP = RUNNER_DIR / "sdk" / "ts" / "import_map.json"

if str(SDK_PYTHON_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_PYTHON_DIR))

import aidash  # noqa: E402
from aidash.model import validate_json_schema  # noqa: E402

HAS_DENO = shutil.which("deno") is not None


class _MockAppApiServer:
    def __init__(self) -> None:
        self.requests: list[dict[str, Any]] = []
        self.content_bytes = b"drive-stream-payload-" * 1024
        self.graphql_error: dict[str, Any] | None = None
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length).decode("utf-8")
                body = json.loads(raw)
                outer.requests.append(
                    {
                        "method": "POST",
                        "path": self.path,
                        "auth": self.headers.get("Authorization"),
                        "idempotency_key": self.headers.get("Idempotency-Key"),
                        "body": body,
                    }
                )
                if self.path != "/api/app":
                    self.send_response(404)
                    self.end_headers()
                    return
                if outer.graphql_error is not None:
                    resp = {"data": None, "errors": [outer.graphql_error]}
                else:
                    resp = {"data": outer._dispatch(body["query"], body.get("variables") or {})}
                encoded = json.dumps(resp).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(encoded)))
                self.end_headers()
                self.wfile.write(encoded)

            def do_GET(self) -> None:
                parsed = urlparse(self.path)
                outer.requests.append(
                    {
                        "method": "GET",
                        "path": parsed.path,
                        "query": parse_qs(parsed.query),
                        "auth": self.headers.get("Authorization"),
                    }
                )
                if parsed.path != "/api/app/drive/content":
                    self.send_response(404)
                    self.end_headers()
                    return
                self.send_response(200)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Length", str(len(outer.content_bytes)))
                self.end_headers()
                self.wfile.write(outer.content_bytes)

            def log_message(self, format: str, *args: object) -> None:
                return

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}/"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    def _dispatch(self, query: str, variables: dict[str, Any]) -> dict[str, Any]:
        rec = {
            "id": "rec-1",
            "collectionId": "col-1",
            "version": 1,
            "data": {"invoice_id": "INV-1"},
            "createdBy": "alice",
            "createdAt": "2026-12-19T00:00:00Z",
            "updatedBy": "alice",
            "updatedAt": "2026-12-19T00:00:00Z",
            "deletedAt": None,
            "deletedBy": None,
            "purgeAfter": None,
        }
        if "query Me" in query:
            return {"me": {"tenant": "acme", "subject": "alice"}}
        if "mutation Notify" in query:
            return {"notify": {"id": "n-1", "createdAt": "2026-12-19T00:00:00Z"}}
        if "query Records(" in query:
            return {"records": {"records": [rec], "total": 1, "limit": 50, "offset": 0, "references": {}}}
        if "query Record(" in query:
            return {"record": rec}
        if "query RecordVersions(" in query:
            return {
                "recordVersions": [
                    {
                        "id": "ver-1",
                        "recordId": "rec-1",
                        "collectionId": "col-1",
                        "version": 1,
                        "changeKind": "INSERTED",
                        "data": rec["data"],
                        "changedFields": ["invoice_id"],
                        "provenance": {
                            "changedBy": "alice",
                            "changedAt": "2026-12-19T00:00:00Z",
                            "runId": None,
                            "appVersionId": None,
                            "scriptToolVersion": "normalize-invoice@1.0.0",
                            "causeEventId": None,
                        },
                        "evidence": [],
                    }
                ]
            }
        if "query AggregateRecords(" in query:
            return {"aggregateRecords": [{"groups": {}, "totalCount": 3, "values": {"sum_amt": 42}, "skipped": {}}]}
        if "mutation InsertRecord(" in query:
            return {"insertRecord": {"record": rec, "version": 1, "changedFields": ["invoice_id"]}}
        if "mutation UpdateRecord(" in query:
            return {"updateRecord": {"record": {**rec, "version": 2}, "version": 2, "changedFields": ["status"]}}
        if "mutation DeleteRecord(" in query:
            return {"deleteRecord": {"record": {**rec, "version": 3, "deletedAt": "2026-12-19T01:00:00Z"}, "version": 3, "changedFields": []}}
        if "mutation RestoreRecord(" in query:
            return {"restoreRecord": {"record": {**rec, "version": 4}, "version": 4, "changedFields": []}}
        if "mutation BatchWriteRecords(" in query:
            return {"batchWriteRecords": [{"changeKind": "INSERTED", "record": rec}]}
        for kind in ("tasks", "runs", "drive", "people", "duties", "decisions", "spend"):
            if f" {kind}(" in query or f" {kind} " in query:
                return {kind: {"items": [{"id": f"{kind}-1"}], "total": 1, "limit": 10, "offset": 0}}
        if " settings(" in query or " settings " in query:
            return {"settings": {"data": {"locale": "ja-JP"}}}
        if "mutation SendEvent(" in query:
            return {"sendEvent": {"id": "ev-1", "topic": variables["topic"], "status": "queued"}}
        if "mutation SendEventLater(" in query:
            return {"sendEventLater": {"id": "ev-2", "topic": variables["topic"], "status": "scheduled", "runAt": variables.get("runAt")}}
        if "mutation CancelEvent(" in query:
            return {"cancelEvent": {"id": variables["id"], "cancelled": True}}
        if "mutation CallTool(" in query:
            return {"callTool": {"output": {"invoice_id": "INV-42"}, "version": "1.2.0", "invocationId": "inv-1"}}
        if "mutation GenerateModel(" in query:
            return {"generateModel": {"output": {"ok": True}, "model": variables["model"], "callId": "mc-1"}}
        if "mutation RunAgent(" in query:
            return {"runAgent": {"runId": "run-1", "output": {"answer": "done"}, "status": "completed"}}
        if "mutation StartAgent(" in query:
            return {"startAgent": {"runId": "run-2", "key": variables["key"], "status": "running"}}
        raise AssertionError(f"unexpected GraphQL query: {query}")

    def start(self) -> None:
        self.thread.start()

    def stop(self) -> None:
        self.server.shutdown()
        self.server.server_close()


class ScriptSdkTest(unittest.TestCase):
    def setUp(self) -> None:
        self.api = _MockAppApiServer()
        self.api.start()

    def tearDown(self) -> None:
        self.api.stop()

    def _env(self, **extra: str) -> dict[str, str]:
        env = {
            "AIDASH_API_URL": self.api.url,
            "AIDASH_APP_TOKEN": "tok-test-123",
            "AIDASH_NODE": "node-alpha",
        }
        env.update(extra)
        return env

    def test_help_topics_and_unknown_topic(self) -> None:
        expected = ("data", "records", "events", "tools", "model", "agent", "notify", "me", "log", "effects", "examples")
        self.assertIn("aidash", aidash.help())
        for topic in expected:
            text = aidash.help(topic)
            self.assertTrue(text.strip(), f"empty help topic {topic}")
        with self.assertRaises(KeyError):
            aidash.help("nonexistent")

        proc = subprocess.run([str(SDK_BIN), "help", "effects"], capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("records:read", proc.stdout)
        self.assertIn("model:<name>", proc.stdout)
        bad = subprocess.run([str(SDK_BIN), "help", "nope"], capture_output=True, text=True)
        self.assertNotEqual(bad.returncode, 0)

    def test_python_sdk_graphql_and_drive_content(self) -> None:
        with patch.dict(os.environ, self._env(), clear=False):
            os.environ.pop("AIDASH_SDK_MOCK_MODELS", None)
            self.assertEqual(aidash.me(), {"tenant": "acme", "subject": "alice"})
            self.assertEqual(
                aidash.notify("Ready", "Report complete", link="/apps/reports"),
                {"id": "n-1", "createdAt": "2026-12-19T00:00:00Z"},
            )
            self.assertNotIn("recipient", self.api.requests[-1]["body"]["variables"])

            # All 9 records operations
            page = aidash.data.records.query("invoices", limit=50, offset=0, filter={"op": "eq", "field": "status", "value": "open"})
            self.assertEqual(page["total"], 1)
            self.assertEqual(aidash.data.records.get("invoices", "rec-1")["id"], "rec-1")
            self.assertEqual(aidash.data.records.versions("invoices", "rec-1")[0]["version"], 1)
            self.assertEqual(
                aidash.data.records.aggregate("invoices", [{"name": "sum_amt", "op": "SUM", "field": "amount", "valueType": "NUMBER"}])[0]["totalCount"],
                3,
            )
            self.assertEqual(
                aidash.data.records.insert("invoices", {"invoice_id": "INV-1"}, idempotency_key="idem-ins")["version"],
                1,
            )
            self.assertEqual(self.api.requests[-1]["idempotency_key"], "idem-ins")
            self.assertEqual(
                aidash.data.records.update("invoices", "rec-1", 1, {"status": "paid"}, idempotency_key="idem-upd")["version"],
                2,
            )
            self.assertEqual(aidash.data.records.delete("invoices", "rec-1", 2)["version"], 3)
            self.assertEqual(aidash.data.records.restore("invoices", "rec-1")["version"], 4)
            self.assertEqual(
                aidash.data.records.batch("invoices", [{"op": "insert", "data": {"invoice_id": "INV-1"}}])[0]["changeKind"],
                "INSERTED",
            )

            # All 8 read-only Aidash data kinds + drive_content streaming
            for kind in ("tasks", "runs", "drive", "people", "duties", "decisions", "spend"):
                res = getattr(aidash.data, kind)(limit=10)
                self.assertEqual(res["total"], 1)
            self.assertEqual(aidash.data.settings()["data"]["locale"], "ja-JP")

            raw = aidash.data.drive_content("ver-99")
            self.assertEqual(raw, self.api.content_bytes)
            with tempfile.TemporaryDirectory() as td:
                dest = Path(td) / "file.bin"
                meta = aidash.data.drive_content("ver-99", dest=dest)
                self.assertEqual(meta["bytes"], len(self.api.content_bytes))
                self.assertEqual(dest.read_bytes(), self.api.content_bytes)

            # Events, tools, live model, agent
            self.assertEqual(aidash.events.send("invoice.ready", {"id": "1"}, key="k1")["status"], "queued")
            self.assertEqual(aidash.events.send_later("invoice.check", {"id": "1"}, delay_seconds=60)["status"], "scheduled")
            self.assertTrue(aidash.events.cancel("ev-2")["cancelled"])
            with self.assertRaises(aidash.AidashError):
                aidash.events.send_later("x", {}, delay_seconds=1, run_at="2026-12-20T00:00:00Z")

            self.assertEqual(aidash.tools.call("normalize-invoice@1.2.0", {"raw": "inv 42"}, idempotency_key="idem-t"), {"invoice_id": "INV-42"})
            self.assertEqual(aidash.model.generate("claude-sonnet", "ping", schema={"type": "object", "required": ["ok"]}), {"ok": True})
            self.assertEqual(aidash.agent.run("reviewer@1.0.0", input={"x": 1}, schema={"type": "object", "required": ["answer"]})["status"], "completed")
            self.assertEqual(
                aidash.agent.run(policy="auto-draft", draft={"instructions": "check", "model": "m", "tools": []}, input={"x": 1})["runId"],
                "run-1",
            )
            self.assertEqual(aidash.agent.start("reviewer@1.0.0", key="job-1", input={"x": 1})["key"], "job-1")
            with self.assertRaises(aidash.AidashError):
                aidash.agent.run("reviewer@1.0.0", policy="auto-draft", draft={})

            # Verify Bearer header sent on requests
            self.assertTrue(all(req["auth"] == "Bearer tok-test-123" for req in self.api.requests))

            # GraphQL error propagation
            self.api.graphql_error = {"message": "undeclared effect aidash:spend", "extensions": {"code": "FORBIDDEN"}}
            with self.assertRaises(aidash.GraphQLError) as ctx:
                aidash.data.spend()
            self.assertEqual(ctx.exception.code, "FORBIDDEN")

    def test_mock_models_and_json_schema_validation(self) -> None:
        mock_cfg = json.dumps({
            "m-a": [{"model": "m-a", "output": {"count": 2}}, {"output": None}],
            "m-b": [{"error": "simulated failure"}],
        })
        with patch.dict(os.environ, {"AIDASH_API_URL": "http://127.0.0.1:1/", "AIDASH_SDK_MOCK_MODELS": mock_cfg}, clear=False):
            os.environ.pop("AIDASH_SDK_MOCK_STATE_FILE", None)
            self.assertEqual(
                aidash.model.generate("m-a", "first", schema={"type": "object", "required": ["count"], "properties": {"count": {"type": "integer"}}}),
                {"count": 2},
            )
            self.assertIsNone(aidash.model.generate("m-a", "second", schema={"type": "null"}))
            with self.assertRaises(aidash.AidashError) as exhausted:
                aidash.model.generate("m-a", "third")
            self.assertEqual(exhausted.exception.code, "MOCK_QUEUE_EXHAUSTED")
            with self.assertRaises(aidash.AidashError) as err_env:
                aidash.model.generate("m-b", "boom")
            self.assertEqual(err_env.exception.code, "MOCK_MODEL_ERROR")

        # Schema edge cases: bool != int, enum strictness, $ref, uniqueItems, oneOf, additionalProperties
        with self.assertRaises(aidash.SchemaValidationError):
            validate_json_schema(True, {"type": "integer"})
        with self.assertRaises(aidash.SchemaValidationError):
            validate_json_schema(True, {"const": 1})
        with self.assertRaises(aidash.SchemaValidationError):
            validate_json_schema({"a": 1, "b": 2}, {"type": "object", "properties": {"a": {"type": "integer"}}, "additionalProperties": False})
        with self.assertRaises(aidash.SchemaValidationError):
            validate_json_schema([1, 1], {"type": "array", "uniqueItems": True})
        validate_json_schema([1, True], {"type": "array", "uniqueItems": True})
        validate_json_schema(
            {"id": "INV-1"},
            {"$defs": {"inv": {"type": "string", "pattern": "^INV-[0-9]+$"}}, "type": "object", "properties": {"id": {"$ref": "#/$defs/inv"}}},
        )
        with self.assertRaises(aidash.SchemaValidationError):
            validate_json_schema(6, {"oneOf": [{"multipleOf": 2}, {"multipleOf": 3}]})

    def test_log_writes_json_to_stderr_only(self) -> None:
        out_buf = io.StringIO()
        err_buf = io.StringIO()
        with patch.object(sys, "stdout", out_buf), patch.object(sys, "stderr", err_buf):
            aidash.log.info("processed batch", count=3)
        self.assertEqual(out_buf.getvalue(), "")
        entry = json.loads(err_buf.getvalue().strip())
        self.assertEqual(entry["level"], "info")
        self.assertEqual(entry["message"], "processed batch")
        self.assertEqual(entry["count"], 3)

    def test_cli_end_to_end_against_loopback_api(self) -> None:
        base_env = {**os.environ, **self._env()}
        base_env.pop("AIDASH_SDK_MOCK_MODELS", None)
        r_me = subprocess.run([str(SDK_BIN), "me"], env=base_env, capture_output=True, text=True)
        self.assertEqual(r_me.returncode, 0, r_me.stderr)
        self.assertEqual(json.loads(r_me.stdout), {"tenant": "acme", "subject": "alice"})

        r_notify = subprocess.run(
            [str(SDK_BIN), "notify", "--title", "Done", "--body", "Summary ready", "--link", "/apps/reports"],
            env=base_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_notify.returncode, 0, r_notify.stderr)
        self.assertEqual(json.loads(r_notify.stdout)["id"], "n-1")

        r_rec = subprocess.run(
            [str(SDK_BIN), "data", "records", "query", "--collection", "invoices", "--limit", "5"],
            env=base_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_rec.returncode, 0, r_rec.stderr)
        self.assertEqual(json.loads(r_rec.stdout)["total"], 1)

        with tempfile.TemporaryDirectory() as td:
            out_file = Path(td) / "blob.bin"
            r_dc = subprocess.run(
                [str(SDK_BIN), "data", "drive-content", "--version-id", "v-1", "--out", str(out_file)],
                env=base_env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(r_dc.returncode, 0, r_dc.stderr)
            self.assertEqual(out_file.read_bytes(), self.api.content_bytes)

        r_log = subprocess.run(
            [str(SDK_BIN), "log", "warn", "low confidence", "--data", '{"score":0.4}'],
            env=base_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_log.returncode, 0)
        self.assertEqual(r_log.stdout, "")
        self.assertEqual(json.loads(r_log.stderr)["score"], 0.4)

    @unittest.skipUnless(HAS_DENO, "deno is not installed locally")
    def test_typescript_sdk_check_and_loopback(self) -> None:
        chk = subprocess.run(
            ["deno", "check", str(SDK_TS_MOD)],
            capture_output=True,
            text=True,
        )
        self.assertEqual(chk.returncode, 0, chk.stderr)

        script = (
            "import * as aidash from 'aidash';\n"
            "const me = await aidash.me();\n"
            "const notice = await aidash.notify('Hi', 'Done', '/app');\n"
            "const page = await aidash.data.records.query('invoices', { limit: 10 });\n"
            "const tasks = await aidash.data.tasks({ limit: 5 });\n"
            "const settings = await aidash.data.settings();\n"
            "const bytes = await aidash.data.driveContent('v-1');\n"
            "const ev = await aidash.events.send('topic.a', { ok: true });\n"
            "const toolOut = await aidash.tools.call('norm@1.0.0', { raw: 'a' });\n"
            "const ag = await aidash.agent.run({ agent: 'rev@1.0.0', input: {} });\n"
            "const out = { me, notice, total: page.total, tasks: (tasks as { total: number }).total, settings, bytesLen: bytes.length, ev, toolOut, agStatus: ag.status };\n"
            "console.log(JSON.stringify(out));\n"
        )
        with tempfile.TemporaryDirectory() as td:
            ts_file = Path(td) / "sdk_test.ts"
            ts_file.write_text(script, encoding="utf-8")
            env = {**os.environ, **self._env()}
            env.pop("AIDASH_SDK_MOCK_MODELS", None)
            run = subprocess.run(
                [
                    "deno",
                    "run",
                    "--no-remote",
                    "--no-prompt",
                    "--cached-only",
                    "--allow-net=127.0.0.1",
                    "--allow-env=AIDASH_API_URL,AIDASH_APP_TOKEN,AIDASH_NODE,AIDASH_SDK_MOCK_MODELS",
                    "--import-map",
                    str(SDK_TS_MAP),
                    str(ts_file),
                ],
                env=env,
                capture_output=True,
                text=True,
            )
        self.assertEqual(run.returncode, 0, run.stderr)
        payload = json.loads(run.stdout)
        self.assertEqual(payload["me"], {"tenant": "acme", "subject": "alice"})
        self.assertEqual(payload["total"], 1)
        self.assertEqual(payload["tasks"], 1)
        self.assertEqual(payload["bytesLen"], len(self.api.content_bytes))
        self.assertEqual(payload["toolOut"], {"invoice_id": "INV-42"})
        self.assertEqual(payload["agStatus"], "completed")


if __name__ == "__main__":
    unittest.main()
