"""Verify partitioned execution, shared server builds, and cross-crate coverage (ADR 0263)."""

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
    def test_workspace_inventory_maps_consolidated_targets_without_server_bins(self):
        metadata = json.loads(subprocess.check_output(
            ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=ROOT,
        ))
        inv = PARTITIONS.inventory(metadata, ROOT)
        self.assertEqual(
            [item["target"] for item in inv["server-unit"]],
            ["aidash_server"],
        )
        self.assertEqual(
            sorted(item["target"] for item in inv["identity"]),
            ["authority_changes", "identity", "provider_credentials"],
        )
        self.assertEqual(
            sorted(item["target"] for item in inv["execution"]),
            ["execution", "execution_pods", "page_reading"],
        )
        for part, expected in (
            ("persistence", ["persistence"]),
            ("collaboration", ["collaboration"]),
            ("federation", ["federation"]),
            ("knowledge-marketplace", ["knowledge_marketplace"]),
        ):
            self.assertEqual([item["target"] for item in inv[part]], expected)
        foundation_args = PARTITIONS.command_arguments(metadata, inv, "foundation", coverage=True)
        self.assertIn("--exclude", foundation_args)
        self.assertIn("aidash-server", foundation_args)
        self.assertIn("aidash-server-test-support", foundation_args)

    def test_optional_serial_prefixes_run_alone_without_hiding_failures(self):
        with tempfile.TemporaryDirectory() as temporary:
            binary = Path(temporary) / "collaboration-1234"
            binary.write_text("""#!/usr/bin/env python3
import os, sys
if "--list" in sys.argv:
    for case in [
        "after", "before", "node_handoff_team::case_1", "node_handoff_team::case_2",
        "topology::a_named_node_seat_runs_the_receivers_visible_agent",
    ]:
        print(f"conducted_scenarios::scenarios::{case}: test")
else:
    assert sys.argv[1] == "--exact"
    print(os.environ["RUST_TEST_THREADS"], *sys.argv[2:])
    if "conducted_scenarios::scenarios::node_handoff_team::case_1" in sys.argv or "conducted_scenarios::scenarios::before" in sys.argv:
        sys.exit(101)
""")
            binary.chmod(0o755)
            prefixes = (
                "conducted_scenarios::scenarios::node_handoff_,"
                "conducted_scenarios::scenarios::topology::a_named_node_seat_runs_the_receivers_visible_agent"
            )
            for shard, ordinary in (("1", "after"), ("2", "before")):
                completed = subprocess.run(
                    ["python3", ROOT / "scripts/rust-test-shard.py", binary],
                    env={
                        **os.environ,
                        "RUST_TEST_THREADS": "4",
                        "AIDASH_RUST_TEST_SHARD": shard,
                        "AIDASH_SERIAL_TEST_PREFIXES": prefixes,
                    },
                    text=True, capture_output=True, check=False,
                )
                self.assertEqual(completed.returncode, 101, completed.stderr)
                peers = f"1 conducted_scenarios::scenarios::node_handoff_team::case_{shard}"
                if shard == "1":
                    peers += " conducted_scenarios::scenarios::topology::a_named_node_seat_runs_the_receivers_visible_agent"
                self.assertEqual(completed.stdout.splitlines()[1:], [
                    peers,
                    f"4 conducted_scenarios::scenarios::{ordinary}",
                ])

    def test_server_partition_records_dependency_hits_and_shared_server_archives(self):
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
[lib]
name = "aidash_server"
[[bin]]
name = "aidash"
path = "src/bin/aidash.rs"
[[bin]]
name = "manage"
path = "src/bin/manage.rs"
[dependencies]
aidash-domain = { path = "../business" }
[[test]]
name = "identity"
path = "tests/identity.rs"
[[test]]
name = "provider_credentials"
path = "src/apps/identity/tests/provider_credentials.rs"
""",
                "server/src/bin/aidash.rs": 'fn main() { println!("aidash"); }\n',
                "server/src/bin/manage.rs": 'fn main() { println!("manage"); }\n',
                "server/src/lib.rs": """pub fn permitted(value: u8) -> bool { aidash_domain::permitted(value) }
