"""Verify partitioned execution and coverage of shared production dependencies."""

import importlib.util
import json
import os
import shutil
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location(
    "rust_test_partitions", Path(__file__).with_name("rust-test-partitions.py")
)
PARTITIONS = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PARTITIONS)


class RustPartitionCoverageTests(unittest.TestCase):
    def test_local_server_filter_uses_the_ci_profile_and_propagates_failures(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            scripts = root / "scripts"
            scripts.mkdir()
            runner = scripts / "test-rust.sh"
            shutil.copy(ROOT / "scripts" / runner.name, runner)
            postgres = scripts / "build-test-postgres.sh"
            postgres.write_text("#!/bin/sh\nexit 0\n")
            postgres.chmod(0o755)
            cargo = root / "cargo"
            cargo.write_text("""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
profile = Path(os.environ["AIDASH_CAPABILITY_PROFILE"])
print(json.dumps([sys.argv[1:], str(profile), json.loads(profile.read_text()),
                  os.environ["RUST_MIN_STACK"], os.environ["RUST_TEST_THREADS"],
                  os.environ["AIDASH_WORKER_SPOOL_DIR"]]))
sys.exit(101)
""")
            cargo.chmod(0o755)
            env = {"PATH": f"{root}:{os.environ['PATH']}", "TMPDIR": temporary}
            command = [runner, "--partition", "server-unit", "--filter", "contention::"]
            result = subprocess.run(command, env=env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 101, result.stderr)
            args, path, profile, stack, threads, spool = json.loads(result.stdout.splitlines()[-1])
            self.assertEqual(args, ["test", "--locked", "-p", "aidash-server", "--lib", "--", "contention::"])
            self.assertTrue(profile["admission"])
            self.assertEqual(Path(profile["storage"]).parent, Path(path).parent)
            self.assertEqual((stack, threads), ("8388608", "2"))
            self.assertFalse(Path(path).exists())
            self.assertFalse(Path(spool).exists())

            # A caller-supplied profile and spool remain the caller's property.
            custom = root / "custom.json"
            custom.write_text('{"admission": false}')
            env.update(AIDASH_CAPABILITY_PROFILE=str(custom), AIDASH_WORKER_SPOOL_DIR=temporary,
                       RUST_MIN_STACK="67108864", RUST_TEST_THREADS="1")
            result = subprocess.run(command, env=env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 101, result.stderr)
            self.assertEqual(json.loads(result.stdout.splitlines()[-1])[1:],
                             [str(custom), {"admission": False}, "67108864", "1", temporary])
            self.assertTrue(custom.exists())

            for flags in (["--coverage"], ["--build-archive"], ["--shard", "1"],
                          ["--partition", "identity"], ["--filter", "--ignored"]):
                with self.subTest(flags=flags):
                    result = subprocess.run([*command, *flags], env=env, capture_output=True)
                    self.assertEqual(result.returncode, 2, result.stderr)

    def test_peer_handoffs_run_alone_without_hiding_a_failure_or_skipping_other_cases(self):
        with tempfile.TemporaryDirectory() as temporary:
            binary = Path(temporary) / "conducted_scenarios-1234"
            binary.write_text("""#!/usr/bin/env python3
import os, sys
if "--list" in sys.argv:
    for case in [
        "after", "before", "node_handoff_team::case_1", "node_handoff_team::case_2",
        "topology::a_named_node_seat_runs_the_receivers_visible_agent",
    ]:
        print(f"scenarios::{case}: test")
else:
    assert sys.argv[1] == "--exact"
    print(os.environ["RUST_TEST_THREADS"], *sys.argv[2:])
    if "scenarios::node_handoff_team::case_1" in sys.argv or "scenarios::before" in sys.argv:
        sys.exit(101)
""")
            binary.chmod(0o755)
            for shard, ordinary in (("1", "after"), ("2", "before")):
                completed = subprocess.run(
                    ["python3", ROOT / "scripts/rust-test-shard.py", binary],
                    env={**os.environ, "RUST_TEST_THREADS": "2", "AIDASH_RUST_TEST_SHARD": shard},
                    text=True, capture_output=True, check=False,
                )
                self.assertEqual(completed.returncode, 101, completed.stderr)
                peers = f"1 scenarios::node_handoff_team::case_{shard}"
                if shard == "1":
                    peers += " scenarios::topology::a_named_node_seat_runs_the_receivers_visible_agent"
                self.assertEqual(completed.stdout.splitlines()[1:], [
                    peers,
                    f"2 scenarios::{ordinary}",
                ])

    def test_server_partition_records_dependency_hits_without_running_its_tests(self):
        # Arrange: the server exercises both branches of a production dependency.
        with tempfile.TemporaryDirectory(prefix="aidash-coverage-contract-", dir="/tmp") as temporary:
            root = Path(temporary).resolve() / "fixture with spaces"
            root.mkdir()
            shutil.copy(ROOT / "rust-toolchain.toml", root)
            sources = {
                "Cargo.toml": '[workspace]\nmembers = ["business", "server"]\nresolver = "3"\n',
                "business/Cargo.toml": '[package]\nname = "aidash-domain"\nversion = "0.0.0"\nedition = "2024"\n',
                "business/src/lib.rs": """pub fn permitted(value: u8) -> bool {
    if value == 7 {
        true
    } else {
        false
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn must_remain_in_the_foundation_partition() {
        panic!("a server partition must not execute dependency unit tests");
    }
}
""",
                "server/Cargo.toml": """[package]
name = "aidash-server"
version = "0.0.0"
edition = "2024"
[dependencies]
aidash-domain = { path = "../business" }
[[test]]
name = "authorization"
path = "src/apps/identity/tests/authorization.rs"
[[test]]
name = "scoped_remote_execution"
path = "src/apps/identity/tests/scoped_remote_execution.rs"
""",
                "server/src/main.rs": 'fn main() { println!("ready"); }\n',
                "server/src/lib.rs": "pub fn permitted(value: u8) -> bool { aidash_domain::permitted(value) }\n",
                "server/src/apps/identity/tests/scoped_remote_execution.rs": 'include!("authorization.rs");\n',
                "server/src/apps/identity/tests/authorization.rs": """fn record(name: &str) {
    assert!(std::process::Command::new(env!("CARGO_BIN_EXE_aidash-server"))
        .status().unwrap().success());
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().create(true).append(true)
        .open(std::env::var("AIDASH_SHARD_TRACE").unwrap()).unwrap();
    let target = env!("CARGO_CRATE_NAME");
    let threads = std::env::var("RUST_TEST_THREADS").unwrap();
    file.write_all(format!("{target} {threads} {name}\\n").as_bytes()).unwrap();
}
#[test]
fn authorization() {
    record("authorization");
    assert!(aidash_server::permitted(7));
}
#[test]
fn authorization_extended() {
    record("authorization_extended");
    assert!(!aidash_server::permitted(0));
}
mod parameterized {
    #[test]
    fn case_1() {
        super::record("parameterized::case_1");
        assert!(aidash_server::permitted(7));
    }
    #[test]
    fn case_2() {
        super::record("parameterized::case_2");
        assert!(!aidash_server::permitted(1));
    }
}
#[test]
#[ignore]
fn subprocess_helper() { panic!("ignored helpers must remain ignored"); }
""",
            }
            # Keep the real inventory contract: all eight partitions are nonempty.
            # These targets are not selected by the identity partition under test.
            for app, target in (
                ("execution", "worker"),
                ("execution", "migrations"),
                ("workspaces", "collaboration"),
                ("federation", "federation"),
                ("knowledge", "knowledge"),
            ):
                source = f"src/apps/{app}/tests/{target}.rs"
                sources["server/Cargo.toml"] += (
                    f'\n[[test]]\nname = "{target}"\npath = "{source}"\n'
                )
                sources[f"server/{source}"] = (
                    '#[test]\nfn must_remain_in_its_own_partition() {\n'
                    '    panic!("an identity partition must not execute unrelated targets");\n'
                    '}\n'
                )
            for name, contents in sources.items():
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(contents)
            env = os.environ.copy()
            env.update(
                CARGO_TARGET_DIR=str(root / "target"),
                CARGO_BUILD_BUILD_DIR=str(root / "build"),
                CARGO_INCREMENTAL="0",
                RUSTC_WRAPPER="",
                RUST_TEST_THREADS="2",
                AIDASH_SHARD_TRACE=str(root / "unsharded.log"),
            )
            subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=root, env=env, check=True, capture_output=True)
            metadata = json.loads(subprocess.check_output(
                ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=root, env=env,
            ))
            inventory = PARTITIONS.inventory(metadata, root)
            reports = {}
            # Act: compare identical source and test inputs with the old and new selection.
            for mode in (False, True):
                report = root / ("workspace.lcov" if mode else "package.lcov")
                arguments = PARTITIONS.command_arguments(metadata, inventory, "identity", coverage=mode)
                completed = subprocess.run(
                    ["cargo", "llvm-cov", "--locked", *arguments, "--lcov", "--output-path", str(report)],
                    cwd=root, env=env, capture_output=True, text=True, timeout=120,
                )
                self.assertEqual(completed.returncode, 0, completed.stdout + completed.stderr)
                reports[mode] = report.read_text()
            # Assert: the dependency was omitted before and now has actual execution hits.
            dependency = "business/src/lib.rs"
            old_records = [record for record in reports[False].split("end_of_record") if dependency in record]
            new_records = [record for record in reports[True].split("end_of_record") if dependency in record]
            self.assertEqual(old_records, [])
            self.assertEqual(len(new_records), 1)
            hits = [int(line.split(",")[1]) for line in new_records[0].splitlines() if line.startswith("DA:")]
            self.assertTrue(hits)
            self.assertTrue(all(count > 0 for count in hits))

            # Act: use the real Cargo runner and coverage collector for both shards.
            # The runner path has no spaces; the script and fixture paths may have them.
            runner = Path(temporary) / "runner"
            runner.write_text('#!/bin/sh\nexec python3 "$AIDASH_RUST_TEST_SHARD_RUNNER" "$@"\n')
            runner.chmod(0o755)
            host = subprocess.check_output(["rustc", "-vV"], text=True)
            host = next(line.removeprefix("host: ") for line in host.splitlines() if line.startswith("host: "))
            key = f"CARGO_TARGET_{host.upper().replace('-', '_')}_RUNNER"
            env[key] = str(runner)
            env["AIDASH_RUST_TEST_SHARD_RUNNER"] = str(ROOT / "scripts/rust-test-shard.py")
            executed = []
            shard_hits = []
            for shard in PARTITIONS.SHARDS:
                env["AIDASH_RUST_TEST_SHARD"] = str(shard)
                trace = root / f"trace-{shard}.log"
                env["AIDASH_SHARD_TRACE"] = str(trace)
                report = root / f"shard-{shard}.lcov"
                completed = subprocess.run(
                    ["cargo", "llvm-cov", "--locked", *arguments, "--lcov", "--output-path", str(report)],
                    cwd=root, env=env, capture_output=True, text=True, timeout=120,
                )
                self.assertEqual(completed.returncode, 0, completed.stdout + completed.stderr)
                executed.append(trace.read_text().splitlines())
                records = [record for record in report.read_text().split("end_of_record") if dependency in record]
                self.assertEqual(len(records), 1)
                shard_hits.append({line.split(",")[0]: int(line.split(",")[1])
                                   for line in records[0].splitlines() if line.startswith("DA:")})
            # Assert: actual execution covers every ordinary case once, including
            # prefix-overlapping names and parameterized identities. Both reports
            # retain the exercised dependency; its panic unit test stays excluded.
            cases = ["authorization", "authorization_extended", "parameterized::case_1", "parameterized::case_2"]
            self.assertCountEqual(executed[0] + executed[1], [
                f"{target} {threads} {case}"
                for target, threads in (("authorization", 2), ("scoped_remote_execution", 1))
                for case in cases
            ])
            self.assertTrue(set(executed[0]).isdisjoint(executed[1]))
            self.assertTrue(all(shard_hits[0][line] + shard_hits[1][line] > 0 for line in shard_hits[0]))

            # Recreate a fresh checkout's target for each consumer of one build.
            scripts = root / "scripts"
            scripts.mkdir()
            for name in ("test-rust.sh", "rust-test-partitions.py", "rust-test-shard.py", "rust-test-archive.py"):
                shutil.copy(ROOT / "scripts" / name, scripts)
            # This fixture has no database dependency.
            postgres = scripts / "build-test-postgres.sh"
            postgres.write_text("#!/bin/sh\nexit 0\n")
            postgres.chmod(0o755)
            env.pop(key)
            env.pop("CARGO_BUILD_BUILD_DIR")
            shared = root / "shared"
            env["AIDASH_COVERAGE_TARGET_DIR"] = str(shared)
            command = [scripts / "test-rust.sh", "--coverage", "--partition", "identity"]
            subprocess.run([*command, "--build-archive", "--clean-test-binaries"], cwd=root, env=env, check=True)
            # --clean-test-binaries removes linked test executables while keeping shared rlibs cached.
            self.assertTrue(list((shared / "debug" / "deps").glob("libaidash_server*.rlib")))
            for attempt, shard in [(1, n) for n in PARTITIONS.SHARDS] + [(2, 1)]:
                env["GITHUB_RUN_ATTEMPT"] = str(attempt)
                if attempt == 2:
                    (root / "rust-tests-identity.tar.gz").unlink()
                    (root / "coverage" / "rust-identity-1.lcov").unlink()
                shutil.rmtree(shared)
                trace = root / f"shared-{attempt}-{shard}.log"
                env["AIDASH_SHARD_TRACE"] = str(trace)
                subprocess.run([*command, "--run-archive", "--shard", str(shard)],
                               cwd=root, env=env, check=True)
                self.assertCountEqual(trace.read_text().splitlines(), executed[shard - 1])
                report = root / "coverage" / f"rust-identity-{shard}.lcov"
                records = [r for r in report.read_text().split("end_of_record") if dependency in r]
                self.assertEqual(len(records), 1)
                self.assertEqual({line.split(",")[0]: int(line.split(",")[1])
                                  for line in records[0].splitlines() if line.startswith("DA:")},
                                 shard_hits[shard - 1])

            # Plain (uninstrumented) shared archive mode for partial-partition PRs (ADR 0264).
            plain_shared = root / "plain-shared"
            env["AIDASH_ARCHIVE_TARGET_DIR"] = str(plain_shared)
            env["GITHUB_RUN_ATTEMPT"] = "1"
            (root / "rust-tests-identity.tar.gz").unlink(missing_ok=True)
            plain_cmd = [scripts / "test-rust.sh", "--partition", "identity"]
            subprocess.run([*plain_cmd, "--build-archive", "--clean-test-binaries"], cwd=root, env=env, check=True)
            self.assertTrue(list((plain_shared / "debug" / "deps").glob("libaidash_server*.rlib")))
            for shard in PARTITIONS.SHARDS:
                shutil.rmtree(plain_shared)
                trace = root / f"plain-{shard}.log"
                env["AIDASH_SHARD_TRACE"] = str(trace)
                subprocess.run([*plain_cmd, "--run-archive", "--shard", str(shard)],
                               cwd=root, env=env, check=True)
                self.assertCountEqual(trace.read_text().splitlines(), executed[shard - 1])


if __name__ == "__main__":
    unittest.main()
