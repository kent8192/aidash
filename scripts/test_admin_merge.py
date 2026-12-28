"""Regression tests for scripts/admin-merge.sh exact-tree pinning and fences (ADR 0264)."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ADMIN_MERGE = Path(__file__).with_name("admin-merge.sh").resolve()


def git(cwd: Path, *args: str) -> str:
    return subprocess.check_output(
        ["git", "-c", "user.name=Test", "-c", "user.email=test@example.com", *args],
        cwd=cwd,
        text=True,
    ).strip()


class AdminMergeTests(unittest.TestCase):
    def setup_fixture(self, tmp: Path, *, gate_hook_code: str = ""):
        origin = tmp / "origin.git"
        git(tmp, "init", "--bare", str(origin))

        seed = tmp / "seed"
        git(tmp, "clone", str(origin), str(seed))
        git(seed, "checkout", "-b", "develop/0.1.0")
        (seed / "scripts").mkdir()
        gate = seed / "scripts" / "merge-gate.sh"
        gate.write_text(f"""#!/usr/bin/env bash
set -euo pipefail
echo "GATE_PWD=$PWD" >> "$TEST_LOG"
echo "GATE_TREE=$(git rev-parse 'HEAD^{{tree}}')" >> "$TEST_LOG"
test -f pr-change.txt
test -f base-file.txt
test ! -f unrelated-local-only.txt
{gate_hook_code}
""")
        gate.chmod(0o755)
        (seed / "base-file.txt").write_text("base\n")
        git(seed, "add", "-A")
        git(seed, "commit", "-m", "base commit")
        git(seed, "push", "-u", "origin", "develop/0.1.0")
        base_sha = git(seed, "rev-parse", "HEAD")

        # Create PR branch with real change and expose it at refs/pull/77/head.
        git(seed, "checkout", "-b", "fix/pr-77")
        (seed / "pr-change.txt").write_text("pr change\n")
        git(seed, "add", "pr-change.txt")
        git(seed, "commit", "-m", "pr 77 commit")
        head_sha = git(seed, "rev-parse", "HEAD")
        git(seed, "push", "origin", "HEAD:refs/pull/77/head")

        # Create an unrelated local checkout on a different branch & commit.
        caller = tmp / "caller"
        git(tmp, "clone", str(origin), str(caller))
        git(caller, "checkout", "-b", "unrelated/work", "origin/develop/0.1.0")
        (caller / "unrelated-local-only.txt").write_text("must never be tested as PR tree\n")
        git(caller, "add", "unrelated-local-only.txt")
        git(caller, "commit", "-m", "unrelated local commit")

        state_file = tmp / "gh_state.json"
        state = {
            "repo": "kent8192/aidash",
            "pr": {
                "number": 77,
                "state": "open",
                "draft": False,
                "base": {"ref": "develop/0.1.0", "sha": base_sha, "repo": {"full_name": "kent8192/aidash"}},
                "head": {"ref": "fix/pr-77", "sha": head_sha, "repo": {"full_name": "kent8192/aidash"}},
            },
            "base_tip_sha": base_sha,
            "calls": [],
        }
        state_file.write_text(json.dumps(state))

        bin_dir = tmp / "bin"
        bin_dir.mkdir()
        gh = bin_dir / "gh"
        gh.write_text(r"""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
p = Path(os.environ["GH_STATE"])
state = json.loads(p.read_text())
args = sys.argv[1:]
state["calls"].append(args)
p.write_text(json.dumps(state))
if args[:2] == ["repo", "view"]:
    print(state["repo"])
elif args[:1] == ["api"]:
    endpoint = args[-1]
    if "/pulls/" in endpoint:
        print(json.dumps(state["pr"]))
    elif "/git/ref/heads/" in endpoint:
        print(json.dumps({"object": {"sha": state["base_tip_sha"]}}))
    else:
        raise SystemExit("unexpected gh api endpoint: " + endpoint)
elif args[:2] in (["pr", "comment"], ["pr", "merge"]):
    print("ok")
else:
    raise SystemExit("unexpected gh args: " + repr(args))
