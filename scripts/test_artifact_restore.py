"""Regression tests for scripts/restore-server-release.sh and restore-rust-partition.sh (ADR 0264)."""

import hashlib
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
RESTORE_RELEASE = ROOT / "scripts" / "restore-server-release.sh"
RESTORE_PARTITION = ROOT / "scripts" / "restore-rust-partition.sh"
SHA_A = "a" * 40
SHA_B = "b" * 40


def sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


class RestoreServerReleaseTests(unittest.TestCase):
    def write_valid_release(self, directory: Path, sha: str = SHA_A) -> None:
        directory.mkdir(parents=True, exist_ok=True)
        (directory / "aidash").write_text("#!/bin/sh\necho aidash\n")
        (directory / "manage").write_text("#!/bin/sh\necho manage\n")
        (directory / "BUILD_SHA").write_text(f"{sha}\n")
        sums = (
            f"{sha256_file(directory / 'aidash')}  aidash\n"
            f"{sha256_file(directory / 'manage')}  manage\n"
        )
        (directory / "SHA256SUMS").write_text(sums)

    def test_valid_release_artifact_verifies_and_sets_executable_bits(self):
        with tempfile.TemporaryDirectory() as tmp:
            artifact = Path(tmp) / "ci-server-release"
            self.write_valid_release(artifact)
            proc = subprocess.run(
                ["bash", str(RESTORE_RELEASE), str(artifact), SHA_A],
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertTrue(os.access(artifact / "aidash", os.X_OK))
            self.assertTrue(os.access(artifact / "manage", os.X_OK))

    def test_sha_mismatch_corruption_and_partial_download_are_fatal(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            # 1. Wrong BUILD_SHA
            wrong_sha = base / "wrong-sha"
            self.write_valid_release(wrong_sha, sha=SHA_B)
            p1 = subprocess.run(["bash", str(RESTORE_RELEASE), str(wrong_sha), SHA_A], capture_output=True, text=True)
            self.assertNotEqual(p1.returncode, 0)
            self.assertIn("SHA mismatch", p1.stderr)

            # 2. Corrupted binary
            corrupt = base / "corrupt"
            self.write_valid_release(corrupt, sha=SHA_A)
            (corrupt / "manage").write_text("tampered")
            p2 = subprocess.run(["bash", str(RESTORE_RELEASE), str(corrupt), SHA_A], capture_output=True, text=True)
            self.assertNotEqual(p2.returncode, 0)

            # 3. Partial artifact (missing manage)
            partial = base / "partial"
            self.write_valid_release(partial, sha=SHA_A)
            (partial / "manage").unlink()
            p3 = subprocess.run(["bash", str(RESTORE_RELEASE), str(partial), SHA_A], capture_output=True, text=True)
            self.assertNotEqual(p3.returncode, 0)
            self.assertIn("missing manage", p3.stderr)

    def test_empty_expired_artifact_triggers_exact_tree_rebuild_on_attempt_1_and_rerun(self):
        for attempt in ("1", "2"):
            with self.subTest(attempt=attempt), tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                fake_bin = tmp_path / "bin"
                fake_bin.mkdir()
                target_dir = tmp_path / "target"
                (target_dir / "release").mkdir(parents=True)
                cargo = fake_bin / "cargo"
                cargo.write_text(f"""#!/usr/bin/env python3
import json, sys
from pathlib import Path
if sys.argv[1] == "build":
    (Path("{target_dir}/release/aidash")).write_text("#!/bin/sh\\necho rebuilt-aidash\\n")
    (Path("{target_dir}/release/manage")).write_text("#!/bin/sh\\necho rebuilt-manage\\n")
elif sys.argv[1] == "metadata":
    print(json.dumps({{"target_directory": "{target_dir}"}}))
else:
    raise SystemExit("unexpected cargo args: " + repr(sys.argv))
""")
                cargo.chmod(0o755)
                artifact = tmp_path / "ci-server-release"
                artifact.mkdir()
                env = {
                    **os.environ,
                    "PATH": f"{fake_bin}{os.pathsep}{os.environ['PATH']}",
                    "GITHUB_ACTIONS": "false",
                    "GITHUB_RUN_ATTEMPT": attempt,
                }
                proc = subprocess.run(
                    ["bash", str(RESTORE_RELEASE), str(artifact), SHA_A],
                    cwd=tmp_path,
                    env=env,
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual((artifact / "BUILD_SHA").read_text().strip(), SHA_A)
                self.assertTrue(os.access(artifact / "aidash", os.X_OK))
                self.assertTrue(os.access(artifact / "manage", os.X_OK))


class RestoreRustPartitionTests(unittest.TestCase):
    def write_partition_artifact(self, directory: Path, partition: str, sha: str = SHA_A, coverage: bool = True):
        directory.mkdir(parents=True, exist_ok=True)
        archive = directory / f"rust-tests-{partition}.tar.gz"
        archive.write_bytes(b"fake-tar-gz-bytes")
        (directory / "BUILD_SHA").write_text(f"{sha}\n")
        lines = [f"{sha256_file(archive)}  {archive.name}"]
        if coverage:
            tool = directory / "cargo-llvm-cov"
            tool.write_text("#!/bin/sh\necho llvm-cov\n")
            lines.append(f"{sha256_file(tool)}  cargo-llvm-cov")
        (directory / f"rust-tests-{partition}.sha256").write_text("\n".join(lines) + "\n")

    def test_valid_partition_restores_archive_and_tool(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            dl = tmp_path / "dl"
            work = tmp_path / "work"
            work.mkdir()
            cargo_home = tmp_path / "cargo"
            gh_env = tmp_path / "gh_env"
            self.write_partition_artifact(dl, "persistence", SHA_A, coverage=True)
            env = {**os.environ, "CARGO_HOME": str(cargo_home), "GITHUB_ENV": str(gh_env)}
            proc = subprocess.run(
                ["bash", str(RESTORE_PARTITION), str(dl), "persistence", SHA_A, "true"],
                cwd=work,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertTrue((work / "rust-tests-persistence.tar.gz").is_file())
            self.assertTrue(os.access(cargo_home / "bin" / "cargo-llvm-cov", os.X_OK))
            self.assertIn("AIDASH_ALLOW_ARCHIVE_REBUILD=0", gh_env.read_text())

    def test_mismatch_and_corruption_are_fatal_and_empty_enables_rebuild_on_attempt_1(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            # Wrong SHA -> fatal
            bad_sha = tmp_path / "bad_sha"
            self.write_partition_artifact(bad_sha, "identity", SHA_B, coverage=False)
            p1 = subprocess.run(
                ["bash", str(RESTORE_PARTITION), str(bad_sha), "identity", SHA_A, "false"],
                cwd=tmp_path,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(p1.returncode, 0)
            self.assertIn("SHA mismatch", p1.stderr)

            # Tampered archive -> fatal
            corrupt = tmp_path / "corrupt"
            self.write_partition_artifact(corrupt, "identity", SHA_A, coverage=False)
            (corrupt / "rust-tests-identity.tar.gz").write_bytes(b"tampered")
            p2 = subprocess.run(
                ["bash", str(RESTORE_PARTITION), str(corrupt), "identity", SHA_A, "false"],
                cwd=tmp_path,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(p2.returncode, 0)

            # Empty directory (expired on attempt 1) -> authorizes rebuild cleanly
            empty = tmp_path / "empty"
            empty.mkdir()
            gh_env = tmp_path / "gh_env"
            env = {**os.environ, "GITHUB_ACTIONS": "false", "GITHUB_RUN_ATTEMPT": "1", "GITHUB_ENV": str(gh_env)}
            p3 = subprocess.run(
                ["bash", str(RESTORE_PARTITION), str(empty), "identity", SHA_A, "false"],
                cwd=tmp_path,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(p3.returncode, 0, p3.stderr)
            self.assertIn("AIDASH_ALLOW_ARCHIVE_REBUILD=1", gh_env.read_text())


if __name__ == "__main__":
    unittest.main()
