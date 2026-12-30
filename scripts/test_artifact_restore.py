"""Verify the release, Rust partition and disposable PostgreSQL artifact contracts."""

import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
RESTORE_RELEASE = ROOT / "scripts" / "restore-server-release.sh"
RESTORE_PARTITION = ROOT / "scripts" / "restore-rust-partition.sh"
SHA_A = "a" * 40
SHA_B = "b" * 40
LARGE_ARTIFACT_BYTES = 128 * 1024 * 1024
RESTORE_MEMORY_KIB = 64 * 1024


def make_large_artifact(path: Path) -> None:
    # Sparse on disk, but read_bytes() still tries to allocate all logical bytes.
    with path.open("wb") as stream:
        stream.truncate(LARGE_ARTIFACT_BYTES)
        stream.seek(-1, os.SEEK_END)
        stream.write(b"x")


def bounded_restore(script: Path, *args: str, **kwargs) -> subprocess.CompletedProcess:
    # Only cap the restore child, not test setup or the whole test suite.
    return subprocess.run(
        ["bash", "-c", 'ulimit -v "$1" && shift && exec bash "$@"',
         "bounded-restore", str(RESTORE_MEMORY_KIB), str(script), *args],
        capture_output=True,
        text=True,
        **kwargs,
    )


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        while chunk := stream.read(1024 * 1024):
            digest.update(chunk)
    return digest.hexdigest()


