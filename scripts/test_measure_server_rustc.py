#!/usr/bin/env python3
"""Checks for measure-server-rustc.py against a made-up /proc."""

import contextlib
import importlib.util
import io
import pathlib
import sys
import tempfile
import unittest

SCRIPT = pathlib.Path(__file__).with_name("measure-server-rustc.py")
SPEC = importlib.util.spec_from_file_location("measure_server_rustc", SCRIPT)
measure = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(measure)


class MeasureTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.proc = pathlib.Path(directory.name)
        (self.proc / "meminfo").write_text("MemTotal: 16000 kB\nMemAvailable:   900 kB\nSwapFree:  800 kB\n")
        self.process(10, ["/toolchain/bin/rustc", "--crate-name", "aidash_server", "--test"], 7000)
        self.process(11, ["/toolchain/bin/rustc", "--crate-name", "aidash_domain"], 5000)
        self.process(12, ["cargo-llvm-cov", "rustc", "--crate-name", "aidash_server"], 100)

    def test_reports_clippy_which_replaces_the_compiler(self):
        self.process(13, ["/toolchain/bin/clippy-driver", "rustc", "--crate-name", "aidash_server"], 6000)
        _, output = self.run_command("import time; time.sleep(0.5)")
        self.assertIn("pid=13 peak_rss_kib=6000 ", output)

    def process(self, pid, argv, peak):
        entry = self.proc / str(pid)
        entry.mkdir()
        (entry / "cmdline").write_bytes("\0".join([*argv, ""]).encode())
        (entry / "status").write_text(f"Name:\trustc\nVmHWM:\t    {peak} kB\nVmSwap:\t    300 kB\n")

    def run_command(self, code, proc=None):
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            status = measure.main([sys.executable, "-c", code], proc or self.proc, interval=0.1)
        return status, output.getvalue()

    def test_reports_only_the_server_compiler_and_keeps_the_exit_status(self):
        status, output = self.run_command("import time; time.sleep(0.5); raise SystemExit(7)")
        self.assertEqual(status, 7)
        self.assertIn(
            "aidash_server rustc pid=10 peak_rss_kib=7000 swapped_kib=300 available_kib=900 swap_free_kib=800\n",
            output,
        )
        self.assertTrue(output.endswith("aidash_server rustc pid=10 highest_peak_rss_kib=7000\n"))
        self.assertNotIn("pid=11", output)
        self.assertNotIn("pid=12", output)

    def test_a_killed_command_reports_the_shell_status_of_its_signal(self):
        status, _ = self.run_command("import os; os.kill(os.getpid(), 9)")
        self.assertEqual(status, 137)

    def test_a_failed_reading_does_not_end_the_command(self):
        (self.proc / "meminfo").unlink()
        with contextlib.redirect_stderr(io.StringIO()) as errors:
            status, _ = self.run_command("import time; time.sleep(0.3); raise SystemExit(5)")
        self.assertEqual(status, 5)
        self.assertIn("could not read the compiler's memory", errors.getvalue())

    def test_without_proc_the_command_only_runs(self):
        status, output = self.run_command("import time; time.sleep(0.3)", self.proc / "missing")
        self.assertEqual((status, output), (0, ""))


if __name__ == "__main__":
    unittest.main()
