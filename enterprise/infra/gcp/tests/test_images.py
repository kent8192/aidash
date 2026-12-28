# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

"""Source capability guards must accept the native Cargo workspace layout."""

from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "control"))
import images


class AppImageTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.source = Path(directory.name) / "source"
        self.output = Path(directory.name) / "archives"
        backend = self.source / "server/src"
        backend.mkdir(parents=True)
        (backend / "config.rs").write_text('const GOOGLE_OIDC_ISSUER: &str = "fixture";\n')
        (backend / "http.rs").write_text('const SETTING: &str = "AIDASH_AUTH_TRUSTED_PROXY_IPS";\n')
        (self.source / "enterprise").mkdir()
        (self.source / "enterprise/Cargo.toml").write_text("[workspace]\n")
        self.shared_crate = self.source / images.SANDBOX_SHARED_CRATE
        self.shared_crate.parent.mkdir(parents=True)
        self.shared_crate.write_text("[package]\n")
        self.sha = "a" * 40
        self.docker = Mock()

    def build(self, kind="app"):
        arguments = ["images.py", "build", "--kind", kind, "--source", str(self.source),
                     "--sha", self.sha, "--directory", str(self.output)]
        with patch.object(sys, "argv", arguments), \
             patch.object(images.subprocess, "check_output", return_value=self.sha + "\n"), \
             patch.object(images.subprocess, "run", self.docker):
            images.main()
        return self.docker

    def test_privileged_kinds_build_only_from_the_trusted_checkout(self):
        for kind, dockerfile in [("control", "runner/control.Dockerfile"),
                                 ("edge", "enterprise/infra/gcp/helm/environment/edge.Dockerfile"),
                                 ("observer", "enterprise/infra/gcp/observer/Dockerfile")]:
            with self.subTest(kind=kind):
                self.docker.reset_mock()
                command = self.build(kind).call_args_list[0].args[0]
                self.assertEqual(command[command.index("--file") + 1],
                                 str(images.ROOT / dockerfile))
                if kind == "control":
                    self.assertEqual(command[-1], str(images.ROOT))
                self.assertTrue(Path(command[-1]).is_relative_to(images.ROOT))
                self.assertFalse(Path(command[-1]).is_relative_to(self.source))

    def test_sandbox_with_another_probe_contract_is_rejected_before_build(self):
        # The trusted Runner refuses any other evidence contract at startup, so an
        # older source would leave the Environment gated after a full rollout.
        self.assertIn(f'report["protocol"] == "{images.SANDBOX_PROBE_PROTOCOL}"',
                      (images.ROOT / "runner/crates/aidash-runner/src/admission.rs").read_text())
        (self.source / "runner").mkdir()
        for content in (None, "report = {}\n", 'PROTOCOL = "aidash-admission-probe/1"\n'):
            with self.subTest(content=content):
                probe = self.source / "runner/probe.py"
                probe.unlink(missing_ok=True)
                if content is not None:
                    probe.write_text(content)
                with self.assertRaisesRegex(SystemExit, "admission probe"):
                    self.build("sandbox")
                self.docker.assert_not_called()


if __name__ == "__main__":
    unittest.main()
