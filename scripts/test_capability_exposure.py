import importlib.util
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
import urllib.request
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

SPEC = importlib.util.spec_from_file_location(
    "evaluate_capability_exposure", Path(__file__).with_name("evaluate-capability-exposure.py")
)
exposure = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(exposure)


class EvaluationReadTests(unittest.TestCase):
    def test_answers_requests_on_later_pages_of_the_selected_run(self):
        with tempfile.TemporaryDirectory() as directory:
            fixture = Path(directory) / "fixture.toml"
            fixture.write_text('''version = 1
instructions = "Test"
max_steps = 19
[[tools]]
alias = "lookup"
description = "Lookup"
schema = '{}'
[[skills]]
id = "guide"
name = "Guide"
description = "Guide"
instructions = "Use the lookup tool."
[[cases]]
id = "one"
language = "en"
task = "Find it"
expected_tool = "lookup"
skills = ["guide"]
max_steps = 7
''')
            reads = 0
            answered = []
            registrations = []

            def call(path, body):
                nonlocal reads
                if path == "/api/session":
                    return 200, {"access": {"kind": "subject", "tenant": "acme"}}
                if path == "/api/tenants/acme/nodes":
                    return 200, [{"name": "default-12345678", "default": True}]
                if path == "/api/registry":
                    registrations.append(body)
                    # The current Entry and AgentBindings schemas deny unknown fields.
                    self.assertEqual(set(body), {"id", "version", "kind", "name", "description",
                                                 "capabilities", "tags", "languages", "schema", "config"})
                    if body["kind"] == "agent":
                        self.assertEqual(set(body["config"]),
                                         {"model", "instructions", "bindings", "remove_default"}
                                         | ({"exposure"} if body["id"].endswith("-deferred") else set()))
                    return 200, {}
                if path.endswith("/claim"):
                    return 200, {}
                if path == "/api/threads":
                    self.assertEqual(body["target_kind"], "node")
                    self.assertEqual(body["target"], {"id": "default-12345678", "version": "1"})
                    self.assertEqual(body["request"], "Find it")
                    return 200, {"id": "ws", "task": {"id": "task", "revision": 0}}
                if path == "/api/tasks/task/executions":
                    return 200, {"items": [{"id": "run"}], "next_cursor": None}
                if path == "/api/executions/run":
                    reads += 1
                    phase = "WAITING" if reads % 2 else "COMPLETED" if reads == 2 else "FAILED"
                    causes = {"last_transient_error": "provider"}
                    if phase == "FAILED":
                        causes["terminal_cause"] = {"kind": "could_not", "message": "completion-id"}
                    return 200, {"run": {"id": "run", "phase": phase, "causes": causes}}
                if path == "/api/human-requests?run=run":
                    return 200, {"items": [], "next_cursor": "hidden+/="}
                if path == "/api/human-requests?run=run&cursor=hidden%2B%2F%3D":
                    return 200, {"items": [{"id": "question", "kind": "QUESTION", "prompt": "Where?"}], "next_cursor": None}
                if path == "/api/human-requests/question/answer":
                    answered.append(body)
                    return 200, {}
                if path.startswith("/api/capabilities/approvals?"):
                    return 200, {"items": [], "next_cursor": None}
                if path == "/api/threads/ws":
                    return 200, {"events": []}
                raise AssertionError(path)

            report = exposure.evaluate(call, "node", {"id": "model", "version": "1"}, "test",
                                       fixture=fixture, interval=0)
            self.assertCountEqual([entry["kind"] for entry in registrations],
                                  ["tool", "skill", "agent", "agent"])
            self.assertEqual(len(answered), 2)
            self.assertEqual(answered[0], {"answer": exposure.NO_HUMAN})
            variants = report["cases"][0]["variants"]
            self.assertEqual(variants["default"]["phase"], "COMPLETED")
            self.assertIsNone(variants["default"]["error"])
            self.assertEqual(variants["deferred"]["error"], "could_not")


    def test_live_cli_fails_closed_before_any_http_and_writes_error_report(self):
        for token, approved in ((None, False), ("fake-not-a-secret", True)):
            with self.subTest(token_supplied=bool(token), approved=approved), tempfile.TemporaryDirectory() as directory:
                report = Path(directory) / "report.json"
                args = ["evaluate-capability-exposure.py", "--base-url", "https://unused.invalid",
                        "--model-id", "paid-model", "--model-version", "1.0.0",
                        "--server-revision", "fixture", "--output", str(report)]
                if approved:
                    args.append("--approve-external-calls")
                env = {} if token is None else {"AIDASH_EVALUATION_TOKEN": token}
                with mock.patch.object(sys, "argv", args), mock.patch.dict(os.environ, env, clear=True), \
                        mock.patch.object(urllib.request, "urlopen",
                                          side_effect=AssertionError("unexpected HTTP request")) as http, \
                        mock.patch.object(exposure, "evaluate",
                                          side_effect=AssertionError("unexpected evaluation")) as evaluate:
                    with self.assertRaisesRegex(RuntimeError, "hard spend ceiling"):
                        exposure.main()
                    http.assert_not_called()
                    evaluate.assert_not_called()
                self.assertIn("hard spend ceiling", json.loads(report.read_text())["error"])
                if token:
                    self.assertNotIn(token, report.read_text())
                self.assertEqual(report.stat().st_mode & 0o777, 0o600)


if __name__ == "__main__":
    unittest.main()
