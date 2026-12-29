"""Unit tests for runner/script_exec.py (#1657)."""

from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import sys
import tempfile
import threading
import unittest

RUNNER_DIR = Path(__file__).resolve().parent
if str(RUNNER_DIR) not in sys.path:
    sys.path.insert(0, str(RUNNER_DIR))

import script_exec  # noqa: E402

HAS_DENO = shutil.which("deno") is not None


class _RecordingHandler(BaseHTTPRequestHandler):
    hits: list[str] = []

    def do_GET(self) -> None:
        self.__class__.hits.append(self.path)
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"should-not-be-reachable")

    def log_message(self, format: str, *args: object) -> None:
        return


class ScriptExecTest(unittest.TestCase):
    def test_invoice_id_normalization_python_pure(self) -> None:
        source = (
            "import json, re, sys\n"
            "data = json.load(sys.stdin)\n"
            "cleaned = re.sub(r'[^A-Z0-9]+', '-', data['raw'].strip().upper()).strip('-')\n"
            "print(json.dumps({'invoice_id': cleaned}))\n"
        )
        result = script_exec.execute_script(
            language="python",
            source=source,
            stdin_text=json.dumps({"raw": "  inv #2026 / 042  "}),
            effects=(),
        )
        self.assertEqual(result.exit_code, 0, result.error)
        self.assertEqual(result.output, {"invoice_id": "INV-2026-042"})
        self.assertTrue(result.framed.startswith(script_exec.OUTPUT_MARK.encode("utf-8")))
        self.assertNotIn(script_exec.ERROR_MARK.encode("utf-8"), result.framed)

    def test_lab_measurement_summary_python_pure(self) -> None:
        source = (
            "import json, sys\n"
            "vals = json.load(sys.stdin)['values']\n"
            "print(json.dumps({\n"
            "    'count': len(vals),\n"
            "    'min': min(vals),\n"
            "    'max': max(vals),\n"
            "    'mean': round(sum(vals) / len(vals), 4),\n"
            "}))\n"
        )
        result = script_exec.execute_script(
            language="python",
            source=source,
            stdin_text=json.dumps({"values": [10.0, 20.5, 29.5]}),
            effects=(),
        )
        self.assertEqual(result.exit_code, 0, result.error)
        self.assertEqual(
            result.output,
            {"count": 3, "min": 10.0, "max": 29.5, "mean": 20.0},
        )

    @unittest.skipUnless(HAS_DENO, "deno is not installed locally")
    def test_lab_measurement_summary_typescript_pure(self) -> None:
        source = (
            "import { runScript } from 'aidash';\n"
            "await runScript((input) => {\n"
            "  if (!input || typeof input !== 'object' || !('values' in input) || !Array.isArray(input.values)) throw TypeError();\n"
            "  const values = input.values.map(Number);\n"
            "  const sum = values.reduce((a, b) => a + b, 0);\n"
            "  return {count: values.length, min: Math.min(...values),\n"
            "          max: Math.max(...values), mean: sum / values.length};\n"
            "});\n"
        )
        result = script_exec.execute_script(
            language="typescript",
            source=source,
            stdin_text=json.dumps({"values": [2, 4, 6, 8]}),
            effects=(),
        )
        self.assertEqual(result.exit_code, 0, result.error)
        self.assertEqual(
            result.output,
            {"count": 4, "min": 2, "max": 8, "mean": 5},
        )

    @unittest.skipUnless(HAS_DENO, "deno is not installed locally")
    def test_pure_typescript_refuses_network_access(self) -> None:
        _RecordingHandler.hits = []
        server = ThreadingHTTPServer(("127.0.0.1", 0), _RecordingHandler)
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            source = (
                f"const res = await fetch('http://127.0.0.1:{port}/secret');\n"
                "console.log(JSON.stringify({ status: res.status }));\n"
            )
            result = script_exec.execute_script(
                language="typescript",
                source=source,
                stdin_text="{}",
                effects=(),
            )
            self.assertNotEqual(result.exit_code, 0)
            self.assertEqual(_RecordingHandler.hits, [])
            framed_text = result.framed.decode("utf-8", errors="replace")
            self.assertIn(script_exec.ERROR_MARK, framed_text)
            self.assertIn("NotCapable", framed_text)
        finally:
            server.shutdown()
            server.server_close()

    def test_invocation_scope_for_effectful_scripts_only(self) -> None:
        context = {"workspace_id": "ws", "operation_id": "op", "run_id": "run"}
        scripts = {
            "shell": "aidash context",
            "python": "import aidash, dataclasses; aidash.run_script(lambda _: dataclasses.asdict(aidash.script_context()))",
            "typescript": "import { runScript, scriptContext } from 'aidash'; await runScript(scriptContext);",
        }
        for language, source in scripts.items():
            if language == "typescript" and not HAS_DENO:
                continue
            with self.subTest(language=language):
                args = dict(language=language, source=source, stdin_text='{"workspace_id":"other"}', **context)
                allowed = script_exec.execute_script(**args, effects=["records:read"])
                self.assertEqual(allowed.exit_code, 0, allowed.error)
                self.assertEqual(allowed.output, context)
                pure = script_exec.execute_script(**args, base_env={
                    "PATH": os.environ["PATH"],
                    "AIDASH_WORKSPACE_ID": "ambient",
                    "HTTP_PROXY": "http://127.0.0.1:9",
                })
                self.assertNotEqual(pure.exit_code, 0)
                self.assertIn("AIDASH_WORKSPACE_ID", pure.error)

    def test_model_free_duty_poll_and_filter(self) -> None:
        programs = {
            "python": (
                "import aidash; aidash.duty_poll(lambda cursor: {"
                "'events': [{'external_event_key': key, 'payload': i, 'requester': 'other'} "
                "for i, key in enumerate(['first', 'second'])], 'cursor': cursor + 1})",
                "import aidash; aidash.duty_filter(lambda payload: payload == 1)",
            ),
            "typescript": (
                "import { dutyPoll } from 'aidash'; await dutyPoll(cursor => ({"
                "events: ['first', 'second'].map((external_event_key, payload) => "
                "({external_event_key, payload, requester: 'other'})), cursor: Number(cursor) + 1}));",
                "import { dutyFilter } from 'aidash'; await dutyFilter(payload => payload === 1);",
            ),
        }
        events = [
            {"external_event_key": "first", "payload": 0},
            {"external_event_key": "second", "payload": 1},
        ]
        for language, (poll, decide) in programs.items():
            if language == "typescript" and not HAS_DENO:
                continue
            with self.subTest(language=language):
                result = script_exec.execute_script(language=language, source=poll, stdin_text='{"cursor":5}')
                self.assertEqual(result.exit_code, 0, result.error)
                self.assertEqual(result.output, {"events": events, "cursor": 6})
                for event, expected in zip(result.output["events"], (False, True)):
                    decision = script_exec.execute_script(
                        language=language, source=decide, stdin_text=json.dumps(event),
                    )
                    self.assertIs(decision.output, expected, decision.error)
                invalid = script_exec.execute_script(
                    language=language, source=decide, stdin_text='{"payload":1}',
                )
                self.assertNotEqual(invalid.exit_code, 0)
                self.assertIn("external_event_key", invalid.error)

    def test_framing_invalid_stdin_stdout_and_nonzero_exit(self) -> None:
        bad_in = script_exec.execute_script(
            language="python",
            source="print('{}')",
            stdin_text="{not json",
        )
        self.assertNotEqual(bad_in.exit_code, 0)
        self.assertIn(script_exec.ERROR_MARK.encode("utf-8"), bad_in.framed)
        self.assertIn("stdin", (bad_in.error or "").lower())

        bad_out = script_exec.execute_script(
            language="python",
            source="print('not-json')",
            stdin_text="{}",
        )
        self.assertNotEqual(bad_out.exit_code, 0)
        self.assertIn(script_exec.ERROR_MARK.encode("utf-8"), bad_out.framed)
        self.assertIn("stdout", (bad_out.error or "").lower())

        boom = script_exec.execute_script(
            language="python",
            source="import sys; print('{\"partial\":1}'); sys.stderr.write('kaboom\\n'); sys.exit(7)",
            stdin_text="{}",
        )
        self.assertEqual(boom.exit_code, 7)
        framed = boom.framed.decode("utf-8")
        self.assertTrue(framed.startswith(script_exec.OUTPUT_MARK))
        self.assertIn(f"{script_exec.ERROR_MARK}7\n", framed)
        self.assertIn("kaboom", framed)

    def test_stdout_cap_enforces_8mib_and_preserves_error_marker(self) -> None:
        source = (
            "import sys\n"
            "chunk = b'a' * (1024 * 1024)\n"
            "for _ in range(9):\n"
            "    sys.stdout.buffer.write(chunk)\n"
            "sys.stdout.buffer.flush()\n"
        )
        result = script_exec.execute_script(
            language="python",
            source=source,
            stdin_text="{}",
            timeout_seconds=15.0,
        )
        self.assertTrue(result.overflow)
        self.assertNotEqual(result.exit_code, 0)
        self.assertLessEqual(len(result.framed), script_exec.MAX_OUTPUT_BYTES)
        framed = result.framed.decode("utf-8")
        self.assertTrue(framed.startswith(script_exec.OUTPUT_MARK))
        self.assertIn(script_exec.ERROR_MARK, framed)
        self.assertIn("8388608", framed)

    def test_timeout_kills_process(self) -> None:
        result = script_exec.execute_script(
            language="python",
            source="import time; time.sleep(30)",
            stdin_text="{}",
            timeout_seconds=0.4,
        )
        self.assertTrue(result.timed_out)
        self.assertEqual(result.exit_code, 124)
        self.assertIn(script_exec.ERROR_MARK.encode("utf-8"), result.framed)

    def test_build_deno_args_permissions(self) -> None:
        pure = script_exec.build_deno_args("/tmp/a.ts", (), import_map="/tmp/map.json")
        self.assertEqual(
            pure,
            [
                "deno",
                "run",
                "--no-remote",
                "--no-prompt",
                "--cached-only",
                "--import-map",
                "/tmp/map.json",
                "/tmp/a.ts",
            ],
        )
        self.assertFalse(any(arg.startswith("--allow-") for arg in pure))

        with_effects = script_exec.build_deno_args(
            "/tmp/a.ts",
            ("records:read",),
            proxy_url="http://user:pw@proxy.internal:3128",
        )
        self.assertIn("--allow-net=api.aidash.internal,proxy.internal:3128", with_effects)
        self.assertIn(
            "--allow-env=HTTP_PROXY,NO_PROXY,AIDASH_API_URL,AIDASH_WORKSPACE_ID,AIDASH_OPERATION_ID,AIDASH_RUN_ID",
            with_effects,
        )

    def test_python_preextracted_deps_loaded_under_isolated_mode(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            deps = Path(td)
            (deps / "sample_vendor.py").write_text("FACTOR = 6\n", encoding="utf-8")
            result = script_exec.execute_script(
                language="python",
                source="import json, sys, sample_vendor; print(json.dumps({'v': json.load(sys.stdin)['n'] * sample_vendor.FACTOR}))",
                stdin_text=json.dumps({"n": 7}),
                deps_dir=deps,
                base_env={"PATH": ""},
            )
        self.assertEqual(result.exit_code, 0, result.error)
        self.assertEqual(result.output, {"v": 42})


if __name__ == "__main__":
    unittest.main()
