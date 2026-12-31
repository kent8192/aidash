"""Bruno contracts are complete, exact and quote nothing from an answer. Needs Node, but no server."""

import copy
import importlib.util
import json
import pathlib
import re
import subprocess
import sys
import unittest
import unittest.mock

SCRIPTS = pathlib.Path(__file__).resolve().parent
# `python3 -m unittest scripts/test_bruno_contracts.py` does not look here by itself.
sys.path.insert(0, str(SCRIPTS))

import bruno_contracts as contracts  # noqa: E402

SPEC = importlib.util.spec_from_file_location("bruno_api", SCRIPTS / "test-bruno-api.py")
API = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(API)

ERROR = {"content": {"application/json": {"schema": {"$ref": "#/components/schemas/Error"}}}}


def document():
    """An API with exactly the operations of the steps, where each documents every status that the steps ask for."""
    paths = {}
    wanted = {step.operation: set() for step in (*contracts.STEPS, *contracts.FAREWELL) if step.operation}
    wanted.update({name: {200} for name in contracts.STREAMS})
    for step in (*contracts.STEPS, *contracts.FAREWELL):
        if step.operation:
            wanted[step.operation] |= {step.status, step.malformed}
    for name, statuses in wanted.items():
        method, path = name.split(" ")
        paths.setdefault(path, {})[method.lower()] = {"responses": {
            str(status): copy.deepcopy(ERROR) if status >= 400 else {} for status in statuses | {401, 403, 404}}}
    return {"paths": paths, "components": {"schemas": {"Error": {
        "type": "object", "required": ["error"], "properties": {"error": {"type": "string"}}}}}}


class ScenarioTests(unittest.TestCase):
    def test_every_operation_needs_a_step_and_every_step_an_operation(self):
        extra = document()
        extra["paths"]["/api/new"] = {"get": {"responses": {"200": {}}}}
        with self.assertRaisesRegex(ValueError, "without a journey step: .*GET /api/new"):
            contracts.scenarios(extra)
        missing = document()
        del missing["paths"]["/health"]
        with self.assertRaisesRegex(ValueError, "no such operations: .*GET /health"):
            contracts.scenarios(missing)

    def test_an_operation_that_no_step_completes_says_who_checks_it(self):
        self.assertTrue(any(step.why for step in contracts.STEPS))
        steps = [contracts.dataclasses.replace(step, why="") for step in contracts.STEPS]
        with unittest.mock.patch.object(contracts, "STEPS", steps), \
                self.assertRaisesRegex(ValueError, "no step completes, and no step says who checks them"):
            contracts.scenarios(document())
        for step in contracts.STEPS:
            if step.why:
                tests = SCRIPTS.parent / "server/src" / step.why.split(" ")[0]
                self.assertIn("async fn ", tests.read_text(), f"{step.operation}: {step.why}")

    def test_a_status_that_the_definition_does_not_document_is_refused(self):
        undocumented = document()
        del undocumented["paths"]["/api/tenants"]["get"]["responses"]["200"]
        step = contracts.Step("GET /api/tenants", "The owner lists their Tenants")
        with self.assertRaisesRegex(ValueError, "GET /api/tenants does not document 200"):
            contracts.request(1, step, undocumented, undocumented["paths"]["/api/tenants"]["get"])

    def test_each_operation_turns_away_whoever_may_not_use_it(self):
        refused = {}
        for step, _ in contracts.scenarios(document()):
            refused.setdefault(step.operation, set()).add((step.who, step.status))
        write = refused["POST " + contracts.TENANT + "/connections"]
        self.assertLessEqual({("nobody", 401), ("forged", 401), ("browser without CSRF token", 401),
                              ("browser on another origin", 401), ("stranger", 403), ("owner", 400)}, write)
        read = refused["GET " + contracts.WS]
        self.assertLessEqual({("nobody", 401), ("forged", 401), ("stranger", 404)}, read)
        for name, seen in refused.items():
            if name and name.split(" ")[1].startswith((contracts.TENANT, contracts.WS)) and not name.startswith("OPTIONS"):
                self.assertIn("nobody", {who for who, _ in seen}, name)
                if "webhook" not in name:
                    self.assertIn("stranger", {who for who, _ in seen}, name)

    def test_each_request_has_a_name_of_its_own(self):
        requests = contracts.scenarios(document())
        files = [contracts.request(number, *pair[:1], document(), pair[1])[0] for number, pair in enumerate(requests[:40], 1)]
        names = [re.search(r"^  name: (.+)$", text, re.M)[1] for text in files]
        self.assertEqual(len(set(names)), len(names))


