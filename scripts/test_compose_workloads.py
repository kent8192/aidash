"""Exercise the rendered Compose bindings and start-key rotation."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "runner"))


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
