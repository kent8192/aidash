"""Unit tests for scripts/setup-ci-swap.sh admission and verification (ADR 0264)."""

import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("setup-ci-swap.sh").resolve()
GIB = 1024 * 1024 * 1024
PAGE = 4096


def write_fake_bin(bin_dir: Path, state_file: Path) -> None:
    def install(name: str, body: str) -> None:
        path = bin_dir / name
        path.write_text("#!/usr/bin/env python3\n" + body)
        path.chmod(0o755)

    install(
        "uname",
        'import sys\nprint("Linux")\n',
    )
    install(
        "free",
        'print("               total        used        free")\nprint("Swap:          16Gi          0B        16Gi")\n',
    )
    install(
        "df",
        """import json, os, sys
from pathlib import Path
state = json.loads(Path(os.environ["SWAP_STATE"]).read_text())
print("Avail")
if "-B1" in sys.argv:
    print(state["avail_bytes"])
else:
    print(f"{(state['avail_bytes'] + 1024**3 - 1) // 1024**3}G")
""",
    )
    install(
        "swapon",
        """import json, os, sys
from pathlib import Path
p = Path(os.environ["SWAP_STATE"])
state = json.loads(p.read_text())
args = sys.argv[1:]
if any(a.startswith("--show") for a in args):
    for name, size in state["active"].items():
        print(f"{name} {size}")
else:
    target = args[-1]
    size = state["files"].get(target, 0)
    usable = size - 4096
    state["active"][target] = usable
    state["events"].append(["swapon", target, usable])
    p.write_text(json.dumps(state))
""",
    )
    install(
        "swapoff",
        """import json, os, sys
from pathlib import Path
p = Path(os.environ["SWAP_STATE"])
state = json.loads(p.read_text())
target = sys.argv[-1]
removed = state["active"].pop(target, 0)
state["events"].append(["swapoff", target, removed])
p.write_text(json.dumps(state))
""",
    )
    install(
        "fallocate",
        """import json, os, sys
from pathlib import Path
p = Path(os.environ["SWAP_STATE"])
state = json.loads(p.read_text())
size_str = sys.argv[2]
target = sys.argv[3]
size = int(size_str[:-1]) * 1024**3 if size_str.endswith("G") else int(size_str)
if state.get("fail_fallocate"):
    sys.exit(1)
state["files"][target] = size
state["avail_bytes"] -= size + state.get("allocation_overhead", 0)
state["events"].append(["fallocate", target, size])
p.write_text(json.dumps(state))
""",
    )
    install(
        "rm",
        """import json, os, sys
from pathlib import Path
p = Path(os.environ["SWAP_STATE"])
state = json.loads(p.read_text())
for arg in sys.argv[1:]:
    if arg.startswith("-"):
        continue
    freed = state["files"].pop(arg, 0)
    if freed:
        state["avail_bytes"] += freed
        state["events"].append(["rm", arg, freed])
p.write_text(json.dumps(state))
""",
    )
    install("getconf", "print(4096)\n")
    install(
        "dd",
        """import json, os, sys
from pathlib import Path
p = Path(os.environ["SWAP_STATE"])
state = json.loads(p.read_text())
args = dict(arg.split("=", 1) for arg in sys.argv[1:] if "=" in arg)
target = args["of"]
size = int(args["count"])
if args.get("iflag") != "count_bytes":
    size *= int(args["bs"].rstrip("M")) * 1024**2
state["files"][target] = size
state["avail_bytes"] -= size
state["events"].append(["dd", target, size])
p.write_text(json.dumps(state))
""",
    )
    install("chmod", "import sys\n")
    install("mkswap", "import sys\n")
    install(
        "sudo",
        """import os, subprocess, sys
sys.exit(subprocess.call(sys.argv[1:]))
""",
    )


