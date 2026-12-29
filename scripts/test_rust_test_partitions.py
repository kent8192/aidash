"""Verify partitioned execution, shared server builds, and cross-crate coverage (ADR 0269)."""

import hashlib
import importlib.util
import json
import os
import re
import shutil
from pathlib import Path
import subprocess
import sys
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
            self.assertEqual(args, ["test", "--locked", "--no-fail-fast", "-p", "aidash-server", "--lib", "--", "contention::"])
            self.assertTrue(profile["admission"])
            self.assertEqual(Path(profile["storage"]).parent, Path(path).parent)
            self.assertEqual((stack, threads), ("33554432", "4"))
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

    def test_manifest_test_partitions_maps_consolidated_modules_and_cross_app_consumers(self):
        PARTITIONS._reverse_server_app_consumers.cache_clear()
        mapped = PARTITIONS.manifest_test_partitions(ROOT)
        consolidated_entrypoints = [p for p in mapped if p.startswith("server/tests/")]
        app_targets = [p for p in mapped if p.startswith("server/src/apps/")]
        self.assertEqual(len(consolidated_entrypoints), 6)
        self.assertEqual(len(app_targets), 92)
        self.assertEqual(len(mapped), 98)
        self.assertEqual(mapped["server/tests/identity.rs"], {"identity"})
        self.assertEqual(mapped["server/tests/persistence.rs"], {"persistence"})
        self.assertEqual(
            mapped["server/src/apps/identity/tests/plan_connections.rs"],
            {"identity"},
        )
        self.assertEqual(
            mapped["server/src/apps/execution/tests/startup_suite.rs"],
            {"persistence"},
        )
        self.assertEqual(
            mapped["server/src/apps/execution/tests/endpoint_suite.rs"],
            {"execution"},
        )
        self.assertEqual(
            mapped["server/src/apps/operations/tests/orchestration.rs"],
            {"execution"},
        )
        self.assertEqual(
            mapped["server/src/apps/identity/tests/provider_credentials.rs"],
            {"identity"},
        )

        # Cross-app #[path] consumers resolve from identity -> execution startup_suite -> persistence.
        cross_consumers = PARTITIONS.transitive_server_app_consumers(
            "server/src/apps/identity/tests/deployment.rs", ROOT
        )
        self.assertIn("server/src/apps/execution/tests/startup_suite.rs", cross_consumers)
        consumer_partitions = set().union(*(mapped[c] for c in cross_consumers if c in mapped))
        self.assertIn("persistence", consumer_partitions)

        # Intra-app #[path] consumers resolve database_roles.rs -> startup_suite.rs -> persistence.
        role_consumers = PARTITIONS.transitive_server_app_consumers(
            "server/src/apps/execution/tests/database_roles.rs", ROOT
        )
        self.assertIn("server/src/apps/execution/tests/startup_suite.rs", role_consumers)

        # Mis-partitioned consolidated module must fail closed.
        with tempfile.TemporaryDirectory() as temporary:
            bad_root = Path(temporary)
            (bad_root / "server/tests").mkdir(parents=True)
            (bad_root / "server/src/apps/execution/tests").mkdir(parents=True)
            (bad_root / "server/Cargo.toml").write_text(
                '[package]\nname = "aidash-server"\nautotests = false\n'
                '[[test]]\nname = "execution"\npath = "tests/execution.rs"\n'
            )
            (bad_root / "server/src/apps/execution/tests/migrations.rs").write_text("// persistence\n")
            (bad_root / "server/tests/execution.rs").write_text(
                '#[path = "../src/apps/execution/tests/migrations.rs"]\nmod migrations;\n'
            )
            with self.assertRaisesRegex(ValueError, "belongs in persistence, not execution"):
                PARTITIONS.manifest_test_partitions(bad_root)

    def test_restore_rust_partition_verifies_sha_and_checksums_and_guards_fallback(self):
        script = ROOT / "scripts/restore-rust-partition.sh"
        head_sha = subprocess.check_output(
            ["git", "rev-parse", "HEAD"], cwd=ROOT, text=True
        ).strip()

        with tempfile.TemporaryDirectory() as temporary:
            temp = Path(temporary)
            work = temp / "work"
            work.mkdir()
            cargo_home = temp / "cargo-home"
            gh_env = temp / "github.env"

            def prepare_download(name: str, *, sha: str = head_sha, corrupt: bool = False, omit: str | None = None):
                dl = temp / name
                dl.mkdir()
                archive = dl / "rust-tests-identity.tar.gz"
                tool = dl / "cargo-llvm-cov"
                archive.write_bytes(b"valid-archive-payload")
                tool.write_bytes(b"#!/bin/sh\nexit 0\n")
                manifest_lines = []
                for item in (archive, tool):
                    digest = hashlib.sha256(item.read_bytes()).hexdigest()
                    manifest_lines.append(f"{digest}  {item.name}")
                (dl / "rust-tests-identity.sha256").write_text("\n".join(manifest_lines) + "\n")
                (dl / "BUILD_SHA").write_text(sha + "\n")
                if corrupt:
                    archive.write_bytes(b"corrupted-payload")
                if omit:
                    (dl / omit).unlink()
                return dl

            # 1. Valid download verifies digest, installs tool, moves archive, forbids rebuild.
            valid_dl = prepare_download("valid")
            gh_env.write_text("")
            completed = subprocess.run(
                [str(script), str(valid_dl), "identity", head_sha, "true"],
                cwd=work,
                env={**os.environ, "CARGO_HOME": str(cargo_home), "GITHUB_ENV": str(gh_env)},
                text=True, capture_output=True, check=False,
            )
            self.assertEqual(completed.returncode, 0, completed.stderr)
            self.assertTrue((work / "rust-tests-identity.tar.gz").is_file())
            self.assertTrue((cargo_home / "bin/cargo-llvm-cov").is_file())
            self.assertIn("AIDASH_ALLOW_ARCHIVE_REBUILD=0", gh_env.read_text())

            # 2. Corrupted archive fails closed.
            corrupt_dl = prepare_download("corrupt", corrupt=True)
            bad = subprocess.run(
                [str(script), str(corrupt_dl), "identity", head_sha, "true"],
                cwd=work, text=True, capture_output=True, check=False,
            )
            self.assertNotEqual(bad.returncode, 0)
            self.assertIn("SHA-256 mismatch", bad.stderr)

            # 3. Wrong BUILD_SHA fails closed.
            wrong_sha_dl = prepare_download("wrong-sha", sha="0" * 40)
            wrong = subprocess.run(
                [str(script), str(wrong_sha_dl), "identity", head_sha, "true"],
                cwd=work, text=True, capture_output=True, check=False,
            )
            self.assertNotEqual(wrong.returncode, 0)
            self.assertIn("SHA mismatch", wrong.stderr)

            # 4. Partial download fails closed.
            partial_dl = prepare_download("partial", omit="cargo-llvm-cov")
            partial = subprocess.run(
                [str(script), str(partial_dl), "identity", head_sha, "true"],
                cwd=work, text=True, capture_output=True, check=False,
            )
            self.assertNotEqual(partial.returncode, 0)
            self.assertIn("Incomplete", partial.stderr)

            # 5. Empty directory (expired artifact) permits fallback only when HEAD == expected_sha.
            empty_dl = temp / "empty"
            empty_dl.mkdir()
            gh_env.write_text("")
            fallback = subprocess.run(
                [str(script), str(empty_dl), "identity", head_sha, "false"],
                cwd=ROOT,
                env={**os.environ, "GITHUB_ACTIONS": "false", "GITHUB_ENV": str(gh_env)},
                text=True, capture_output=True, check=False,
            )
            self.assertEqual(fallback.returncode, 0, fallback.stderr)
            self.assertIn("AIDASH_ALLOW_ARCHIVE_REBUILD=1", gh_env.read_text())

            refused = subprocess.run(
                [str(script), str(empty_dl), "identity", "f" * 40, "false"],
                cwd=ROOT,
                env={**os.environ, "GITHUB_ACTIONS": "false"},
                text=True, capture_output=True, check=False,
            )
            self.assertNotEqual(refused.returncode, 0)
            self.assertIn("Refused", refused.stderr)

    @unittest.skipUnless(sys.platform == "linux", "Linux runner virtual-memory limit")
    def test_restore_rust_partition_hashes_large_archive_under_memory_limit(self):
        script = ROOT / "scripts/restore-rust-partition.sh"
        head_sha = "a" * 40
        with tempfile.TemporaryDirectory() as temporary:
            temp = Path(temporary)
            work = temp / "work"
            work.mkdir()
            gh_env = temp / "github.env"
            gh_env.write_text("")

            # A sparse 128 MiB archive is larger than the 64 MiB address-space
            # budget, but can be verified without allocating its entire contents.
            chunk = b"\0" * (1024 * 1024)
            digest = hashlib.sha256()
            for _ in range(128):
                digest.update(chunk)

            for corrupt in (False, True):
                with self.subTest(corrupt=corrupt):
                    dl = temp / f"download-{corrupt}"
                    dl.mkdir()
                    archive = dl / "rust-tests-identity.tar.gz"
                    with archive.open("wb") as f:
                        f.truncate(128 * len(chunk))
                        if corrupt:
                            f.seek(-1, os.SEEK_END)
                            f.write(b"x")
                    (dl / "BUILD_SHA").write_text(head_sha + "\n")
                    (dl / "rust-tests-identity.sha256").write_text(
                        f"{digest.hexdigest()}  {archive.name}\n"
                    )
                    completed = subprocess.run(
                        [
                            "bash", "-c", 'ulimit -v 65536; exec "$@"', "limited-restore",
                            str(script), str(dl), "identity", head_sha, "false",
                        ],
                        cwd=work,
                        env={**os.environ, "GITHUB_ENV": str(gh_env)},
                        text=True, capture_output=True, check=False,
                    )
                    restored = work / archive.name
                    if corrupt:
                        self.assertNotEqual(completed.returncode, 0)
                        self.assertIn("SHA-256 mismatch", completed.stderr)
                        self.assertTrue(archive.is_file())
                        self.assertFalse(restored.exists())
                        self.assertEqual(gh_env.read_text(), "")
                    else:
                        self.assertEqual(completed.returncode, 0, completed.stderr)
                        self.assertEqual(restored.stat().st_size, 128 * len(chunk))
                        self.assertFalse(archive.exists())
                        self.assertIn("AIDASH_ALLOW_ARCHIVE_REBUILD=0", gh_env.read_text())
                        restored.unlink()
                        gh_env.write_text("")

    def test_restore_rust_partition_rejects_invalid_manifest_and_artifact_entries(self):
        script = ROOT / "scripts/restore-rust-partition.sh"
        head_sha = "a" * 40
        with tempfile.TemporaryDirectory() as temporary:
            temp = Path(temporary)
            for case, expected_error in (
                ("missing-checksum", "entries mismatch expected files"),
                ("extra-checksum", "entries mismatch expected files"),
                ("duplicate-checksum", "Duplicate entry"),
                ("malformed-checksum", "Invalid checksum manifest entry"),
                ("symlinked-archive", "Incomplete or symlinked"),
                ("unexpected-file", "Unexpected entry"),
            ):
                with self.subTest(case=case):
                    dl = temp / case
                    dl.mkdir()
                    work = dl / "work"
                    work.mkdir()
                    # Separate download and work directories so extra entries
                    # in the download are not confused with our test scaffolding.
                    download = dl / "artifact"
                    download.mkdir()
                    cargo_home = dl / "cargo"
                    gh_env = dl / "github.env"
                    gh_env.write_text("")
                    archive = download / "rust-tests-identity.tar.gz"
                    tool = download / "cargo-llvm-cov"
                    archive.write_bytes(b"archive")
                    tool.write_bytes(b"#!/bin/sh\nexit 0\n")
                    lines = [
                        f"{hashlib.sha256(item.read_bytes()).hexdigest()}  {item.name}"
                        for item in (archive, tool)
                    ]
                    if case == "missing-checksum":
                        lines.pop()
                    elif case == "extra-checksum":
                        lines.append(f"{'0' * 64}  unexpected")
                    elif case == "duplicate-checksum":
                        lines.append(lines[0])
                    elif case == "malformed-checksum":
                        lines[0] = f"not-a-digest  {archive.name}"
                    elif case == "symlinked-archive":
                        outside = dl / "outside"
                        archive.rename(outside)
                        archive.symlink_to(outside)
                    elif case == "unexpected-file":
                        (download / "unexpected").write_bytes(b"extra")
                    (download / "BUILD_SHA").write_text(head_sha + "\n")
                    (download / "rust-tests-identity.sha256").write_text("\n".join(lines) + "\n")
                    completed = subprocess.run(
                        [str(script), str(download), "identity", head_sha, "true"],
                        cwd=work,
                        env={**os.environ, "CARGO_HOME": str(cargo_home), "GITHUB_ENV": str(gh_env)},
                        text=True, capture_output=True, check=False,
                    )
                    self.assertNotEqual(completed.returncode, 0)
                    self.assertIn(expected_error, completed.stderr)
                    self.assertTrue(archive.exists())
                    self.assertFalse((work / archive.name).exists())
                    self.assertFalse((cargo_home / "bin/cargo-llvm-cov").exists())
                    self.assertEqual(gh_env.read_text(), "")

    def test_build_test_postgres_guards_gha_cache_tokens_and_prebuilt_fast_path(self):
        script = ROOT / "scripts/build-test-postgres.sh"
        with tempfile.TemporaryDirectory() as temporary:
            temp = Path(temporary)
            docker_log = temp / "docker.log"
            stub = temp / "docker"
            stub.write_text(
                "#!/usr/bin/env python3\n"
                "import os, sys\n"
                "with open(os.environ['DOCKER_LOG'], 'a') as fh:\n"
                "    fh.write(' '.join(sys.argv[1:]) + '\\n')\n"
                "if sys.argv[1:3] == ['image', 'inspect']:\n"
                "    sys.exit(0 if os.environ.get('STUB_IMAGE_PRESENT') == '1' else 1)\n"
                "sys.exit(0)\n"
            )
            stub.chmod(0o755)
            base_env = {
                k: v for k, v in os.environ.items()
                if not k.startswith("ACTIONS_") and not k.startswith("AIDASH_")
            }
            base_env["PATH"] = f"{temp}{os.pathsep}{base_env.get('PATH', '')}"
            base_env["DOCKER_LOG"] = str(docker_log)

            # Missing GHA runtime token with AIDASH_DOCKER_GHA_CACHE=1 must fail fast.
            missing_token = subprocess.run(
                [str(script)],
                env={**base_env, "AIDASH_DOCKER_GHA_CACHE": "1"},
                text=True, capture_output=True, check=False,
            )
            self.assertNotEqual(missing_token.returncode, 0)
            self.assertIn("ACTIONS_RUNTIME_TOKEN", missing_token.stderr)
            self.assertFalse(docker_log.exists())

            # Prebuilt fast-path skips building when image is already loaded.
            prebuilt = subprocess.run(
                [str(script)],
                env={**base_env, "AIDASH_TEST_POSTGRES_PREBUILT": "1", "STUB_IMAGE_PRESENT": "1"},
                text=True, capture_output=True, check=False,
            )
            self.assertEqual(prebuilt.returncode, 0, prebuilt.stderr)
            self.assertEqual(
                docker_log.read_text().splitlines(),
                ["image inspect aidash-orm-test-postgres:17-pgvector-0.8.7"],
            )

            # Verified archive path must precede any prebuilt shortcut.
            docker_log.unlink()
            bad_archive = temp / "bad-archive"
            bad_archive.mkdir()
            (bad_archive / "BUILD_SHA").write_text("0" * 40 + "\n")
            (bad_archive / "image.tar.gz").write_bytes(b"corrupt")
            (bad_archive / "SHA256SUMS").write_text(f"{'f' * 64}  image.tar.gz\n")
            head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
            archive_precedence = subprocess.run(
                [str(script)],
                env={
                    **base_env,
                    "GITHUB_SHA": head,
                    "AIDASH_TEST_POSTGRES_ARCHIVE": str(bad_archive),
                    "AIDASH_TEST_POSTGRES_PREBUILT": "1",
                    "STUB_IMAGE_PRESENT": "1",
                },
                text=True, capture_output=True, check=False,
            )
            self.assertNotEqual(archive_precedence.returncode, 0)
            self.assertFalse(docker_log.exists(), "corrupt archive must fail before touching Docker")

    def test_server_partitions_and_capability_runtime_raise_min_stack_budget(self):
        with tempfile.TemporaryDirectory() as temporary:
            temp = Path(temporary)
            scripts = temp / "scripts"
            scripts.mkdir()
            shutil.copy(ROOT / "scripts/test-rust.sh", scripts / "test-rust.sh")
            shutil.copy(
                ROOT / "scripts/test-capability-runtime.sh",
                scripts / "test-capability-runtime.sh",
            )
            (scripts / "build-test-postgres.sh").write_text("#!/bin/sh\nexit 0\n")
            (scripts / "build-test-postgres.sh").chmod(0o755)
            (scripts / "rust-test-partitions.py").write_text("print('--lib')\n")
            stack_out = temp / "stack.txt"
            (scripts / "rust-test-archive.py").write_text(
                "import os, pathlib\n"
                f"pathlib.Path({str(stack_out)!r}).write_text(os.environ['RUST_MIN_STACK'])\n"
            )
            bin_dir = temp / "bin"
            bin_dir.mkdir()
            cargo_stub = bin_dir / "cargo"
            cargo_stub.write_text("#!/bin/sh\nexit 0\n")
            cargo_stub.chmod(0o755)
            base_env = {k: v for k, v in os.environ.items() if k != "RUST_MIN_STACK"}
            base_env["PATH"] = f"{bin_dir}{os.pathsep}{base_env.get('PATH', '')}"

            def observed_stack(*extra_args: str, override: str | None = None) -> str:
                run_env = dict(base_env)
                if override is not None:
                    run_env["RUST_MIN_STACK"] = override
                stack_out.unlink(missing_ok=True)
                completed = subprocess.run(
                    [str(scripts / "test-rust.sh"), *extra_args, "--build-archive"],
                    cwd=temp, env=run_env, text=True, capture_output=True, check=False,
                )
                self.assertEqual(completed.returncode, 0, completed.stderr)
                return stack_out.read_text().strip()

            for partition in PARTITIONS.SERVER_PARTITIONS:
                with self.subTest(mode="coverage", partition=partition):
                    self.assertEqual(
                        observed_stack("--coverage", "--partition", partition),
                        "33554432",
                    )
                with self.subTest(mode="plain", partition=partition):
                    self.assertEqual(
                        observed_stack("--partition", partition),
                        "33554432",
                    )
            self.assertEqual(
                observed_stack("--coverage", "--partition", "foundation"),
                "8388608",
            )
            self.assertEqual(
                observed_stack("--partition", "foundation"),
                "8388608",
            )
            self.assertEqual(
                observed_stack(
                    "--coverage", "--partition", "collaboration", override="67108864"
                ),
                "67108864",
            )

            # Capability runtime script must also set 32 MiB before delegating to python3.
            py_stub = bin_dir / "python3"
            py_stub.write_text(
                f"#!/bin/sh\nprintf '%s' \"$RUST_MIN_STACK\" > {str(stack_out)!r}\nexit 0\n"
            )
            py_stub.chmod(0o755)
            stack_out.unlink(missing_ok=True)
            cap = subprocess.run(
                [str(scripts / "test-capability-runtime.sh"), "--core-capabilities"],
                cwd=temp,
                env={**base_env, "AIDASH_CAPABILITY_PROFILE": "/nonexistent/profile.json"},
                text=True, capture_output=True, check=False,
            )
            self.assertEqual(cap.returncode, 0, cap.stderr)
            self.assertEqual(stack_out.read_text().strip(), "33554432")

    def test_an_extracted_archive_runs_every_binary_after_one_fails(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            target = root / "target"
            target.mkdir()
            for name, status in (("first", 1), ("second", 0)):
                binary = target / name
                binary.write_text(
                    "#!/bin/sh\n"
                    'case " $* " in *" --list "*) echo "works: test"; exit 0;; esac\n'
                    f'echo {name} >> "{root}/ran"\nexit {status}\n'
                )
                binary.chmod(0o755)
            (target / "tests.json").write_text(json.dumps({
                "root": str(root), "target": str(target),
                "tests": [[".", "first"], [".", "second"]],
            }))
            result = subprocess.run(
                [sys.executable, ROOT / "scripts/rust-test-archive.py", "run-extracted"],
                cwd=root, capture_output=True, text=True,
                env={**os.environ, "CARGO_TARGET_DIR": str(target), "AIDASH_RUST_TEST_SHARD": "1",
                     "AIDASH_RUST_TEST_SHARD_COUNT": "2"},
            )
            self.assertEqual((root / "ran").read_text().split(), ["first", "second"])
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("Failed test binaries: first", result.stderr)

    def test_workflows_run_every_test_binary_after_one_fails(self):
        # Selecting one binary with --test or --lib leaves nothing to hide,
        # and --no-run only compiles binaries without executing tests.
        for workflow in sorted((ROOT / ".github/workflows").glob("*.yml")):
            for number, line in enumerate(workflow.read_text().splitlines(), 1):
                command = line.partition("cargo test ")[2]
                if not command or {"--test", "--lib", "--no-run"} & set(command.split()):
                    continue
                self.assertIn("--no-fail-fast", command, f"{workflow.name}:{number}")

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
                        "AIDASH_RUST_TEST_SHARD_COUNT": "2",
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

    def test_every_shard_the_workflow_starts_runs_its_own_part_of_the_tests(self):
        workflow = (ROOT / ".github/workflows/rust-partition.yml").read_text()
        named, listed, default = re.search(
            r"shard: \$\{\{ fromJSON\(inputs\.partition == '(.+?)' && '(.+?)' \|\| '(.+?)'\) \}\}", workflow,
        ).groups()
        tests = {f"module::case_{number}" for number in range(40)}
        with tempfile.TemporaryDirectory(dir="/tmp") as temporary:
            binary = Path(temporary) / "binary"
            binary.write_text(
                "#!/usr/bin/env python3\nimport sys\n"
                f"names = {sorted(tests)!r}\n"
                "print(*[f'{n}: test' for n in names] if '--list' in sys.argv else sys.argv[2:], sep='\\n')\n"
            )
            binary.chmod(0o755)
            for partition in PARTITIONS.PARTITIONS:
                with self.subTest(partition=partition):
                    numbers = json.loads(listed if partition == named else default)
                    self.assertEqual(numbers, list(PARTITIONS.shards(partition)))
                    ran = []
                    for shard in numbers:
                        output = subprocess.check_output(
                            ["python3", ROOT / "scripts/rust-test-shard.py", binary], text=True,
                            env={**os.environ, "AIDASH_RUST_TEST_SHARD": str(shard),
                                 "AIDASH_RUST_TEST_SHARD_COUNT": str(len(numbers))},
                        )
                        ran += output.splitlines()[1:]
                    self.assertCountEqual(ran, tests)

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

            # Independently execute both shards through Cargo's runner and keep
            # exact dependency hit maps for the shared archive consumers.
            runner = Path(temporary) / "runner"
            runner.write_text('#!/bin/sh\nexec python3 "$AIDASH_RUST_TEST_SHARD_RUNNER" "$@"\n')
            runner.chmod(0o755)
            host = subprocess.check_output(["rustc", "-vV"], text=True)
            host = next(line.removeprefix("host: ") for line in host.splitlines() if line.startswith("host: "))
            key = f"CARGO_TARGET_{host.upper().replace('-', '_')}_RUNNER"
            reference_env = {
                **env,
                key: str(runner),
                "AIDASH_RUST_TEST_SHARD_RUNNER": str(ROOT / "scripts/rust-test-shard.py"),
            }

            def dependency_hits(report):
                records = [r for r in report.read_text().split("end_of_record") if dependency in r]
                self.assertEqual(len(records), 1)
                return {
                    int(line.split(",")[0].removeprefix("DA:")): int(line.split(",")[1])
                    for line in records[0].splitlines() if line.startswith("DA:")
                }

            reference_trace = {}
            reference_hits = {}
            for shard in PARTITIONS.shards("identity"):
                trace = root / f"reference-{shard}.log"
                report = root / f"reference-{shard}.lcov"
                run_env = {**reference_env, "AIDASH_RUST_TEST_SHARD": str(shard),
                           "AIDASH_RUST_TEST_SHARD_COUNT": "2", "AIDASH_SHARD_TRACE": str(trace)}
                completed = subprocess.run(
                    ["cargo", "llvm-cov", "--locked", *arguments, "--lcov", "--output-path", str(report)],
                    cwd=root, env=run_env, capture_output=True, text=True, timeout=120,
                )
                self.assertEqual(completed.returncode, 0, completed.stdout + completed.stderr)
                reference_trace[shard] = trace.read_text().splitlines()
                reference_hits[shard] = dependency_hits(report)
                self.assertTrue(reference_hits[shard])
                self.assertTrue(any(count > 0 for count in reference_hits[shard].values()))
            self.assertEqual(reference_hits[1].keys(), reference_hits[2].keys())
            self.assertTrue(all(reference_hits[1][line] + reference_hits[2][line] > 0 for line in reference_hits[1]))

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
            # Trace the actual Cargo invocations: a separate dev-profile build
            # would recompile the server library and replace its test-profile
            # CARGO_BIN_EXE helpers.
            cargo_trace = root / "cargo-invocations.jsonl"
            cargo_wrapper = Path(temporary) / "cargo"
            cargo_wrapper.write_text(r"""#!/usr/bin/env python3
import json, os, sys
with open(os.environ["AIDASH_CARGO_INVOCATIONS"], "a") as out:
    out.write(json.dumps(sys.argv[1:]) + "\n")
os.execv(os.environ["AIDASH_REAL_CARGO"], [os.environ["AIDASH_REAL_CARGO"], *sys.argv[1:]])
""")
            cargo_wrapper.chmod(0o755)
            tracked_env = {
                **build_env,
                "PATH": str(Path(temporary)) + os.pathsep + build_env["PATH"],
                "AIDASH_REAL_CARGO": shutil.which("cargo"),
                "AIDASH_CARGO_INVOCATIONS": str(cargo_trace),
            }
            index_file = root / "server-index.json"
            subprocess.run(
                ["python3", scripts / "rust-test-archive.py", "build-server-shared", str(index_file)],
                cwd=root, env=tracked_env, check=True,
            )
            commands = [json.loads(line) for line in cargo_trace.read_text().splitlines()]
            compilation = [command for command in commands if command[0] in ("test", "build")]
            self.assertEqual(len(compilation), 1, compilation)
            self.assertEqual(compilation[0][0], "test")
            index = json.loads(index_file.read_text())
            self.assertTrue({"aidash", "manage"}.issubset({Path(binary).name for binary in index["helper_bins"]}))

            # Also verify streaming `--build-archive --clean-test-binaries` removes
            # linked test binaries while keeping shared rlibs and `fresh: true`
            # CARGO_BIN_EXE_* helpers across consecutive streamed partition builds.
            shutil.rmtree(shared)
            command = [scripts / "test-rust.sh", "--coverage", "--partition", "identity"]
            subprocess.run([*command, "--build-archive", "--clean-test-binaries"], cwd=root, env=env, check=True)
            (root / "rust-tests-identity.tar.gz").unlink()
            subprocess.run([*command, "--build-archive", "--clean-test-binaries"], cwd=root, env=env, check=True)
            self.assertTrue(list((shared / "llvm-cov-target" / "debug" / "deps").glob("libaidash_server*.rlib"))
                            or list((shared / "debug" / "deps").glob("libaidash_server*.rlib")))

            executed = []
            for attempt, shard in [(1, number) for number in PARTITIONS.shards("identity")] + [(2, 1)]:
                shutil.rmtree(shared)
                trace = root / f"shared-{attempt}-{shard}.log"
                report = root / "coverage" / f"rust-identity-{shard}.lcov"
                if attempt == 2:
                    (root / "rust-tests-identity.tar.gz").unlink()
                    report.unlink()
                run_env = {**env, "AIDASH_SHARD_TRACE": str(trace), "GITHUB_RUN_ATTEMPT": str(attempt)}
                subprocess.run(
                    [scripts / "test-rust.sh", "--coverage", "--partition", "identity", "--run-archive", "--shard", str(shard)],
                    cwd=root, env=run_env, check=True,
                )
                actual_trace = trace.read_text().splitlines()
                self.assertCountEqual(actual_trace, reference_trace[shard])
                self.assertEqual(dependency_hits(report), reference_hits[shard])
                if attempt == 1:
                    executed.append(actual_trace)
            cases = ["authorization", "authorization_extended", "parameterized::case_1", "parameterized::case_2"]
            self.assertCountEqual(executed[0] + executed[1], [
                f"{target} 4 {case}"
                for target in ("identity", "provider_credentials")
                for case in cases
            ])
            self.assertTrue(set(executed[0]).isdisjoint(executed[1]))

            # Plain (uninstrumented) shared archive mode for partial-partition PRs (ADR 0264).
            plain_shared = root / "plain-shared"
            env.pop("CARGO_TARGET_DIR", None)
            env.pop("CARGO_BUILD_BUILD_DIR", None)
            env["AIDASH_ARCHIVE_TARGET_DIR"] = str(plain_shared)
            env["GITHUB_RUN_ATTEMPT"] = "1"
            (root / "rust-tests-identity.tar.gz").unlink(missing_ok=True)
            plain_cmd = [scripts / "test-rust.sh", "--partition", "identity"]
            subprocess.run([*plain_cmd, "--build-archive", "--clean-test-binaries"], cwd=root, env=env, check=True)
            self.assertTrue(list((plain_shared / "debug" / "deps").glob("libaidash_server*.rlib")))
            for shard in PARTITIONS.shards("identity"):
                shutil.rmtree(plain_shared)
                trace = root / f"plain-{shard}.log"
                env["AIDASH_SHARD_TRACE"] = str(trace)
                subprocess.run([*plain_cmd, "--run-archive", "--shard", str(shard)],
                               cwd=root, env=env, check=True)
                self.assertCountEqual(trace.read_text().splitlines(), executed[shard - 1])


if __name__ == "__main__":
    unittest.main()