class ValidatorTests(unittest.TestCase):
    """The JavaScript that holds an answer to its schema, run by Node."""

    def wrong(self, value, schema, definitions=None):
        script = contracts.VALIDATOR % json.dumps({"schema": schema, "definitions": definitions or {}})
        program = ("const body = " + json.dumps(value) + "; const expect = found => ({to: {eql() { console.log(JSON.stringify(found)); }}});\n"
                   + script)
        return json.loads(subprocess.run(["node", "-e", program], stdout=subprocess.PIPE, check=True, timeout=60).stdout)

    def test_names_the_place_and_never_the_value(self):
        page = {"type": "object", "required": ["id", "next"], "properties": {
            "id": {"type": "string"}, "next": {"anyOf": [{"$ref": "#/components/schemas/Page"}, {"type": "null"}]},
            "words": {"type": "array", "items": {"type": "integer"}}, "kind": {"enum": ["a", "b"]}}}
        definitions = {"Page": page}
        whole = {"id": "one", "next": {"id": "two", "next": None, "words": [1]}, "kind": "a"}
        self.assertEqual(self.wrong(whole, {"$ref": "#/components/schemas/Page"}, definitions), [])
        broken = {"id": 5150, "words": [1, "private-word"], "kind": "private-kind"}
        found = self.wrong(broken, {"$ref": "#/components/schemas/Page"}, definitions)
        self.assertEqual(sorted(found), ["answer.id is number and not string", "answer.kind is no known value",
                                         "answer.next is missing", "answer.words[] is string and not integer"])

    def test_maps_and_closed_objects(self):
        self.assertEqual(self.wrong({"a": 1}, {"type": "object", "additionalProperties": {"type": "integer"}}), [])
        self.assertEqual(self.wrong({"a": "x"}, {"type": "object", "additionalProperties": {"type": "integer"}}),
                         ["answer[] is string and not integer"])
        self.assertEqual(self.wrong([], {"type": "object"}), ["answer is array and not object"])


class EvidenceTests(unittest.TestCase):
    written = [{"name": "0001 One", "operation": "GET /one", "status": 200, "checks": ["Exact HTTP 200", "It is private"]},
               {"name": "0002 Two", "operation": "GET /two", "status": 200, "checks": ["Exact HTTP 200"]}]

    def result(self, name, *checks, **more):
        return {"name": name, "testResults": [{"description": check, "status": status, "error": error}
                                              for check, status, error in checks], **more}

    def report(self):
        return [{"results": [
            self.result("0001 One", ("Exact HTTP 200", "pass", ""), ("It is private", "pass", "")),
            self.result("0002 Two", ("Exact HTTP 200", "pass", ""))]}]

    def test_only_a_complete_report_passes(self):
        self.assertTrue(API.summarize(self.report(), self.written)["passed"])
        absent, repeated, unknown, silent = (self.report() for _ in range(4))
        absent[0]["results"].pop()
        repeated[0]["results"].append(repeated[0]["results"][1])
        unknown[0]["results"].append(self.result("0003 Three"))
        silent[0]["results"][0]["testResults"].pop()
        for name, report in (("absent", absent), ("repeated", repeated), ("unknown", unknown), ("silent", silent)):
            with self.subTest(name):
                self.assertFalse(API.summarize(report, self.written)["passed"])

    def test_evidence_quotes_no_answer(self):
        report = self.report()
        report[0]["results"][0] = self.result(
            "0001 One", ("Exact HTTP 200", "fail", "expected 500 to equal 200"),
            ("It is private", "fail", "expected 'private-word' to equal 'x'"),
            request={"headers": {"Authorization": "private-word"}}, response={"data": "private-word"})
        summary = API.summarize(report, self.written)
        self.assertNotIn("private-word", json.dumps(summary))
        self.assertEqual(summary["requests"][0]["reasons"], ["expected 500 to equal 200"])
        self.assertEqual(summary["passed_by_operation"], {"GET /two": 1})


if __name__ == "__main__":
    unittest.main()
