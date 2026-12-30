"""Exercise the provisioned Node addresses through the acceptance providers."""
import http.client
import json
import threading
import unittest
from http.server import ThreadingHTTPServer
from unittest.mock import Mock

from remote_memory_cluster_acceptance import RemoteMemory
from remote_memory_fixture import Handler, LOCK, STATE, native_context


HOME = "aidash://tx-00/brave-otter-k3m9q2xa"
EXECUTOR = "aidash://tx-01/calm-hawk-p7r4t6yu"


class MemoryProviderFixtureTests(unittest.TestCase):
    def test_the_generated_parent_loads_task_create_before_it_calls_it(self):
        with LOCK:
            saved = {key: STATE[key] for key in ("requests", "errors", "expected")}
            STATE.update(requests=[], errors=[], expected={"parent": {"kind": "parent"}})
        self.addCleanup(STATE.update, saved)
        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        task = {"source": "task", "content": {"id": "parent", "title": "Generated origin"}}

        def call(*offered):
            client = http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=5)
            self.addCleanup(client.close)
            client.request("POST", "/v1/chat/completions", json.dumps({
                "messages": [{"role": "user", "content": json.dumps(task)}],
                "tools": [{"type": "function", "function": {"name": name}} for name in offered],
            }), {"Content-Type": "application/json"})
            response = json.loads(client.getresponse().read())
            self.assertIn("choices", response, STATE["errors"])
            [requested] = response["choices"][0]["message"]["tool_calls"]
            return requested["function"]["name"]

        self.assertEqual(call("capability_load", "human_request"), "capability_load")
        self.assertEqual(call("capability_load", "human_request", "task_create"), "task_create")
        self.assertEqual(call("capability_load", "human_request", "task_create"), "human_request")

    def test_native_context_uses_the_latest_step_and_ignores_receipts_in_thread_evidence(self):
        task = {"id": "parent", "title": "Generated origin"}
        body = {"messages": [
            {"role": "user", "content": json.dumps({"source": "task", "content": task})},
            {"role": "user", "content": json.dumps({"source": "step", "provenance": {"scope": "step"},
                                                    "content": {"semantic_memory": {"stale": True}}})},
            {"role": "assistant", "content": None, "tool_calls": []},
            {"role": "user", "content": json.dumps({"source": "step", "provenance": {"scope": "step"},
                                                    "content": {}})},
            {"role": "user", "content": json.dumps({"source": "evidence", "content": {"semantic_memory": {}}})},
        ]}
        self.assertEqual(native_context(body), (task, None))

    def test_provider_deployments_receive_the_provisioned_node_addresses(self):
        for driver in (RemoteMemory,):
            with self.subTest(driver=driver.__name__):
                cluster = object.__new__(driver)
                cluster.nodes = {0: {"address": HOME}, 1: {"address": EXECUTOR}}
                cluster.kube = Mock()
                for method in ("service", "rollout", "ready", "peers_ready", "until"):
                    setattr(cluster, method, Mock())
                cluster.providers()
                deployment = next(call.kwargs["value"] for call in cluster.kube.call_args_list
                                  if call.kwargs.get("value", {}).get("kind") == "Deployment")
                container = deployment["spec"]["template"]["spec"]["containers"][0]
                environment = {item["name"]: item["value"] for item in container.get("env", [])}
                self.assertEqual(environment.get("AIDASH_FIXTURE_HOME_NODE"), HOME)
                self.assertEqual(environment.get("AIDASH_FIXTURE_EXECUTOR_NODE"), EXECUTOR)

    def test_providers_accept_full_node_addresses_and_reject_another_node(self):
        for handler in (Handler,):
            with self.subTest(handler=handler.__name__):
                with LOCK:
                    STATE.update(hold_embedding=False, hold_inference=False, requests=[], errors=[], expected={})
                server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
                server.home_node, server.executor_node = HOME, EXECUTOR
                thread = threading.Thread(target=server.serve_forever, daemon=True)
                thread.start()
                try:
                    shared_entry = {"entry_id": "shared", "revision": 1}
                    exact_entry = {"entry_id": "exact", "revision": 2}
                    ordinary_agent = EXECUTOR + "/agents/research@1.0.0"
                    generated_agent = EXECUTOR + "/agents/generated-child@1.0.0"
                    shared_match = {**shared_entry, "text": "ochre falcon", "agent": None}
                    exact_match = {**exact_entry, "text": "silver fern", "agent": ordinary_agent}
                    semantic = {"sources": [shared_entry, exact_entry], "result": {"matches": [shared_match, exact_match], "thread_id": "thread"}}
                    shared = {"sources": [shared_entry], "result": {"matches": [shared_match], "thread_id": "thread"}}
                    stale = {**shared, "result": {"matches": [{**shared_match, "revision": 2}], "thread_id": "thread"}}
                    forged = {"sources": [{"entry_id": "invented", "revision": 77}],
                              "result": {"matches": [{**shared_match, "entry_id": "invented", "revision": 77}], "thread_id": "thread"}}
                    both_stale = {"sources": [{**shared_entry, "revision": 77}],
                                  "result": {"matches": [{**shared_match, "revision": 77}], "thread_id": "thread"}}
                    def send(path, body, port=server.server_port):
                        client = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                        try:
                            client.request("POST", path, json.dumps(body), {"Content-Type": "application/json"})
                            response = client.getresponse()
                            status = response.status
                            response.read()
                            return status
                        finally:
                            client.close()
                    for task, agent, entries in (
                        ("ordinary", ordinary_agent, [
                            {**shared_entry, "agent": None, "marker": "ochre falcon"},
                            {**exact_entry, "agent": ordinary_agent, "marker": "silver fern"},
                        ]),
                        ("generated", generated_agent, [{**shared_entry, "agent": None, "marker": "ochre falcon"}]),
                    ):
                        self.assertEqual(send("/control", {"expect": {"task": task, "receipt": {
                            "kind": "inference", "executor": agent, "thread_id": "thread", "grant_id": "grant-" + task,
                            "admission_id": "admission-" + task, "entries": entries,
                        }}}), 200)
                    for task_id, home, executor, result, expected in (
                        ("ordinary", HOME, ordinary_agent, semantic, 200),
                        ("generated", HOME, generated_agent, shared, 200),
                        ("generated", HOME, generated_agent, stale, 400),
                        ("generated", HOME, generated_agent, forged, 400),
                        ("generated", HOME, generated_agent, both_stale, 400),
                        ("generated", HOME, EXECUTOR + "/agents/wrong-generated@1.0.0", shared, 400),
                        ("generated", HOME, EXECUTOR + "/agents/generated-child@2.0.0", shared, 400),
                        ("ordinary", HOME, EXECUTOR + "/agents/research@1.0.1", shared, 400),
                        ("generated", HOME, generated_agent, semantic, 400),
                        ("ordinary", HOME, ordinary_agent, shared, 400),
                        ("ordinary", "aidash://tx-00", ordinary_agent, semantic, 400),
                        ("ordinary", "aidash://tx-00/calm-hawk-p7r4t6yu", ordinary_agent, semantic, 400),
                        ("ordinary", HOME, "aidash://tx-01/brave-otter-k3m9q2xa/agents/research@1.0.0", semantic, 400),
                        ("unregistered", HOME, generated_agent, shared, 400),
                    ):
                        task = {"source": "task", "content": {"id": task_id, "title": "Remote work"}}
                        receipt = {**result, "home_node": home, "executor": executor, "thread_id": "thread",
                                   "grant_id": "grant-" + task_id, "admission_id": "admission-" + task_id}
                        step = {"source": "step", "provenance": {"scope": "request"},
                                "content": {"semantic_memory": receipt}}
                        body = {"messages": [{"role": "system", "content": "Synthetic fixture"},
                                             {"role": "user", "content": [{"type": "text", "text": json.dumps(task)}]},
                                             {"role": "user", "content": json.dumps(step)}]}
                        self.assertEqual(send("/v1/chat/completions", body), expected, (task_id, home, executor, result))
                    for key, forged_value in (("thread_id", "wrong-thread"), ("grant_id", "wrong-grant"),
                                              ("admission_id", "wrong-admission")):
                        task = {"source": "task", "content": {"id": "generated", "title": "Remote work"}}
                        receipt = {**shared, "home_node": HOME, "executor": generated_agent, "thread_id": "thread",
                                   "grant_id": "grant-generated", "admission_id": "admission-generated"}
                        receipt[key] = forged_value
                        step = {"source": "step", "provenance": {"scope": "request"}, "content": {"semantic_memory": receipt}}
                        body = {"messages": [{"role": "user", "content": json.dumps(task)},
                                             {"role": "user", "content": json.dumps(step)}]}
                        self.assertEqual(send("/v1/chat/completions", body), 400, key)
                    self.assertEqual(send("/control", {"expect": {"task": "generated", "receipt": {"kind": "parent"}}}), 409)
                    client = http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=5)
                    try:
                        client.request("POST", "/v1/embeddings", json.dumps({"model": "fixture", "input": "query"}),
                                       {"Content-Type": "application/json", "Authorization": "Bearer synthetic-credential"})
                        response = client.getresponse()
                        self.assertEqual(response.status, 401)
                        response.read()
                    finally:
                        client.close()
                    with LOCK:
                        self.assertTrue(any(item["kind"] == "embedding_rejected" for item in STATE["requests"]))
                        self.assertIn("unexpected credential for a keyless embedding endpoint", STATE["errors"])
                finally:
                    server.shutdown()
                    server.server_close()
                    thread.join()


if __name__ == "__main__":
    unittest.main()
