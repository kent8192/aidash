import importlib.util
from pathlib import Path
import sys
import tempfile
import unittest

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
[[tools]]
alias = "lookup"
description = "Lookup"
schema = '{}'
[[cases]]
id = "one"
language = "en"
task = "Find it"
expected_tool = "lookup"
''')
            reads = 0
            answered = []

            def call(path, body):
                nonlocal reads
                if path == "/api/session":
                    return 200, {"access": {"kind": "subject", "tenant": "acme"}}
                if path == "/api/tenants/acme/nodes":
                    return 200, [{"name": "default-12345678", "default": True}]
                if path == "/api/registry" or path.endswith("/claim"):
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
            self.assertEqual(len(answered), 2)
            self.assertEqual(answered[0], {"answer": exposure.NO_HUMAN})
            variants = report["cases"][0]["variants"]
            self.assertEqual(variants["default"]["phase"], "COMPLETED")
            self.assertIsNone(variants["default"]["error"])
            self.assertEqual(variants["deferred"]["error"], "could_not")


if __name__ == "__main__":
    unittest.main()
