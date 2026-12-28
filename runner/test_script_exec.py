"""Unit tests for runner/script_exec.py (#1657)."""

from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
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
            "import { help } from 'aidash';\n"
            "const input = JSON.parse(await new Response(Deno.stdin.readable).text());\n"
            "const values: number[] = input.values;\n"
            "const sum = values.reduce((a, b) => a + b, 0);\n"
            "const hasHelp = help('effects').includes('pure');\n"
            "console.log(JSON.stringify({\n"
            "  count: values.length,\n"
            "  min: Math.min(...values),\n"
            "  max: Math.max(...values),\n"
            "  mean: sum / values.length,\n"
            "  hasHelp,\n"
            "}));\n"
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
            {"count": 4, "min": 2, "max": 8, "mean": 5, "hasHelp": True},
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

    def test_bundled_app_rejects_shell(self) -> None:
        result = script_exec.execute_script(
            language="shell",
            source='echo \'{"ok":true}\'',
            stdin_text="{}",
            bundled_app=True,
        )
        self.assertNotEqual(result.exit_code, 0)
        self.assertIn("shell", (result.error or "").lower())
        self.assertIn(script_exec.ERROR_MARK.encode("utf-8"), result.framed)

    def test_tenant_shell_runs_with_aidash_cli(self) -> None:
        source = (
            "aidash help effects >/dev/null\n"
            'r1=$(aidash model generate --model m1 --input "first" --schema \'{"type":"object","required":["code"],"properties":{"code":{"type":"string"}}}\')\n'
            'r2=$(aidash model generate --model m1 --input "second" --schema \'{"type":"object","required":["code"],"properties":{"code":{"type":"string"}}}\')\n'
            'printf \'{"first":%s,"second":%s}\\n\' "$r1" "$r2"\n'
        )
        result = script_exec.execute_script(
            language="shell",
            source=source,
            stdin_text="{}",
            effects=("model:m1",),
            bundled_app=False,
            api_url="http://127.0.0.1:1/",
            mock_models=[{"code": "INV-1"}, {"code": "INV-2"}],
        )
        self.assertEqual(result.exit_code, 0, result.error)
        self.assertEqual(
            result.output,
            {"first": {"code": "INV-1"}, "second": {"code": "INV-2"}},
        )

    def test_python_mock_model_zero_network_and_failures(self) -> None:
        source = (
            "import json, sys, aidash\n"
            "req = json.load(sys.stdin)\n"
            "out = aidash.model.generate(req['model'], req['prompt'], schema=req['schema'])\n"
            "print(json.dumps(out))\n"
        )
        schema = {
            "type": "object",
            "required": ["label"],
            "properties": {"label": {"type": "string"}},
            "additionalProperties": False,
        }
        ok = script_exec.execute_script(
            language="python",
            source=source,
            stdin_text=json.dumps({"model": "test-m", "prompt": "hi", "schema": schema}),
            effects=("model:test-m",),
            api_url="http://127.0.0.1:1/",
            mock_models=[{"label": "approved"}],
        )
        self.assertEqual(ok.exit_code, 0, ok.error)
        self.assertEqual(ok.output, {"label": "approved"})

        mismatch = script_exec.execute_script(
            language="python",
            source=source,
            stdin_text=json.dumps({"model": "test-m", "prompt": "hi", "schema": schema}),
            effects=("model:test-m",),
            api_url="http://127.0.0.1:1/",
            mock_models=[{"label": 123}],
        )
        self.assertNotEqual(mismatch.exit_code, 0)
        self.assertIn("SCHEMA", mismatch.framed.decode("utf-8", errors="replace").upper() + (mismatch.error or "").upper())

        exhausted = script_exec.execute_script(
            language="python",
            source=source,
            stdin_text=json.dumps({"model": "test-m", "prompt": "hi", "schema": schema}),
            effects=("model:test-m",),
            api_url="http://127.0.0.1:1/",
            mock_models=[],
        )
        self.assertNotEqual(exhausted.exit_code, 0)
        self.assertIn("exhausted", (exhausted.error or "").lower())

    @unittest.skipUnless(HAS_DENO, "deno is not installed locally")
    def test_typescript_mock_model_zero_network(self) -> None:
        source = (
            "import { model } from 'aidash';\n"
            "const schema = { type: 'object', required: ['invoice_id'], properties: { invoice_id: { type: 'string' } } };\n"
            "const out = await model.generate('test-m', 'normalize inv 9', schema);\n"
            "console.log(JSON.stringify(out));\n"
        )
        result = script_exec.execute_script(
            language="typescript",
            source=source,
            stdin_text="{}",
            effects=("model:test-m",),
            api_url="http://127.0.0.1:1/",
            mock_models=[{"model": "test-m", "output": {"invoice_id": "INV-9"}}],
        )
        self.assertEqual(result.exit_code, 0, result.error)
        self.assertEqual(result.output, {"invoice_id": "INV-9"})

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
            "--allow-env=HTTP_PROXY,NO_PROXY,AIDASH_API_URL,AIDASH_APP_TOKEN,AIDASH_NODE,AIDASH_SDK_MOCK_MODELS",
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
