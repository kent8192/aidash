"""Unit tests for scripts/setup-ci-swap.sh admission and verification (ADR 0264)."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("setup-ci-swap.sh").resolve()
GIB = 1024 * 1024 * 1024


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
        """import json, os
from pathlib import Path
state = json.loads(Path(os.environ["SWAP_STATE"]).read_text())
print("Avail")
print(f"{state['avail_gib']}G")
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
    state["active"][target] = size
    state["events"].append(["swapon", target, size])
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
gib = int(size_str.rstrip("G"))
if state.get("fail_fallocate"):
    sys.exit(1)
state["files"][target] = gib * 1024 * 1024 * 1024
state["avail_gib"] = max(0, state["avail_gib"] - gib)
state["events"].append(["fallocate", target, gib])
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
        state["avail_gib"] += freed // (1024 * 1024 * 1024)
        state["events"].append(["rm", arg, freed])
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
    def run_swap(self, state: dict, extra_env: dict | None = None):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            bin_dir = tmp_path / "bin"
            bin_dir.mkdir()
            state_file = tmp_path / "state.json"
            state.setdefault("files", {})
            state.setdefault("active", {})
            state.setdefault("events", [])
            state_file.write_text(json.dumps(state))
            write_fake_bin(bin_dir, state_file)
            env = {
                **os.environ,
                "PATH": f"{bin_dir}{os.pathsep}{os.environ['PATH']}",
                "GITHUB_ACTIONS": "true",
                "SWAP_STATE": str(state_file),
                **(extra_env or {}),
            }
            proc = subprocess.run(["bash", str(SCRIPT)], env=env, capture_output=True, text=True)
            final_state = json.loads(state_file.read_text())
            return proc, final_state

    def test_fails_closed_for_0_3_and_4_gib_achievable_under_default_8_gib_floor(self):
        for avail_gib in (0, 12, 15, 16):
            with self.subTest(avail_gib=avail_gib):
                proc, state = self.run_swap({"avail_gib": avail_gib})
                self.assertNotEqual(proc.returncode, 0, proc.stdout)
                self.assertIn("Insufficient free disk", proc.stderr)
                self.assertEqual(state["active"], {})

    def test_allows_explicit_4_gib_min_floor_when_configured(self):
        proc, state = self.run_swap({"avail_gib": 16}, {"AIDASH_CI_SWAP_MIN_GIB": "4"})
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(state["active"]["/swapfile-ci"], 4 * GIB)
        self.assertIn("requested=16GiB min=4GiB achieved=4GiB", proc.stdout)

    def test_clamps_between_min_and_requested_and_allocates_full_16_gib(self):
        proc12, state12 = self.run_swap({"avail_gib": 24})
        self.assertEqual(proc12.returncode, 0, proc12.stderr)
        self.assertEqual(state12["active"]["/swapfile-ci"], 12 * GIB)
        self.assertIn("requested=16GiB min=8GiB achieved=12GiB", proc12.stdout)

        proc16, state16 = self.run_swap({"avail_gib": 40})
        self.assertEqual(proc16.returncode, 0, proc16.stderr)
        self.assertEqual(state16["active"]["/swapfile-ci"], 16 * GIB)
        self.assertIn("requested=16GiB min=8GiB achieved=16GiB", proc16.stdout)

    def test_idempotent_path_verifies_active_size_and_recreates_undersized_swap(self):
        # Already-active 16 GiB swap: passes without touching swapfile.
        ok_proc, ok_state = self.run_swap({
            "avail_gib": 20,
            "files": {"/swapfile-ci": 16 * GIB},
            "active": {"/swapfile-ci": 16 * GIB},
        })
        self.assertEqual(ok_proc.returncode, 0, ok_proc.stderr)
        self.assertEqual(ok_state["events"], [])
        self.assertIn("achieved=16GiB", ok_proc.stdout)

        # Already-active undersized 4 GiB swap with room: recreates to 16 GiB.
        grow_proc, grow_state = self.run_swap({
            "avail_gib": 36,
            "files": {"/swapfile-ci": 4 * GIB},
            "active": {"/swapfile-ci": 4 * GIB},
        })
        self.assertEqual(grow_proc.returncode, 0, grow_proc.stderr)
        self.assertEqual(grow_state["active"]["/swapfile-ci"], 16 * GIB)
        self.assertIn("undersized", grow_proc.stderr)
        self.assertEqual(grow_state["events"][0][0], "swapoff")

        # Already-active undersized 4 GiB swap without room to hit 8 GiB min: fails closed.
        fail_proc, fail_state = self.run_swap({
            "avail_gib": 10,
            "files": {"/swapfile-ci": 4 * GIB},
            "active": {"/swapfile-ci": 4 * GIB},
        })
        self.assertNotEqual(fail_proc.returncode, 0)
        self.assertIn("Insufficient free disk", fail_proc.stderr)
        self.assertEqual(fail_state["active"], {})


if __name__ == "__main__":
    unittest.main()
