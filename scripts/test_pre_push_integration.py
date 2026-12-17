"""The integration branch push guard accepts merges and refuses direct commits."""

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import pre_push_integration as guard

ZERO = guard.ZERO


class Repository:
    def __init__(self):
        self._dir = tempfile.TemporaryDirectory()
        self.root = self._dir.name
        env = {"GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@example.invalid",
               "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@example.invalid"}
        self.env = {**os.environ, **env}
        self.run("init", "-q", "-b", "develop")
        self.commit("base")

    def run(self, *args):
        return subprocess.run(["git", "-C", self.root, *args], check=True, capture_output=True,
                              text=True, env=self.env).stdout.strip()

    def commit(self, name):
        Path(self.root, name).write_text(name)
        self.run("add", name)
        self.run("commit", "-q", "-m", name)
        return self.run("rev-parse", "HEAD")

    def git(self, *args):
        return self.run(*args)

    def cleanup(self):
        self._dir.cleanup()


class IntegrationPushTests(unittest.TestCase):
    def setUp(self):
        self.repo = Repository()
        self.addCleanup(self.repo.cleanup)
        repo = self.repo
        repo.run("checkout", "-q", "-b", "feat/component")
        repo.commit("component fix")
        repo.run("checkout", "-q", "-b", "refactor/x-final-integration", "develop")
        self.remote = repo.commit("earlier integration state")
        repo.run("merge", "-q", "--no-ff", "-m", "merge component", "feat/component")

    def line(self, local, branch="refactor/x-final-integration", remote=None):
        return f"refs/heads/{branch} {local} refs/heads/{branch} {remote or self.remote}"

    def test_a_merge_of_a_component_branch_passes(self):
        head = self.repo.run("rev-parse", "HEAD")
        self.assertEqual(guard.direct_commits([self.line(head)], self.repo.git), [])

    def test_a_direct_fix_is_refused(self):
        head = self.repo.commit("direct fix")
        found = guard.direct_commits([self.line(head)], self.repo.git)
        self.assertEqual(len(found), 1)
        self.assertIn("refactor/x-final-integration", found[0])
        self.assertIn("direct fix", found[0])

    def test_other_branches_and_deletions_are_not_checked(self):
        head = self.repo.commit("direct fix")
        self.assertEqual(guard.direct_commits([self.line(head, branch="feat/component")], self.repo.git), [])
        self.assertEqual(guard.direct_commits([self.line(ZERO)], self.repo.git), [])


if __name__ == "__main__":
    unittest.main()
