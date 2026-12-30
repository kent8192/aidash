import os
import shutil
import sys
from pathlib import Path
import subprocess
import tempfile
import time
from types import SimpleNamespace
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
  if [ "$HOLD_METADATA" = 1 ]; then
    echo $$ > "$CARGO_TARGET_DIR.child"
    exec sleep 30
  fi
  printf '{"target_directory":"%s","build_directory":"%s"}' "$CARGO_TARGET_DIR" "${REDIRECT:-$CARGO_BUILD_BUILD_DIR}"
  exit
fi
touch "$CARGO_TARGET_DIR.started"
${CHILD:-sleep 20} &
echo $! > "$CARGO_TARGET_DIR.child"
if [ "$HOLD" = 1 ]; then wait; fi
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

    def test_terminating_monitor_reaps_private_build_group(self):
        self.terminate_monitor(HOLD="1")

    def test_terminating_monitor_reaps_stalled_metadata_without_building(self):
        self.terminate_monitor(HOLD_METADATA="1")
        self.assertFalse((self.root / "target.started").exists())

    def terminate_monitor(self, **env):
        child = self.root / "target.child"
        with subprocess.Popen(
            [sys.executable, Path(__file__).with_name("repair_build.py"),
             "--workspace", self.root, "--journal", self.root, "--reserve-gib", "1",
             "-p", "fixture"], env=dict(os.environ, **env), start_new_session=True
        ) as monitor:
            group = None
            try:
                deadline = time.monotonic() + 10
                while not (child.exists() and child.read_text().strip()):
                    self.assertIsNone(monitor.poll())
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(0.02)
                group = os.getpgid(int(child.read_text()))
                monitor.terminate()
                self.assertEqual(monitor.wait(timeout=12), 143)
                self.assert_child_stopped(child)
            finally:
                monitor.kill()
                if group is not None:
                    try:
                        os.killpg(group, 9)
                    except (ProcessLookupError, PermissionError):
                        pass

    def test_reserve_loss_during_build_stops_the_group(self):
        with patch.dict(os.environ, HOLD="1"), patch("repair_build.shutil.disk_usage") as usage:
            usage.side_effect = lambda _: SimpleNamespace(
                free=1 if (self.root / "target.child").exists() else 90
            )
            with self.assertRaisesRegex(RuntimeError, "journal"):
                build(self.root, self.root, 5, "fixture")
        self.assert_child_stopped(self.root / "target.child")

    def test_cleanup_ends_a_child_that_ignores_sigterm(self):
        child = self.root / "stubborn"
        child.write_text("#!/bin/sh\ntrap '' TERM\nwhile :; do sleep 1; done\n")
        child.chmod(0o700)
        with patch.dict(os.environ, CHILD=str(child)):
            with self.assertRaisesRegex(RuntimeError, "42.*still has work"):
                build(self.root, self.root, 1, "fixture")
        self.assert_child_stopped(self.root / "target.child")

    def assert_child_stopped(self, child):
        pid = int(child.read_text())
        state = subprocess.run(["ps", "-o", "stat=", "-p", str(pid)],
                               capture_output=True, text=True).stdout.strip()
        self.assertIn(state[:1], ("", "Z"))


@unittest.skipUnless(shutil.which("cargo"), "requires Cargo")
class RepairCompilerIsolation(unittest.TestCase):
    def test_repair_does_not_delegate_to_inherited_compiler_wrappers(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            (root / "Cargo.toml").write_text(
                '[package]\nname = "fixture"\nversion = "0.1.0"\nedition = "2024"\n[workspace]\n'
            )
            (root / "src").mkdir()
            (root / "src/main.rs").write_text('fn main() { println!("repaired"); }\n')
            wrapper = root / "wrapper"
            wrapper.write_text('#!/bin/sh\ntouch wrapper-called\nexec "$@"\n')
            wrapper.chmod(0o700)
            (root / ".cargo").mkdir()
            (root / ".cargo/config.toml").write_text(
                '[build]\nrustc-wrapper = "./wrapper"\n'
            )
            env = dict(os.environ, CARGO_NET_OFFLINE="true", RUSTC_WORKSPACE_WRAPPER=str(wrapper))
            env.pop("RUSTC_WRAPPER", None)
            subprocess.run(
                [sys.executable, Path(__file__).with_name("repair_build.py").resolve(),
                 "--workspace", root, "--journal", root, "--reserve-gib", "1", "-p", "fixture"],
                cwd=root, env=env, check=True,
            )
            self.assertFalse((root / "wrapper-called").exists())
            binary = root / "target/debug/fixture"
            self.assertEqual(subprocess.check_output([binary], text=True), "repaired\n")
