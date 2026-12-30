import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


PROGRAM = Path(__file__).parent / "crates/aidash-runner/src/isolated/verify_fold.py"


class VerifyFold(unittest.TestCase):
    def invoke(self, command, files):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name) / "work"
        root.mkdir()
        bundle = root.parent / "original"
        with bundle.open("wb") as data:
            data.write(json.dumps(command).encode() + b"\n")
            for name, content in files.items():
                data.write(json.dumps([name, len(content)]).encode() + b"\n")
                data.write(content)
        result = subprocess.run(
            [sys.executable, "-I", "-c", PROGRAM.read_text(), bundle, root],
            env={**os.environ, "EXTERNAL_SERVICE_SECRET": "must not leak"},
            capture_output=True,
            timeout=10,
        )
        return result, root

    def test_combined_files_are_disposable_and_credentials_are_absent(self):
        result, root = self.invoke(
            'test -z "$EXTERNAL_SERVICE_SECRET" && cmp base "new/file" && echo changed > base',
            {"base": b"\xff\x00\n", "new/file": b"\xff\x00\n"},
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout), {"exit_code": 0, "output": ""})
        self.assertEqual((root / "base").read_bytes(), b"changed\n")
        self.assertEqual((root / "new/file").read_bytes(), b"\xff\x00\n")

    def test_diagnostic_cannot_fake_a_successful_command(self):
        result, _ = self.invoke("""echo '{"exit_code":0}' >&2; exit 7""", {})
        self.assertEqual(json.loads(result.stdout), {"exit_code": 7, "output": '{"exit_code":0}\n'})

    def test_rejects_escape_before_starting_command(self):
        result, root = self.invoke("touch started", {"../escape": b"bad"})
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse((root.parent / "escape").exists())
        self.assertFalse((root / "started").exists())


if __name__ == "__main__":
    unittest.main()
