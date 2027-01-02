"""The scripts of the acceptance tests answer as the Runs they play, and the Linux stack check counts stacks."""
import json
import unittest
import unittest.mock

import acceptance_stack
import cluster_acceptance
import cluster_fixture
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


class ClusterTests(unittest.TestCase):
    """The run on Kubernetes is manual, so these are its only checks in CI."""

    def test_the_model_in_a_pod_reports_its_state_and_learns_that_the_worker_is_dead(self):
        with cluster_fixture.ClusterModel(("127.0.0.1", 0)) as model:
            self.assertEqual(cluster_acceptance.model_status(model.origin), {"holding": False, "requests": 0, "errors": []})
            cluster_acceptance.model_status(model.origin, "/interrupted", b"")
            self.assertTrue(model.interrupted.is_set())
            model.errors.append(AssertionError("a refused call"))
            with self.assertRaisesRegex(AssertionError, "a refused call"):
                cluster_acceptance.model_status(model.origin)

    def test_the_server_and_the_workers_share_blobs_and_only_the_server_gets_the_issuer(self):
        def patched(kind, name):
            manifest = {"kind": kind, "metadata": {"name": name}, "spec": {"template": {"spec": {
                "volumes": [], "containers": [{"name": "aidash", "volumeMounts": []}]}}}}
            pod = cluster_acceptance.with_fixtures(manifest, 4100)["spec"]["template"]["spec"]
            return [volume["name"] for volume in pod["volumes"]], [container["name"] for container in pod["containers"]]
        self.assertEqual(patched("Deployment", "ops-aidash-server"), (["blobs"], ["aidash", "oidc-relay"]))
        self.assertEqual(patched("Deployment", "ops-aidash-worker"), (["blobs"], ["aidash"]))
        self.assertEqual(patched("Deployment", "ops-frontend"), ([], ["aidash"]))

    def test_a_finished_task_is_compared_only_after_its_last_run_ended(self):
        def task(phase):
            return {"status": "completed", "runs": [{"phase": "completed"}, {"phase": phase}]}
        person = unittest.mock.Mock()
        person.api.side_effect = [task("running"), task("completed")]
        self.assertIsNone(cluster_acceptance.settled(person, "/task"))
        after = cluster_acceptance.settled(person, "/task")
        cluster_acceptance.unchanged(after, task("completed"), "a restart")
        with self.assertRaisesRegex(AssertionError, "a restart changed the Task.*'phase': 'failed'"):
            cluster_acceptance.unchanged(after, task("failed"), "a restart")

    def test_a_restart_fails_on_the_first_refused_request(self):
        def pods(*names):
            return [{"metadata": {"name": name}} for name in names]
        cluster, person = unittest.mock.Mock(), unittest.mock.Mock()
        cluster.pods.side_effect = [pods("old"), pods("old", "new"), pods("new")]
        cluster_acceptance.replace(cluster, person, "/task")
        self.assertEqual(cluster.pods.call_count, 3)
        cluster.rollout.assert_called_once()
        for failure, reported in ((RuntimeError("/task answered 502"), RuntimeError), (ConnectionResetError("502"), AssertionError),
                                  (TimeoutError("502"), AssertionError)):
            cluster.pods.side_effect = [pods("old"), pods("old", "new")]
            person.api.side_effect = [{}, failure]
            with self.subTest(failure=failure), self.assertRaisesRegex(reported, "502"):
                cluster_acceptance.replace(cluster, person, "/task")

    def test_a_pod_gets_every_script_that_its_program_imports(self):
        shipped = set(cluster_acceptance.FIXTURE_FILES)
        for name in shipped:
            source = (cluster_acceptance.ROOT / "scripts" / name).read_text()
            for local in (cluster_acceptance.ROOT / "scripts").glob("*.py"):
                if f"\nfrom {local.stem} import " in source or f"\nimport {local.stem}\n" in source:
                    self.assertIn(local.name, shipped, name)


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