#[cfg(test)]
mod tests {
    #[test]
    fn unit_smoke() { assert!(super::permitted(7)); }
}
""",
                "server/src/apps/identity/tests/provider_credentials.rs": 'include!("../../../../tests/identity.rs");\n',
                "server/tests/identity.rs": """fn record(name: &str) {
    assert!(std::process::Command::new(env!("CARGO_BIN_EXE_aidash"))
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
            for target in ("execution", "persistence", "collaboration", "federation", "knowledge_marketplace"):
                source = f"tests/{target}.rs"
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
                RUST_TEST_THREADS="4",
                AIDASH_SHARD_TRACE=str(root / "unsharded.log"),
            )
            subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=root, env=env, check=True, capture_output=True)
            metadata = json.loads(subprocess.check_output(
                ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=root, env=env,
            ))
            inventory = PARTITIONS.inventory(metadata, root)
            reports = {}
            for mode in (False, True):
                report = root / ("workspace.lcov" if mode else "package.lcov")
                arguments = PARTITIONS.command_arguments(metadata, inventory, "identity", coverage=mode)
                completed = subprocess.run(
                    ["cargo", "llvm-cov", "--locked", *arguments, "--lcov", "--output-path", str(report)],
                    cwd=root, env=env, capture_output=True, text=True, timeout=120,
                )
                self.assertEqual(completed.returncode, 0, completed.stdout + completed.stderr)
                reports[mode] = report.read_text()
            dependency = "business/src/lib.rs"
            old_records = [record for record in reports[False].split("end_of_record") if dependency in record]
            new_records = [record for record in reports[True].split("end_of_record") if dependency in record]
            self.assertEqual(old_records, [])
            self.assertEqual(len(new_records), 1)
            hits = [int(line.split(",")[1]) for line in new_records[0].splitlines() if line.startswith("DA:")]
            self.assertTrue(hits)
            self.assertTrue(all(count > 0 for count in hits))

            # Verify shared server build -> pack-partition -> shard run-archive flow.
            scripts = root / "scripts"
            scripts.mkdir()
            for name in ("test-rust.sh", "rust-test-partitions.py", "rust-test-shard.py", "rust-test-archive.py"):
                shutil.copy(ROOT / "scripts" / name, scripts)
            postgres = scripts / "build-test-postgres.sh"
            postgres.write_text("#!/bin/sh\nexit 0\n")
            postgres.chmod(0o755)
            env.pop("CARGO_BUILD_BUILD_DIR")
            shared = root / "shared"
            env["AIDASH_COVERAGE_TARGET_DIR"] = str(shared)
            env["CARGO_TARGET_DIR"] = str(shared)
            env["CARGO_BUILD_BUILD_DIR"] = str(shared)
            cov_env_sh = subprocess.check_output(["cargo", "llvm-cov", "show-env", "--sh"], cwd=root, env=env, text=True)
            cov_env_json = subprocess.check_output(
                ["bash", "-c", f'{cov_env_sh}\npython3 -c "import json, os; print(json.dumps(dict(os.environ)))"'],
                cwd=root, env=env, text=True,
            )
            build_env = json.loads(cov_env_json)
            index_file = root / "server-index.json"
            subprocess.run(
                ["python3", scripts / "rust-test-archive.py", "build-server-shared", str(index_file)],
                cwd=root, env=build_env, check=True,
            )
            subprocess.run(
                ["python3", scripts / "rust-test-archive.py", "pack-partition", str(index_file), "identity", str(root / "rust-tests-identity.tar.gz")],
                cwd=root, env=build_env, check=True,
            )
            executed = []
            for shard in PARTITIONS.SHARDS:
                shutil.rmtree(shared)
                trace = root / f"shared-{shard}.log"
                run_env = {**env, "AIDASH_SHARD_TRACE": str(trace), "GITHUB_RUN_ATTEMPT": "1"}
                subprocess.run(
                    [scripts / "test-rust.sh", "--coverage", "--partition", "identity", "--run-archive", "--shard", str(shard)],
                    cwd=root, env=run_env, check=True,
                )
                executed.append(trace.read_text().splitlines())
                report = root / "coverage" / f"rust-identity-{shard}.lcov"
                records = [r for r in report.read_text().split("end_of_record") if dependency in r]
                self.assertEqual(len(records), 1)
            cases = ["authorization", "authorization_extended", "parameterized::case_1", "parameterized::case_2"]
            self.assertCountEqual(executed[0] + executed[1], [
                f"{target} 4 {case}"
                for target in ("identity", "provider_credentials")
                for case in cases
            ])
            self.assertTrue(set(executed[0]).isdisjoint(executed[1]))


if __name__ == "__main__":
    unittest.main()
