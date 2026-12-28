#!/usr/bin/env python3
"""Checks for measure-server-rustc.py against a made-up /proc."""

import contextlib
import importlib.util
import io
import os
import pathlib
import subprocess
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

    def compile(self, *arguments, compiler="rustc", wrapper=False, crash=False, **environment):
        """Run ci-rustc/rustc over a made-up compiler and return its status and what each run received."""
        directory = self.proc / "bin"
        directory.mkdir(exist_ok=True)
        real, log = directory / compiler, directory / "log"
        real.write_text(
            f'#!/bin/sh\necho "bootstrap=${{RUSTC_BOOTSTRAP:-}} $*" >> "{log}"\n'
            f'case "$*" in *-Zthreads*) exit {101 if crash else 0};; *) exit 0;; esac\n'
        )
        real.chmod(0o755)
        log.write_text("")
        completed = subprocess.run(
            [measure.CI_RUSTC, *([real] if wrapper else []), *arguments], capture_output=True, text=True,
            env={"PATH": f"{directory}:{os.environ['PATH']}", **environment},
        )
        return completed.returncode, log.read_text().splitlines()

    def test_only_this_repositorys_crates_compile_with_front_end_threads(self):
        server = ["--crate-name", "aidash_server", "src/lib.rs"]
        threaded = "bootstrap=1 --crate-name aidash_server src/lib.rs -Zthreads=4"
        self.assertEqual(self.compile(*server), (0, [threaded]))
        self.assertEqual(self.compile(*server, compiler="clippy-driver", wrapper=True), (0, [threaded]))
        self.assertEqual(self.compile("--crate-name", "serde"), (0, ["bootstrap= --crate-name serde"]))
        self.assertEqual(self.compile("-vV"), (0, ["bootstrap= -vV"]))
        self.assertEqual(
            self.compile("--crate-name", "identity", CARGO_PRIMARY_PACKAGE="1"),
            (0, ["bootstrap=1 --crate-name identity -Zthreads=4"]),
        )

    def test_a_crashed_compiler_runs_again_with_one_thread(self):
        self.assertEqual(
            self.compile("--crate-name", "aidash_server", crash=True),
            (0, ["bootstrap=1 --crate-name aidash_server -Zthreads=4", "bootstrap= --crate-name aidash_server"]),
        )

    def test_clippy_reaches_the_compiler_script_through_a_wrapper(self):
        script = str(measure.CI_RUSTC)
        every = {"RUSTC": script, "CARGO_PROFILE_DEV_CODEGEN_UNITS": "64"}
        self.assertEqual(measure.compiler_environment(["cargo", "test"]), every)
        self.assertEqual(measure.compiler_environment(["cargo", "clippy"]), {**every, "RUSTC_WRAPPER": script})


if __name__ == "__main__":
    unittest.main()
