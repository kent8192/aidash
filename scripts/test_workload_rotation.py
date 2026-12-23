from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

from cluster_workload_certificates import provision_root


class RotationTest(unittest.TestCase):
    def test_file_rotation_preserves_old_trust_until_new_certificates_arrive(self):
        command = Path(__file__).with_name("rotate-workload-root.py")
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)
            for name in ("old", "new"):
                objects = []
                provision_root(objects.append, name)
                (path / (name + ".key")).write_text(objects[0]["stringData"]["root.key"])
                (path / (name + ".pem")).write_text(objects[1]["data"]["ca.pem"])
            trust, signer = path / "ca.pem", path / "root.key"
            old, new = path / "old.pem", path / "new.pem"
            shutil.copyfile(old, trust)
            shutil.copyfile(path / "old.key", signer)
            args = ["--previous", old, "--replacement", new, "--bundle", trust]
            def run(phase, *extra, check=True):
                return subprocess.run([sys.executable, command, phase, *args, *extra],
                                      capture_output=True, check=check)
            self.assertNotEqual(run("finish", check=False).returncode, 0)
            run("stage")
            run("stage")
            self.assertEqual(trust.read_bytes(), old.read_bytes() + new.read_bytes())
            self.assertNotEqual(run("activate", "--key-file", signer, "--new-key", path / "old.key", check=False).returncode, 0)
            run("activate", "--key-file", signer, "--new-key", path / "new.key")
            self.assertEqual(signer.read_bytes(), (path / "new.key").read_bytes())
            self.assertEqual(trust.read_bytes(), new.read_bytes() + old.read_bytes())
            run("finish")
            self.assertEqual(trust.read_bytes(), new.read_bytes())
