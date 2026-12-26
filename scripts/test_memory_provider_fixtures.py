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
                    STATE.update(hold_embedding=False, hold_inference=False, requests=[], errors=[])
                server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
                server.home_node, server.executor_node = HOME, EXECUTOR
                thread = threading.Thread(target=server.serve_forever, daemon=True)
                thread.start()
                try:
                    shared_entry = {"entry_id": "shared", "revision": 1}
                    exact_entry = {"entry_id": "exact", "revision": 2}
                    shared_match = {**shared_entry, "text": "ochre falcon", "agent": None}
                    exact_match = {**exact_entry, "text": "silver fern", "agent": EXECUTOR + "/agents/research@1.0.0"}
                    semantic = {"sources": [shared_entry, exact_entry], "result": {"matches": [shared_match, exact_match]}}
                    shared = {"sources": [shared_entry], "result": {"matches": [shared_match]}}
                    stale = {"sources": [shared_entry], "result": {"matches": [{**shared_match, "revision": 2}]}}
                    for home, executor, agent, result, expected in (
                        (HOME, EXECUTOR, "research", semantic, 200),
                        (HOME, EXECUTOR, "generated-child", shared, 200),
                        (HOME, EXECUTOR, "generated-child", stale, 400),
                        (HOME, EXECUTOR, "generated-child", semantic, 400),
                        (HOME, EXECUTOR, "research", shared, 400),
                        ("aidash://tx-00", EXECUTOR, "research", semantic, 400),
                        ("aidash://tx-00/calm-hawk-p7r4t6yu", EXECUTOR, "research", semantic, 400),
                        (HOME, "aidash://tx-01/brave-otter-k3m9q2xa", "research", semantic, 400),
                    ):
                        task = {"source": "task", "content": {"id": "synthetic-task", "title": "Remote work"}}
                        receipt = {**result, "home_node": home, "executor": f"{executor}/agents/{agent}@1.0.0"}
                        step = {"source": "step", "provenance": {"scope": "request"},
                                "content": {"semantic_memory": receipt}}
                        body = {"messages": [{"role": "system", "content": "Synthetic fixture"},
                                             {"role": "user", "content": [{"type": "text", "text": json.dumps(task)}]},
                                             {"role": "user", "content": json.dumps(step)}]}
                        client = http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=5)
                        try:
                            client.request("POST", "/v1/chat/completions", json.dumps(body),
                                           {"Content-Type": "application/json"})
                            response = client.getresponse()
                            self.assertEqual(response.status, expected, (home, executor, agent, result))
                            response.read()
                        finally:
                            client.close()
                finally:
                    server.shutdown()
                    server.server_close()
                    thread.join()


if __name__ == "__main__":
    unittest.main()