class SetupCISwapTests(unittest.TestCase):
    def run_swap(self, state: dict, extra_env: dict | None = None, args: list[str] | None = None):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            bin_dir = tmp_path / "bin"
            bin_dir.mkdir()
            state_file = tmp_path / "state.json"
            state.setdefault("avail_bytes", state.get("avail_gib", 0) * GIB)
            state.setdefault("files", {})
            state.setdefault("active", {})
            state.setdefault("events", [])
            state_file.write_text(json.dumps(state))
            write_fake_bin(bin_dir, state_file)
            env = {
                **os.environ,
                "PATH": f"{bin_dir}{os.pathsep}{os.environ['PATH']}",
                "GITHUB_ACTIONS": "true",
                "AIDASH_CI_SWAP_FILE": "/swapfile-ci",
                "AIDASH_CI_SWAP_GIB": "16",
                "AIDASH_CI_SWAP_MIN_GIB": "8",
                "AIDASH_CI_SWAP_RESERVE_GIB": "12",
                "SWAP_STATE": str(state_file),
                **(extra_env or {}),
            }
            proc = subprocess.run(["bash", str(SCRIPT), *(args or [])], env=env, capture_output=True, text=True)
            final_state = json.loads(state_file.read_text())
            return proc, final_state

    def test_fails_closed_for_0_3_and_4_gib_achievable_under_default_8_gib_floor(self):
        for avail_gib in (0, 12, 15, 16):
            with self.subTest(avail_gib=avail_gib):
                proc, state = self.run_swap({"avail_gib": avail_gib})
                self.assertNotEqual(proc.returncode, 0, proc.stdout)
                self.assertIn("Insufficient free disk", proc.stderr)
                self.assertEqual(state["active"], {})

    def test_exact_minimum_backing_file_is_insufficient_before_activation(self):
        for min_gib in (4, 8):
            with self.subTest(min_gib=min_gib):
                proc, state = self.run_swap(
                    {"avail_gib": 12 + min_gib},
                    {"AIDASH_CI_SWAP_MIN_GIB": str(min_gib)},
                )
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("Insufficient free disk", proc.stderr)
                self.assertEqual(state["active"], {})
                self.assertEqual(state["events"], [])

    def test_minimum_plus_header_admits_exact_usable_floor(self):
        proc, state = self.run_swap({"avail_bytes": 20 * GIB + PAGE})
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(state["active"]["/swapfile-ci"], 8 * GIB)
        self.assertEqual(state["avail_bytes"], 12 * GIB)

    def test_requested_equal_to_minimum_with_room(self):
        env = {"AIDASH_CI_SWAP_GIB": "8", "AIDASH_CI_SWAP_MIN_GIB": "8"}
        for fallback in (False, True):
            with self.subTest(fallback=fallback):
                proc, state = self.run_swap({"avail_gib": 40, "fail_fallocate": fallback}, env)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(state["files"]["/swapfile-ci"], 8 * GIB + PAGE)
                self.assertEqual(state["active"]["/swapfile-ci"], 8 * GIB)

    def test_clamps_between_min_and_requested_and_allocates_full_16_gib(self):
        proc12, state12 = self.run_swap({"avail_gib": 24})
        self.assertEqual(proc12.returncode, 0, proc12.stderr)
        self.assertEqual(state12["active"]["/swapfile-ci"], 12 * GIB - PAGE)
        self.assertEqual(state12["avail_bytes"], 12 * GIB)

        proc16, state16 = self.run_swap({"avail_gib": 40})
        self.assertEqual(proc16.returncode, 0, proc16.stderr)
        self.assertEqual(state16["active"]["/swapfile-ci"], 16 * GIB)
        self.assertIn("requested=16GiB min=8GiB achieved=16GiB", proc16.stdout)

    def test_actual_allocation_consuming_reserve_fails_before_activation(self):
        proc, state = self.run_swap({
            "avail_bytes": 20 * GIB + PAGE,
            "allocation_overhead": 1,
        })
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("Insufficient free disk", proc.stderr)
        self.assertEqual(state["active"], {})

    def test_existing_sufficient_swap_with_insufficient_reserve_fails(self):
        for avail_bytes in (12 * GIB - 1, 11 * GIB):
            for extra_args in ([], ["--verify"]):
                with self.subTest(avail_bytes=avail_bytes, args=extra_args):
                    proc, state = self.run_swap(
                        {
                            "avail_bytes": avail_bytes,
                            "files": {"/swapfile-ci": 16 * GIB + PAGE},
                            "active": {"/swapfile-ci": 16 * GIB},
                        },
                        args=extra_args,
                    )
                    self.assertNotEqual(proc.returncode, 0)
                    self.assertIn("Insufficient free disk", proc.stderr)
                    self.assertEqual(state["events"], [])

    def test_post_cache_verify_rejects_cache_consuming_reserve_and_accepts_healthy_reserve(self):
        # 1. Admit swap on a runner with 30 GiB free -> leaves ~14 GiB free (>= 12 GiB reserve).
        admit_proc, state_after_admit = self.run_swap({"avail_gib": 30})
        self.assertEqual(admit_proc.returncode, 0, admit_proc.stderr)
        self.assertEqual(state_after_admit["active"]["/swapfile-ci"], 16 * GIB)
        self.assertGreaterEqual(state_after_admit["avail_bytes"], 12 * GIB)

        # 2. Simulate Swatinem/rust-cache restoring 1 GiB (keeps > 12 GiB free) -> --verify succeeds.
        healthy_cache = dict(state_after_admit, avail_bytes=state_after_admit["avail_bytes"] - 1 * GIB, events=[])
        ok_verify, ok_state = self.run_swap(healthy_cache, args=["--verify"])
        self.assertEqual(ok_verify.returncode, 0, ok_verify.stderr)
        self.assertIn("CI swap verified after cache restore", ok_verify.stdout)
        self.assertEqual(ok_state["events"], [])

        # 3. Simulate Swatinem/rust-cache restoring 3 GiB (drops free bytes below 12 GiB reserve) -> --verify fails!
        bloated_cache = dict(state_after_admit, avail_bytes=state_after_admit["avail_bytes"] - 3 * GIB, events=[])
        fail_verify, fail_state = self.run_swap(bloated_cache, args=["--verify"])
        self.assertNotEqual(fail_verify.returncode, 0)
        self.assertIn("Insufficient free disk", fail_verify.stderr)
        self.assertEqual(fail_state["events"], [])

        # 4. --verify also rejects missing or undersized swap without re-allocating.
        undersized_verify, undersized_state = self.run_swap(
            {"avail_gib": 25, "active": {"/swapfile-ci": 4 * GIB}},
            args=["--verify"],
        )
        self.assertNotEqual(undersized_verify.returncode, 0)
        self.assertIn("below minimum", undersized_verify.stderr)
        self.assertEqual(undersized_state["events"], [])

    def test_workflows_verify_reserve_after_docker_cache_and_artifact_restore(self):
        # ADR 0264: a successful pre-cache admission cannot authorize a build
        # after the Docker layer cache or restored artifacts consume the reserve.
        # The workflow layout is fixed; no PyYAML dependency is needed in CI.
        workflows = Path(__file__).resolve().parents[1] / ".github" / "workflows"
        for filename, job, restores, compiler in (
            (
                "rust-partition.yml",
                "test",
                ("scripts/restore-rust-partition.sh", "pattern: rust-test-postgres"),
                "scripts/measure-server-rustc.py scripts/test-rust.sh",
            ),
            (
                "ci.yml",
                "enterprise",
                (
                    "Swatinem/rust-cache",
                    "cache-from: type=gha,scope=aidash-test-postgres",
                    "cache-to: type=gha,mode=max,scope=aidash-test-postgres",
                ),
                "cargo test --locked --manifest-path enterprise/Cargo.toml",
            ),
        ):
            with self.subTest(workflow=filename):
                content = (workflows / filename).read_text()
                block = re.search(rf"^  {job}:\n((?:    .*\n|\n)+)", content, re.MULTILINE)
                self.assertIsNotNone(block)
                steps = re.split(r"^      - ", block.group(1), flags=re.MULTILINE)
                last_restore = max(
                    next(i for i, step in enumerate(steps) if marker in step)
                    for marker in restores
                )
                build = next(i for i, step in enumerate(steps) if compiler in step)
                checks = [
                    i for i, step in enumerate(steps)
                    if re.search(r"^        run: scripts/setup-ci-swap\.sh --verify\s*$", step, re.MULTILINE)
                    and not re.search(r"^        (?:if|continue-on-error):", step, re.MULTILINE)
                ]
                self.assertTrue(
                    any(last_restore < check < build for check in checks),
                    f"{filename}: verify swap and disk reserve after the last cache/restore, before compile",
                )

    def test_idempotent_path_verifies_active_size_and_recreates_undersized_swap(self):
        # Already-active 16 GiB swap: passes without touching swapfile.
        ok_proc, ok_state = self.run_swap({
            "avail_gib": 20,
            "files": {"/swapfile-ci": 16 * GIB + PAGE},
            "active": {"/swapfile-ci": 16 * GIB},
        })
        self.assertEqual(ok_proc.returncode, 0, ok_proc.stderr)
        self.assertEqual(ok_state["events"], [])
        self.assertIn("achieved=16GiB", ok_proc.stdout)

        # Already-active undersized 4 GiB swap with room: recreates to 16 GiB.
        grow_proc, grow_state = self.run_swap({
            "avail_gib": 36,
            "files": {"/swapfile-ci": 4 * GIB + PAGE},
            "active": {"/swapfile-ci": 4 * GIB},
        })
        self.assertEqual(grow_proc.returncode, 0, grow_proc.stderr)
        self.assertEqual(grow_state["active"]["/swapfile-ci"], 16 * GIB)
        self.assertIn("undersized", grow_proc.stderr)
        self.assertEqual(grow_state["events"][0][0], "swapoff")

        # Already-active undersized 4 GiB swap without room to hit 8 GiB min: fails closed.
        fail_proc, fail_state = self.run_swap({
            "avail_gib": 10,
            "files": {"/swapfile-ci": 4 * GIB + PAGE},
            "active": {"/swapfile-ci": 4 * GIB},
        })
        self.assertNotEqual(fail_proc.returncode, 0)
        self.assertIn("Insufficient free disk", fail_proc.stderr)
        self.assertEqual(fail_state["active"], {})


if __name__ == "__main__":
    unittest.main()
