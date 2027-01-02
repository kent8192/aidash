"""Check Compose identities and activation on an isolated development stack.

For a live check run `docker compose up -d --wait`, then
`AIDASH_TEST_LIVE_COMPOSE=1 python3 -m unittest scripts/test_compose_workloads.py`.
The live test records one synthetic activation in the quarantine journal.
"""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
import uuid

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "runner"))


# Run inside the backend so its certificate and key never leave that service.
# The development image has Python's standard library but no NATS CLI.
PUBLISH = r"""
import json, socket, ssl, sys

subject, body = sys.argv[1], sys.argv[2].encode()
inbox = "_INBOX.server.workload.aidash.internal.probe"
root = "/run/aidash/workload/"
context = ssl.create_default_context(cafile=root + "ca.pem")
context.load_cert_chain(root + "tls.crt", root + "tls.key")
with socket.create_connection(("nats", 4222), timeout=10) as raw:
    with raw.makefile("rb") as greeting:
        assert greeting.readline().startswith(b"INFO ")
    with context.wrap_socket(raw, server_hostname="nats") as conn, conn.makefile("rb") as reader:
        conn.sendall(b'CONNECT {"verbose":false,"tls_required":true}\r\n'
                     + f"SUB {inbox} 1\r\nPUB {subject} {inbox} {len(body)}\r\n".encode()
                     + body + b"\r\n")
        header = reader.readline().split()
        assert header[:3] == [b"MSG", inbox.encode(), b"1"], header
        print(json.loads(reader.read(int(header[-1])))["seq"])
"""


class ComposeWorkloads(unittest.TestCase):
    def test_worker_enrols_separately_without_the_issuer_key(self):
        from workload_enrol import start_key

        rendered = json.loads(subprocess.check_output(
            ["docker", "compose", "config", "--format", "json"], cwd=ROOT,
        ))
        server, worker = (rendered["services"][key] for key in ("backend", "worker"))
        self.assertIn("aidash_server@", server["environment"]["DATABASE_URL"])
        self.assertIn("aidash_worker@", worker["environment"]["DATABASE_URL"])
        self.assertEqual(worker["command"][-2:], ["aidash", "worker"])
        self.assertNotIn("AIDASH_WORKLOAD_ISSUER_FILE", worker["environment"])
        worker_mounts = {v["target"]: v for v in worker["volumes"]}
        self.assertNotIn("/run/aidash/root", worker_mounts)
        config = json.loads(rendered["configs"]["worker-enrolment"]["content"])
        self.assertTrue(config["compose"])
        self.assertEqual(config["identity"], {"workload": "worker", "cell": "default"})
        issuer = json.loads(rendered["configs"]["workload-issuer"]["content"])
        binding, = [k for k in issuer["authentication"]["keys"] if k["identity"] == config["identity"]]
        mount, = [v for v in server["volumes"] if v["target"] == str(Path(binding["file"]).parent)]
        self.assertTrue(mount["read_only"])
        self.assertEqual(mount["source"], worker_mounts[str(Path(config["token_file"]).parent)]["source"])
        with tempfile.TemporaryDirectory() as directory:
            key = Path(directory) / "token"
            first = start_key(key)
            self.assertNotEqual(start_key(key), first)

    @unittest.skipUnless(os.getenv("AIDASH_TEST_LIVE_COMPOSE") == "1", "requires a running disposable stack")
    def test_worker_claims_a_reference_and_persists_its_disposition(self):
        def execute(service, *command):
            return subprocess.check_output(
                ["docker", "compose", "exec", "-T", service, *command], cwd=ROOT, text=True, timeout=20,
            )

        deployment = execute("backend", "printenv", "AIDASH_DEPLOYMENT_ID").strip()
        namespace = execute("backend", "printenv", "AIDASH_ACTIVATION_NAMESPACE").strip()
        scope = f"{len(namespace.encode())}:{namespace}:{len(deployment)}:{deployment}:v1"
        key = hashlib.sha256(scope.encode()).hexdigest()
        # Valid envelope, unique non-existent Run. Only the worker can pull
        # and check the Run and obligation in PostgreSQL before discarding it.
        payload = json.dumps({
            "version": 1, "node_id": deployment, "run_id": str(uuid.uuid4()),
            "activation_id": str(uuid.uuid4()), "generation": 1,
        })
        sequence = int(execute("backend", "python3", "-I", "-c", PUBLISH, f"aidash.activation.v1.{key}", payload))
        expected = [hashlib.sha256(payload.encode()).hexdigest(), "invalid_reference", str(sequence)]
        deadline = time.monotonic() + 45
        while time.monotonic() < deadline:
            stats = json.loads(execute("nats", "wget", "-qO-",
                                       "http://127.0.0.1:8222/jsz?accounts=true&streams=true&consumers=true"))
            consumer, = (consumer for account in stats["account_details"]
                         for stream in account["stream_detail"] if stream["name"] == f"AIDASH_ACT_V1_{key}"
                         for consumer in stream["consumer_detail"] if consumer["name"] == "workers-v1")
            if consumer["ack_floor"]["stream_seq"] >= sequence:
                break
            time.sleep(0.5)
        else:
            self.fail(f"the worker did not acknowledge activation sequence {sequence}")

        journal = execute("postgres", "pg_dump", "-U", "aidash", "-d", "aidash_workspace",
                          "--data-only", "--table=public.activation_quarantine")
        self.assertEqual(sum(row.split("\t")[:3] == expected for row in journal.splitlines()), 1)