def init_git_commits(repo_dir: Path) -> tuple[str, str]:
    repo_dir.mkdir(parents=True, exist_ok=True)
    git_cmd = ["git", "-c", "user.name=Test", "-c", "user.email=test@example.com"]
    subprocess.check_call([*git_cmd, "init", "-q"], cwd=repo_dir)
    (repo_dir / "marker.txt").write_text("commit-1\n")
    subprocess.check_call([*git_cmd, "add", "marker.txt"], cwd=repo_dir)
    subprocess.check_call([*git_cmd, "commit", "-q", "-m", "first"], cwd=repo_dir)
    first_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo_dir, text=True).strip()
    (repo_dir / "marker.txt").write_text("commit-2\n")
    subprocess.check_call([*git_cmd, "add", "marker.txt"], cwd=repo_dir)
    subprocess.check_call([*git_cmd, "commit", "-q", "-m", "second"], cwd=repo_dir)
    second_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo_dir, text=True).strip()
    return first_sha, second_sha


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

    @unittest.skipUnless(sys.platform == "linux", "requires Linux virtual-memory limits")
    def test_large_release_verifies_with_bounded_memory_and_detects_tail_corruption(self):
        with tempfile.TemporaryDirectory() as tmp:
            artifact = Path(tmp) / "ci-server-release"
            self.write_valid_release(artifact)
            aidash = artifact / "aidash"
            make_large_artifact(aidash)
            (artifact / "SHA256SUMS").write_text(
                f"{sha256_file(aidash)}  aidash\n"
                f"{sha256_file(artifact / 'manage')}  manage\n"
            )
            proc = bounded_restore(RESTORE_RELEASE, str(artifact), SHA_A)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertTrue(os.access(aidash, os.X_OK))

            with aidash.open("r+b") as stream:
                stream.seek(-1, os.SEEK_END)
                stream.write(b"y")
            corrupt = bounded_restore(RESTORE_RELEASE, str(artifact), SHA_A)
            self.assertNotEqual(corrupt.returncode, 0)
            self.assertIn("SHA-256 mismatch for aidash", corrupt.stderr)

    @unittest.skipUnless(sys.platform == "linux", "requires Linux virtual-memory limits")
    def test_large_fallback_release_writes_manifest_with_bounded_memory(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            repo_dir = tmp_path / "repo"
            _, sha = init_git_commits(repo_dir)
            fake_bin = tmp_path / "bin"
            fake_bin.mkdir()
            target_dir = tmp_path / "target"
            release = target_dir / "release"
            release.mkdir(parents=True)
            make_large_artifact(release / "aidash")
            (release / "manage").write_bytes(b"manage")
            cargo = fake_bin / "cargo"
            cargo.write_text(f"""#!/usr/bin/env python3
import json, sys
if sys.argv[1] == "build":
    pass  # The fixture contains the outputs of this build.
elif sys.argv[1] == "metadata":
    print(json.dumps({{"target_directory": {str(target_dir)!r}}}))
else:
    raise SystemExit("unexpected cargo args: " + repr(sys.argv))
""")
            cargo.chmod(0o755)
            artifact = tmp_path / "ci-server-release"
            env = {
                **os.environ,
                "PATH": f"{fake_bin}{os.pathsep}{os.environ['PATH']}",
                "GITHUB_ACTIONS": "false",
            }
            rebuilt = bounded_restore(RESTORE_RELEASE, str(artifact), sha, cwd=repo_dir, env=env)
            self.assertEqual(rebuilt.returncode, 0, rebuilt.stderr)
            self.assertEqual((artifact / "BUILD_SHA").read_text().strip(), sha)
            self.assertEqual((artifact / "aidash").stat().st_size, LARGE_ARTIFACT_BYTES)
            self.assertEqual(
                (artifact / "SHA256SUMS").read_text(),
                f"{sha256_file(release / 'aidash')}  aidash\n"
                f"{sha256_file(release / 'manage')}  manage\n",
            )
            reverify = bounded_restore(RESTORE_RELEASE, str(artifact), sha, cwd=repo_dir, env=env)
            self.assertEqual(reverify.returncode, 0, reverify.stderr)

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
            self.assertIn("SHA-256 mismatch", p2.stderr)

            # 3. Partial artifact (missing manage)
            partial = base / "partial"
            self.write_valid_release(partial, sha=SHA_A)
            (partial / "manage").unlink()
            p3 = subprocess.run(["bash", str(RESTORE_RELEASE), str(partial), SHA_A], capture_output=True, text=True)
            self.assertNotEqual(p3.returncode, 0)
            self.assertIn("manage", p3.stderr)

    def test_rejects_truncated_duplicate_extra_path_and_symlink_manifest_entries(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            # 1. Omitted manage row in SHA256SUMS + tampered manage binary -> must fail
            omitted = base / "omitted"
            self.write_valid_release(omitted, sha=SHA_A)
            (omitted / "manage").write_text("#!/bin/sh\necho tampered-unlisted-manage\n")
            (omitted / "SHA256SUMS").write_text(
                f"{sha256_file(omitted / 'aidash')}  aidash\n"
            )
            p_omitted = subprocess.run(
                ["bash", str(RESTORE_RELEASE), str(omitted), SHA_A],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(p_omitted.returncode, 0)
            self.assertIn("missing=['manage']", p_omitted.stderr)

            # 2. Duplicate row in SHA256SUMS -> must fail
            dup = base / "dup"
            self.write_valid_release(dup, sha=SHA_A)
            aidash_digest = sha256_file(dup / "aidash")
            manage_digest = sha256_file(dup / "manage")
            (dup / "SHA256SUMS").write_text(
                f"{aidash_digest}  aidash\n{aidash_digest}  aidash\n{manage_digest}  manage\n"
            )
            p_dup = subprocess.run(
                ["bash", str(RESTORE_RELEASE), str(dup), SHA_A],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(p_dup.returncode, 0)
            self.assertIn("Duplicate entry", p_dup.stderr)

            # 3. Extra file in directory or extra row in manifest -> must fail
            extra_dir = base / "extra-dir"
            self.write_valid_release(extra_dir, sha=SHA_A)
            (extra_dir / "rogue").write_text("rogue")
            p_extra_dir = subprocess.run(
                ["bash", str(RESTORE_RELEASE), str(extra_dir), SHA_A],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(p_extra_dir.returncode, 0)
            self.assertIn("Unexpected entry", p_extra_dir.stderr)

            extra_row = base / "extra-row"
            self.write_valid_release(extra_row, sha=SHA_A)
            (extra_row / "SHA256SUMS").write_text(
                (extra_row / "SHA256SUMS").read_text() + f"{aidash_digest}  rogue\n"
            )
            p_extra_row = subprocess.run(
                ["bash", str(RESTORE_RELEASE), str(extra_row), SHA_A],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(p_extra_row.returncode, 0)
            self.assertIn("extra=['rogue']", p_extra_row.stderr)

            # 4. Path component in manifest -> must fail
            traversal = base / "traversal"
            self.write_valid_release(traversal, sha=SHA_A)
            (traversal / "SHA256SUMS").write_text(
                f"{aidash_digest}  ./aidash\n{manage_digest}  manage\n"
            )
            p_trav = subprocess.run(
                ["bash", str(RESTORE_RELEASE), str(traversal), SHA_A],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(p_trav.returncode, 0)

            # 5. Symlinked binary -> must fail
            sym = base / "symlink"
            self.write_valid_release(sym, sha=SHA_A)
            outside = base / "outside-manage"
            outside.write_text((sym / "manage").read_text())
            (sym / "manage").unlink()
            (sym / "manage").symlink_to(outside)
            p_sym = subprocess.run(
                ["bash", str(RESTORE_RELEASE), str(sym), SHA_A],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(p_sym.returncode, 0)

    def test_fallback_rebuild_verifies_git_head_and_refuses_mismatched_checkout(self):
        for attempt, event in (("1", "pull_request"), ("2", "push")):
            with self.subTest(attempt=attempt), tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                repo_dir = tmp_path / "repo"
                sha_1, sha_2 = init_git_commits(repo_dir)

                fake_bin = tmp_path / "bin"
                fake_bin.mkdir()
                cargo_log = tmp_path / "cargo.log"
                target_dir = tmp_path / "target"
                (target_dir / "release").mkdir(parents=True)
                cargo = fake_bin / "cargo"
                cargo.write_text(f"""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
if sys.argv[1] == "build":
    Path("{cargo_log}").write_text(
        os.environ.get("CARGO_PROFILE_RELEASE_LTO", "default") + " " + os.environ.get("RUSTC", "default")
    )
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
                    "GITHUB_EVENT_NAME": event,
                    "RUSTC": "scripts/ci-rustc/rustc",
                }

                env.pop("CARGO_PROFILE_RELEASE_LTO", None)

                # Checkout is at sha_2, requesting sha_1 -> must refuse before running cargo!
                wrong_head = subprocess.run(
                    ["bash", str(RESTORE_RELEASE), str(artifact), sha_1],
                    cwd=repo_dir,
                    env=env,
                    capture_output=True,
                    text=True,
                )
                self.assertNotEqual(wrong_head.returncode, 0)
                self.assertIn("checked-out HEAD", wrong_head.stderr)
                self.assertFalse(cargo_log.exists(), "cargo must not run when HEAD != expected_sha")

                # Checkout matches sha_2 -> rebuilds cleanly and passes exact manifest verification.
                ok_proc = subprocess.run(
                    ["bash", str(RESTORE_RELEASE), str(artifact), sha_2],
                    cwd=repo_dir,
                    env=env,
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(ok_proc.returncode, 0, ok_proc.stderr)
                # What ships uses the release profile and the plain compiler (ADR 0280).
                self.assertEqual(
                    cargo_log.read_text(),
                    "off scripts/ci-rustc/rustc" if event == "pull_request" else "default default",
                )
                self.assertEqual((artifact / "BUILD_SHA").read_text().strip(), sha_2)
                self.assertTrue(os.access(artifact / "aidash", os.X_OK))
                self.assertTrue(os.access(artifact / "manage", os.X_OK))
                reverify = subprocess.run(
                    ["bash", str(RESTORE_RELEASE), str(artifact), sha_2],
                    cwd=repo_dir,
                    env=env,
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(reverify.returncode, 0, reverify.stderr)


class TestPostgresArtifact(unittest.TestCase):
    def test_only_absence_allows_a_local_build_at_the_matching_revision(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            archive = root / "image"
            log = root / "commands"
            docker = root / "docker"
            docker.write_text("""#!/bin/sh
echo "$1 $2" >> "$COMMAND_LOG"
case "$1 $2" in
  "build --target"|"image inspect") exit 0 ;;
  "image save") printf 'fixture layer' ;;
  "image load") test "$(gzip -dc "$4")" = 'fixture layer' ;;
  *) exit 2 ;;
esac
""")
            docker.chmod(0o755)
            head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
            env = {**os.environ, "GITHUB_SHA": head, "COMMAND_LOG": str(log),
                   "PATH": f"{root}{os.pathsep}{os.environ['PATH']}"}
            env.pop("AIDASH_TEST_POSTGRES_ARCHIVE", None)
            script = ROOT / "scripts/build-test-postgres.sh"
            subprocess.run([script, "--export", archive], env=env, check=True)
            self.assertEqual(log.read_text().splitlines(), ["build --target", "image save"])
            env["AIDASH_TEST_POSTGRES_ARCHIVE"] = str(archive)
            layer = archive / "image.tar.gz"
            original = layer.read_bytes()
            log.unlink()

            def reject():
                proc = subprocess.run([script], env=env, capture_output=True, text=True)
                self.assertNotEqual(proc.returncode, 0, proc.stdout)
                self.assertFalse(log.exists(), "invalid transfers must never reach Docker")

            layer.write_bytes(original[:-1])
            reject()
            layer.unlink()
            reject()
            layer.write_bytes(original)
            (archive / "BUILD_SHA").write_text(SHA_B)
            reject()
            (archive / "BUILD_SHA").write_text(head)
            subprocess.run([script], env=env, check=True)
            self.assertEqual(log.read_text().splitlines(), ["image load", "image inspect"])
            self.assertFalse(layer.exists())
            log.unlink()

            env["AIDASH_TEST_POSTGRES_ARCHIVE"] = str(root / "expired")
            env["GITHUB_SHA"] = SHA_B
            reject()
            env["GITHUB_SHA"] = head
            subprocess.run([script], env=env, check=True)
            self.assertEqual(log.read_text().splitlines(), ["build --target"])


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

    @unittest.skipUnless(sys.platform == "linux", "requires Linux virtual-memory limits")
    def test_large_partition_restores_with_bounded_memory(self):
        for coverage in (True, False):
            with self.subTest(coverage=coverage), tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                dl = tmp_path / "dl"
                work = tmp_path / "work"
                work.mkdir()
                cargo_home = tmp_path / "cargo"
                gh_env = tmp_path / "gh_env"
                self.write_partition_artifact(dl, "persistence", SHA_A, coverage=coverage)
                archive = dl / "rust-tests-persistence.tar.gz"
                make_large_artifact(archive)
                digest = sha256_file(archive)
                lines = [f"{digest}  {archive.name}"]
                if coverage:
                    lines.append(f"{sha256_file(dl / 'cargo-llvm-cov')}  cargo-llvm-cov")
                (dl / "rust-tests-persistence.sha256").write_text("\n".join(lines) + "\n")
                env = {**os.environ, "CARGO_HOME": str(cargo_home), "GITHUB_ENV": str(gh_env)}
                proc = bounded_restore(
                    RESTORE_PARTITION, str(dl), "persistence", SHA_A, str(coverage).lower(),
                    cwd=work, env=env,
                )
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(sha256_file(work / archive.name), digest)
                self.assertEqual((cargo_home / "bin" / "cargo-llvm-cov").exists(), coverage)
                self.assertIn("AIDASH_ALLOW_ARCHIVE_REBUILD=0", gh_env.read_text())

    def test_rejects_truncated_manifest_omitting_archive_or_unexpected_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            # 1. Truncated manifest covering only cargo-llvm-cov while archive is modified -> fatal
            trunc = tmp_path / "trunc"
            self.write_partition_artifact(trunc, "persistence", SHA_A, coverage=True)
            (trunc / "rust-tests-persistence.tar.gz").write_bytes(b"tampered-unlisted-archive")
            (trunc / "rust-tests-persistence.sha256").write_text(
                f"{sha256_file(trunc / 'cargo-llvm-cov')}  cargo-llvm-cov\n"
            )
            p_trunc = subprocess.run(
                ["bash", str(RESTORE_PARTITION), str(trunc), "persistence", SHA_A, "true"],
                cwd=tmp_path,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(p_trunc.returncode, 0)
            self.assertIn("missing=['rust-tests-persistence.tar.gz']", p_trunc.stderr)

            # 2. Unexpected extra file when coverage=false -> fatal
            extra = tmp_path / "extra"
            self.write_partition_artifact(extra, "identity", SHA_A, coverage=False)
            (extra / "cargo-llvm-cov").write_text("unexpected")
            p_extra = subprocess.run(
                ["bash", str(RESTORE_PARTITION), str(extra), "identity", SHA_A, "false"],
                cwd=tmp_path,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(p_extra.returncode, 0)
            self.assertIn("Unexpected entry", p_extra.stderr)

    def test_mismatch_corruption_and_head_verified_fallback_rebuild(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            repo_dir = tmp_path / "repo"
            sha_1, sha_2 = init_git_commits(repo_dir)

            # Wrong SHA -> fatal
            bad_sha = tmp_path / "bad_sha"
            self.write_partition_artifact(bad_sha, "identity", sha_1, coverage=False)
            p1 = subprocess.run(
                ["bash", str(RESTORE_PARTITION), str(bad_sha), "identity", sha_2, "false"],
                cwd=repo_dir,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(p1.returncode, 0)
            self.assertIn("SHA mismatch", p1.stderr)

            # Tampered archive -> fatal
            corrupt = tmp_path / "corrupt"
            self.write_partition_artifact(corrupt, "identity", sha_2, coverage=False)
            (corrupt / "rust-tests-identity.tar.gz").write_bytes(b"tampered")
            p2 = subprocess.run(
                ["bash", str(RESTORE_PARTITION), str(corrupt), "identity", sha_2, "false"],
                cwd=repo_dir,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(p2.returncode, 0)

            # Empty directory with mismatched git HEAD (repo at sha_2, requesting sha_1) -> refuses!
            empty = tmp_path / "empty"
            empty.mkdir()
            gh_env = tmp_path / "gh_env"
            gh_env.write_text("")
            env = {**os.environ, "GITHUB_ACTIONS": "false", "GITHUB_RUN_ATTEMPT": "1", "GITHUB_ENV": str(gh_env)}
            wrong_head = subprocess.run(
                ["bash", str(RESTORE_PARTITION), str(empty), "identity", sha_1, "false"],
                cwd=repo_dir,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(wrong_head.returncode, 0)
            self.assertIn("checked-out HEAD", wrong_head.stderr)
            self.assertNotIn("AIDASH_ALLOW_ARCHIVE_REBUILD=1", gh_env.read_text())

            # Empty directory with matching git HEAD (repo at sha_2, requesting sha_2) -> authorizes rebuild cleanly
            p3 = subprocess.run(
                ["bash", str(RESTORE_PARTITION), str(empty), "identity", sha_2, "false"],
                cwd=repo_dir,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(p3.returncode, 0, p3.stderr)
            self.assertIn("AIDASH_ALLOW_ARCHIVE_REBUILD=1", gh_env.read_text())


if __name__ == "__main__":
    unittest.main()