""")
        gh.chmod(0o755)
        log = tmp / "test.log"
        log.write_text("")
        env = {
            **os.environ,
            "PATH": f"{bin_dir}{os.pathsep}{os.environ['PATH']}",
            "GH_STATE": str(state_file),
            "TEST_LOG": str(log),
        }
        return caller, state_file, log, env, base_sha, head_sha

    def test_valid_exact_merge_from_unrelated_checkout_pins_combined_tree_and_match_head(self):
        with tempfile.TemporaryDirectory() as tmp:
            caller, state_file, log, env, base_sha, head_sha = self.setup_fixture(Path(tmp))
            proc = subprocess.run(
                ["bash", str(ADMIN_MERGE), "77", "--reason", "CI outage bypass"],
                cwd=caller,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr + proc.stdout)
            log_text = log.read_text()
            self.assertIn("GATE_TREE=", log_text)
            state = json.loads(state_file.read_text())
            comment_calls = [c for c in state["calls"] if c[:2] == ["pr", "comment"]]
            merge_calls = [c for c in state["calls"] if c[:2] == ["pr", "merge"]]
            self.assertEqual(len(comment_calls), 1)
            self.assertEqual(len(merge_calls), 1)
            body = comment_calls[0][comment_calls[0].index("--body") + 1]
            self.assertIn(base_sha, body)
            self.assertIn(head_sha, body)
            self.assertIn("develop/0.1.0", body)
            self.assertEqual(
                merge_calls[0],
                ["pr", "merge", "77", "--repo", "kent8192/aidash", "--admin", "--squash", "--match-head-commit", head_sha],
            )

    def test_refuses_main_base_draft_closed_and_cross_repo_prs(self):
        cases = [
            ("non-develop base", lambda s: s["pr"]["base"].update(ref="main")),
            ("draft PR", lambda s: s["pr"].update(draft=True)),
            ("closed PR", lambda s: s["pr"].update(state="closed")),
            ("fork/other repo", lambda s: s["pr"]["head"]["repo"].update(full_name="someone/aidash")),
        ]
        for label, mutate in cases:
            with self.subTest(label=label), tempfile.TemporaryDirectory() as tmp:
                caller, state_file, _, env, _, _ = self.setup_fixture(Path(tmp))
                state = json.loads(state_file.read_text())
                mutate(state)
                state_file.write_text(json.dumps(state))
                proc = subprocess.run(
                    ["bash", str(ADMIN_MERGE), "77", "--reason", "test"],
                    cwd=caller,
                    env=env,
                    capture_output=True,
                    text=True,
                )
                self.assertNotEqual(proc.returncode, 0, label)
                final = json.loads(state_file.read_text())
                self.assertFalse(any(c[:2] == ["pr", "merge"] for c in final["calls"]), label)

    def test_refuses_when_pr_head_or_base_advances_during_gate(self):
        for field in ("head", "base"):
            with self.subTest(changed=field), tempfile.TemporaryDirectory() as tmp:
                if field == "head":
                    hook = 'python3 -c \'import json,os; p=os.environ["GH_STATE"]; s=json.load(open(p)); s["pr"]["head"]["sha"]="f"*40; json.dump(s,open(p,"w"))\''
                else:
                    hook = 'python3 -c \'import json,os; p=os.environ["GH_STATE"]; s=json.load(open(p)); s["base_tip_sha"]="e"*40; json.dump(s,open(p,"w"))\''
                caller, state_file, _, env, _, _ = self.setup_fixture(Path(tmp), gate_hook_code=hook)
                proc = subprocess.run(
                    ["bash", str(ADMIN_MERGE), "77", "--reason", "race test"],
                    cwd=caller,
                    env=env,
                    capture_output=True,
                    text=True,
                )
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("changed during verification", proc.stderr)
                final = json.loads(state_file.read_text())
                self.assertFalse(any(c[:2] == ["pr", "merge"] for c in final["calls"]))
                self.assertFalse(any(c[:2] == ["pr", "comment"] for c in final["calls"]))

    def test_provisions_web_dependencies_in_temporary_worktree_for_orval_and_tsc(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            caller, state_file, log, env, _, head_sha = self.setup_fixture(tmp_path)
            seed = tmp_path / "seed"
            git(seed, "checkout", "fix/pr-77")
            (seed / ".gitignore").write_text("web/node_modules/\n")
            (seed / "web").mkdir()
            (seed / "web" / "package.json").write_text('{"name":"aidash-web","private":true}\n')
            (seed / "web" / "package-lock.json").write_text('{"name":"aidash-web","lockfileVersion":3}\n')
            gate = seed / "scripts" / "merge-gate.sh"
            gate.write_text("""#!/usr/bin/env bash
set -euo pipefail
# Simulate generate-api.sh (orval) and web tsc -b in a fresh temporary worktree.
PATH="$PWD/web/node_modules/.bin:$PATH" orval --config orval.config.ts
(cd web && npx tsc -b)
test -z "$(git status --porcelain)"
echo "WEB_GATE_OK=1" >> "$TEST_LOG"
""")
            gate.chmod(0o755)
            git(seed, "add", "-A")
            git(seed, "commit", "-m", "add web lockfile and orval/tsc gate")
            new_head_sha = git(seed, "rev-parse", "HEAD")
            self.assertNotEqual(new_head_sha, head_sha)
            git(seed, "push", "-f", "origin", "HEAD:refs/pull/77/head")

            # Caller has local web/node_modules installed, which temporary git worktrees do NOT inherit.
            (caller / "web" / "node_modules" / ".bin").mkdir(parents=True)
            (caller / "web" / "node_modules" / ".bin" / "orval").write_text("#!/bin/sh\nexit 0\n")

            state = json.loads(state_file.read_text())
            state["pr"]["head"]["sha"] = new_head_sha
            state_file.write_text(json.dumps(state))

            bin_dir = tmp_path / "bin"
            npm = bin_dir / "npm"
            npm.write_text("""#!/usr/bin/env python3
import sys
from pathlib import Path
args = sys.argv[1:]
assert args[:3] == ["ci", "--prefix", "web"], f"unexpected npm args: {args}"
assert Path("web/package-lock.json").is_file(), "missing web/package-lock.json"
bin_path = Path("web/node_modules/.bin")
bin_path.mkdir(parents=True, exist_ok=True)
for tool in ("orval", "tsc"):
    exe = bin_path / tool
    exe.write_text("#!/bin/sh\\nexit 0\\n")
    exe.chmod(0o755)
""")
            npm.chmod(0o755)
            npx = bin_dir / "npx"
            npx.write_text("""#!/usr/bin/env python3
import os, subprocess, sys
from pathlib import Path
tool = Path("node_modules/.bin") / sys.argv[1]
if not os.access(tool, os.X_OK):
    sys.stderr.write(f"{sys.argv[1]}: not found\\n")
    sys.exit(127)
sys.exit(subprocess.call([str(tool), *sys.argv[2:]]))
""")
            npx.chmod(0o755)

            proc = subprocess.run(
                ["bash", str(ADMIN_MERGE), "77", "--reason", "Verify web node_modules in temp worktree"],
                cwd=caller,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr + proc.stdout)
            self.assertIn("WEB_GATE_OK=1", log.read_text())


if __name__ == "__main__":
    unittest.main()
