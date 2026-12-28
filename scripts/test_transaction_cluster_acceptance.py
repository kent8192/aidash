"""Regression tests for the cluster driver's transport and recovery oracles."""
import contextlib
import http.client
import io
import json
import os
import pathlib
import socket
import subprocess
import sys
import tempfile
import threading
import unittest
import urllib.error
from unittest.mock import Mock, call, patch
from urllib.parse import urlsplit

from remote_memory_cluster_acceptance import RemoteMemory
from transaction_cluster_acceptance import ADMINISTRATOR, BROWSER_ORIGIN, MEMBER, PEER_SUBJECT, Cluster, main, transaction_cases


class TransactionPartitionTests(unittest.TestCase):

    def test_partition_executes_and_records_all_expected_cases_with_full_topology(self):
        with tempfile.TemporaryDirectory() as directory:
            cluster = Mock(directory=pathlib.Path(directory))
            arguments = ["driver", "--kubeconfig", "unused", "--distribution", "kubernetes", "--image", "unused", "--queries", "unused",
                         "--partition", "participant"]
            with patch("sys.argv", arguments), patch(
                "transaction_cluster_acceptance.Cluster", return_value=cluster
            ), contextlib.redirect_stdout(io.StringIO()):
                main()
            evidence = json.loads((cluster.directory / "expected-cases.json").read_text())
            actual = [call.args for call in cluster.case.call_args_list]
            self.assertEqual(actual, transaction_cases([2, 3, 16], partition="participant"))
            self.assertEqual(evidence["partition"], "participant")
            self.assertEqual([tuple(case[key] for key in
                                    ("nodes", "phase", "edge", "abort", "repetition", "lifecycle"))
                              for case in evidence["cases"]], actual)
            cluster.provision.assert_called_once_with(16)
            cluster.close.assert_called_once_with()





class DatabaseRoleTests(unittest.TestCase):
    """Nodes use the owner and server logins a deployment does (#262)."""

    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.cluster = object.__new__(Cluster)
        self.cluster.directory = pathlib.Path(self.directory.name)
        self.cluster.args = Mock(image="aidash:test", postgres_image="aidash-postgres:test")
        self.cluster.namespace = "acceptance-test"
        self.cluster.issuer_port = 8000
        self.cluster.kube = Mock(return_value=subprocess.CompletedProcess([], 0, "", ""))

    def test_chart_uses_separate_certificates_for_migration_server_and_worker(self):
        objects = []
        self.cluster.apply = objects.append
        self.cluster.install_node(3, 4, "test-uid")
        pods = {obj["metadata"]["name"]: obj["spec"]["template"]["spec"] for obj in objects
                if obj["kind"] in ("Deployment", "StatefulSet", "Job")}
        for name, login in [("migrate-1", "owner"), ("server", "server"), ("worker", "worker")]:
            pod = pods["tx-3-" + name]
            app = pod["containers"][0]
            env = {item["name"]: item.get("value") for item in app["env"]}
            self.assertTrue(env["DATABASE_URL"].startswith(f"postgres://aidash_{login}@tx-3-postgres.acceptance-test.svc:5432/tx_3?"))
            self.assertIn("sslmode=verify-full", env["DATABASE_URL"])
            self.assertEqual(env["NATS_URL"], "tls://tx-3-nats.acceptance-test.svc:4222")
            self.assertEqual(any(v.get("secret", {}).get("secretName") == "tx-3-root" for v in pod["volumes"]), name != "worker")
        self.assertIn("aidash activation-provision", pods["tx-3-migrate-1"]["containers"][0]["args"][0])
        self.assertEqual(pods["tx-3-postgres"]["serviceAccountName"], "tx-3-postgres")
        self.assertEqual(pods["tx-3-nats"]["serviceAccountName"], "tx-3-nats")
        self.assertTrue(all(o["metadata"]["ownerReferences"][0]["uid"] == "test-uid"
                            for o in objects if o["kind"].startswith("ClusterRole")))


class PortForwardTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.cluster = object.__new__(Cluster)
        self.cluster.directory = pathlib.Path(self.directory.name)
        self.cluster.namespace = "test"
        self.cluster.env = os.environ.copy()
        self.cluster.administrator_tokens = {0: "test-token"}
        self.cluster.forwards = {}
        self.cluster.forward_lock = threading.RLock()
        self.cluster.pods = Mock(return_value=[self.pod("current")])
        self.children = []
        self.logs = []
        self.commands = []

    @staticmethod
    def pod(name, *, terminating=False, ready=True):
        return {"metadata": {"name": name, **({"deletionTimestamp": "2026-10-05T00:00:00Z"} if terminating else {})},
                "status": {"phase": "Running", "conditions": [{"type": "Ready", "status": "True" if ready else "False"}]}}

    def tearDown(self):
        for process in self.children:
            if process.poll() is None:
                process.terminate()
            process.wait(timeout=10)
        for log in self.logs:
            log.close()
        self.directory.cleanup()

    def child(self, script):
        # Exercise real subprocess startup and TCP readiness without kubectl.
        popen = subprocess.Popen

        def start(command, **kwargs):
            self.commands.append(command)
            process = popen([sys.executable, "-c", script, command[-1].split(":")[0]], **kwargs)
            self.children.append(process)
            self.logs.append(kwargs["stdout"])
            return process

        return patch("transaction_cluster_acceptance.subprocess.Popen", side_effect=start)

    @staticmethod
    def listener(delay):
        return f"""
import socket, sys, time
time.sleep({delay})
with socket.socket() as listener:
    listener.bind(("127.0.0.1", int(sys.argv[1])))
    listener.listen()
    while True:
        connection, _ = listener.accept()
        connection.close()
"""

    def test_waits_for_listener_instead_of_fixed_startup_sleep(self):
        with self.child(self.listener(0.6)):
            endpoint = urlsplit(self.cluster.forward(0))
            try:
                with socket.create_connection((endpoint.hostname, endpoint.port), timeout=1):
                    pass
            except OSError as error:
                self.fail(f"port-forward returned before its listener was ready: {error}")
            self.assertEqual(self.cluster.forward(0), endpoint.geturl())
            self.assertEqual(len(self.children), 1)

    def test_transport_failure_does_not_replay_mutation(self):
        self.cluster.forward = Mock(return_value="http://127.0.0.1:1")
        with patch("transaction_cluster_acceptance.urllib.request.urlopen", side_effect=ConnectionResetError) as request:
            with self.assertRaises(ConnectionResetError):
                self.cluster.api(0, "/api/threads", {"title": "create once"})
        self.assertEqual(request.call_count, 1)
        self.assertEqual(request.call_args.args[0].get_method(), "POST")



class VisibilityOracleTests(unittest.TestCase):
    def cluster(self, responses):
        cluster = object.__new__(Cluster)
        # A Deployment Administrator cannot read Threads; the member does (#832).
        cluster.member = Mock(side_effect=responses)
        cluster.inspect = Mock(return_value=[{"revision": 1}])
        return cluster

    @staticmethod
    def response(revision):
        return 200, {"thread": {"revision": revision}}

    def test_remembers_publication_across_observation_rounds(self):
        cluster = self.cluster([self.response(0), self.response(1), self.response(0), self.response(1)])
        trace = []
        cluster.observe(2, "transaction", ["a", "b"], trace)
        with self.assertRaisesRegex(AssertionError, "old state after publication"):
            cluster.observe(2, "transaction", ["a", "b"], trace)


class PostgresEntrypointTests(unittest.TestCase):
    def invocation(self, arguments):
        source = pathlib.Path(__file__).resolve().parents[1] / "deploy/postgres/entrypoint.sh"
        with tempfile.TemporaryDirectory() as directory:
            official = pathlib.Path(directory) / "official-entrypoint"
            official.write_text('#!/usr/bin/env bash\nprintf "%s\\0" "$@"\n')
            official.chmod(0o755)
            wrapper = pathlib.Path(directory) / "entrypoint.sh"
            wrapper.write_text(source.read_text().replace("/usr/local/bin/docker-entrypoint.sh", str(official)))
            result = subprocess.run(["bash", str(wrapper), *arguments], check=True, capture_output=True)
        return result.stdout.decode().removesuffix("\0").split("\0")

    @staticmethod
    def settings(arguments):
        return dict(argument.split("=", 1) for index, argument in enumerate(arguments)
                    if index and arguments[index - 1] == "-c")

    def test_explicit_worker_and_network_settings_survive_flags_only_start(self):
        arguments = self.invocation(["-c", "listen_addresses=127.0.0.1", "-c", "max_worker_processes=256"])
        self.assertEqual(arguments[0], "postgres")
        self.assertEqual(self.settings(arguments)["max_worker_processes"], "256")
        self.assertEqual(self.settings(arguments)["listen_addresses"], "127.0.0.1")
        self.assertEqual(self.settings(arguments)["pgroonga.enable_crash_safe"], "on")



if __name__ == "__main__":
    unittest.main()
