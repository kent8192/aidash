import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from repair_build import build


class RepairBuild(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.cargo = self.root / "cargo"
        self.cargo.write_text("""#!/bin/sh
if [ "$1" = metadata ]; then
  printf '{"target_directory":"%s","build_directory":"%s"}' "$CARGO_TARGET_DIR" "${REDIRECT:-$CARGO_BUILD_BUILD_DIR}"
  exit
fi
touch "$CARGO_TARGET_DIR.started"
sleep 20 &
exit 42
""")
        self.cargo.chmod(0o700)
        env = patch.dict(os.environ, PATH=f"{self.root}:{os.environ['PATH']}", REDIRECT="")
        env.start()
        self.addCleanup(env.stop)

    def test_refuses_redirect_before_compiling(self):
        os.environ["REDIRECT"] = "/unexpected"
        with self.assertRaisesRegex(RuntimeError, "build_directory"):
            build(self.root, self.root, 1, "fixture")
        self.assertFalse((self.root / "target.started").exists())

    def test_refuses_low_capacity_before_compiling(self):
        with self.assertRaisesRegex(RuntimeError, "journal"):
            build(self.root, self.root, 2**62, "fixture")
        self.assertFalse((self.root / "target.started").exists())

    def test_failed_cache_leaves_child_but_other_job_survives(self):
        with subprocess.Popen(["sleep", "20"]) as other:
            try:
                with self.assertRaisesRegex(RuntimeError, "42.*still has work"):
                    build(self.root, self.root, 1, "fixture")
                self.assertIsNone(other.poll())
            finally:
                other.terminate()
