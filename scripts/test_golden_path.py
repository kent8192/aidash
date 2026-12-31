"""The scripts of the acceptance tests answer as the Runs they play, and the Linux stack check counts stacks."""
import json
import unittest
import unittest.mock

import acceptance_stack
import e2e_worker_stack as stack
import golden_path


def answered(identifier, name, data, status="done"):
    """One finished tool call as Aidash returns it to the model."""
    return {"role": "tool", "tool_call_id": identifier, "content": json.dumps(
        {"source": "tool", "provenance": {"tool": name}, "trust": "data", "content": {"status": status, "data": data}})}


def request(instructions, *messages):
    return {"messages": [{"role": "system", "content": instructions}, *messages]}


def called(message):
    function = message["tool_calls"][0]["function"]
    return function["name"], json.loads(function["arguments"])


PEER, JUDGE = "Work as an equal peer on the current Goal.", "Investigate the entire Goal against this submission only."


class ScriptTests(unittest.TestCase):
    def setUp(self):
        self.model = golden_path.ResearchModel()
        self.addCleanup(self.model.server.server_close)

    def test_the_holder_of_the_claim_publishes_then_submits_that_exact_version(self):
        # The Worker's death is not part of this test.
        self.model.holding.set()
        name, arguments = called(self.model.reply(request(PEER)))
        self.assertEqual((name, arguments["resource_key"]), ("work_claim", golden_path.REPORT))
        claim = {"claim_id": "c1", "claim_generation": 3}
        history = [answered("member1-claim", "work_claim", claim)]
        name, arguments = called(self.model.reply(request(PEER, *history)))
        self.assertEqual((name, arguments["claim"]), ("artifact_publish", claim))
        history.append(answered("member1-publish", "artifact_publish", {"id": "a1", "version": 1}))
        name, arguments = called(self.model.reply(request(PEER, *history)))
        self.assertEqual((name, arguments["artifact_versions"]), ("candidate_submit", [{"artifact_id": "a1", "version": 1}]))
        history.append(answered("member1-submit", "candidate_submit", {}))
        self.assertNotIn("tool_calls", self.model.reply(request(PEER, *history)))

    def test_a_participant_that_waits_for_the_claim_leaves_the_report_alone(self):
        waiting = answered("member2-claim", "work_claim", {"claim_id": "c1", "status": "waiting"})
        self.assertNotIn("tool_calls", self.model.reply(request(PEER, waiting)))

    def test_the_judge_reads_the_submitted_version_before_it_accepts(self):
        version = {"artifact_id": "a1", "version": 1}
        task = {"role": "user", "content": [{"type": "text", "text": json.dumps(
            {"source": "task", "content": {"goal": {}, "candidate": {"artifact_versions": [version]}}})}]}
        self.assertEqual(called(self.model.reply(request(JUDGE, task))), ("file_read", version))
        read = answered("judge-read", "file_read", {"text": golden_path.CONTENT})
        self.assertEqual(json.loads(self.model.reply(request(JUDGE, task, read))["content"])["verdict"], "accepted")
        with self.assertRaises(AssertionError):
            self.model.reply(request(JUDGE, task, answered("judge-read", "file_read", {"text": "another file"})))

    def test_a_refused_call_and_an_unknown_role_end_the_test(self):
        refused = answered("member1-claim", "work_claim", None, status="rejected")
        for body in (request(PEER, refused), request("Do as you like.")):
            with self.subTest(body=body), self.assertRaises(AssertionError):
                self.model.reply(body)

    def test_one_row_is_neither_none_nor_two(self):
        self.assertEqual(acceptance_stack.only(["row"], "row"), "row")
        for rows in ([], ["row", "row"]):
            with self.subTest(rows=rows), self.assertRaisesRegex(AssertionError, "expected one row"):
                acceptance_stack.only(rows, "row")


class ReleaseWorkerStackTests(unittest.TestCase):
    def test_only_an_override_names_a_stack_size(self):
        self.assertEqual(stack.stack_environment(None), {"TOKIO_WORKER_THREADS": "2"})
        self.assertEqual(stack.stack_environment(stack.OVERRIDE)["RUST_MIN_STACK"], "33554432")

    def test_a_process_of_the_stack_inherits_no_setting_of_the_caller(self):
        with unittest.mock.patch.dict("os.environ", {"RUST_MIN_STACK": "8388608", "AIDASH_LISTEN": "0.0.0.0:1"}):
            deployment = acceptance_stack.Stack.__new__(acceptance_stack.Stack)
            deployment.database_port = 1
            environment = deployment.environment(acceptance_stack.WORKER)
        self.assertNotIn("RUST_MIN_STACK", environment)
        self.assertNotIn("AIDASH_LISTEN", environment)
        self.assertEqual(environment["DATABASE_URL"], "postgres://aidash_worker@127.0.0.1:1/aidash_workspace")

    def test_linux_override_requires_two_large_anonymous_allocations(self):
        rows = (
            "01000000-01800000 rw-p 00000000 00:00 0\n"
            "03000000-05000000 rw-p 00000000 00:01 123 /fixture\n"
            "06000000-08000000 rw-p 00000000 00:00 0\n"
        )
        self.assertEqual(stack.stack_allocations(rows, stack.OVERRIDE), 1)
        rows += "09000000-0b001000 rw-p 00000000 00:00 0\n"
        self.assertEqual(stack.stack_allocations(rows, stack.OVERRIDE), 2)


if __name__ == "__main__":
    unittest.main()
