# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

"""Behavioral regressions for lifecycle races, authorization, and idle semantics."""

from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "control"))
from policy import (
    IMAGE_KINDS,
    Refused,
    attach_release,
    build_needed,
    preview_command,
    transition,
)

TRUSTED = "c" * 40


class LifecycleTests(unittest.TestCase):
    def request(self, action="create", sequence=1, identity="test", **values):
        return dict(
            environment=identity,
            action=action,
            sequence=sequence,
            sha="a" * 40,
            source_ref="main",
            source_repo="kent8192/aidash",
            **values,
        )

    def apply(self, state, request):
        return transition(state, request, "a" * 12, 10000)[0]

    def test_push_never_creates_or_revives_and_test_stays_pinned(self):
        for state in [{}, {"environments": {}}]:
            self.assertFalse(transition(state, self.request("update"), "a" * 12, 0)[1])
        state = self.apply({}, self.request())
        state = self.apply(state, self.request("stop", 2))
        update = self.request("update", 3)
        update["sha"] = "b" * 40
        self.assertEqual(self.apply(state, update), state)
        state = self.apply(state, self.request("destroy", 4))
        self.assertEqual(self.apply(state, self.request("update", 5)), state)

    def test_develop_updates_stopped_source_without_waking(self):
        request = self.request(identity="develop")
        request["source_ref"] = "develop/0.1.0"
        state = self.apply({}, request)
        self.assertFalse(state["environments"]["develop"]["spot"])
        state = self.apply(state, dict(request, action="stop", sequence=2))
        state = self.apply(
            state, dict(request, action="update", sequence=3, sha="b" * 40)
        )
        entry = state["environments"]["develop"]
        self.assertEqual((entry["desired"], entry["sha"]), ("stopped", "b" * 40))
        self.assertFalse(build_needed(entry, TRUSTED))

    def test_stale_rerun_cannot_undo_destroy(self):
        state = self.apply({}, self.request())
        state = self.apply(state, self.request("destroy", 5))
        for action in ["create", "up", "resume", "update"]:
            self.assertEqual(self.apply(state, self.request(action, 4)), state)
        with self.assertRaises(Refused):
            self.apply(state, self.request("create", 6))

    def test_stop_arriving_before_create_fences_the_old_request(self):
        state = self.apply({}, self.request("stop", 5))
        self.assertEqual(state["environments"]["test"]["desired"], "destroyed")
        self.assertEqual(self.apply(state, self.request("create", 4)), state)
        self.assertEqual(self.apply(state, self.request("update", 6)), state)

    def test_old_build_cannot_attach_after_stop(self):
        state = self.apply({}, self.request())
        state = self.apply(state, self.request("stop", 2))
        new, accepted = attach_release(state, "test", 1, {}, TRUSTED)
        self.assertFalse(accepted)
        self.assertEqual(state, new)

    def test_release_requires_immutable_auxiliary_images(self):
        state = self.apply({}, self.request())
        images = {
            name: f"us-central1-docker.pkg.dev/fixture/aidash/{name}@sha256:{'a' * 64}"
            for name in IMAGE_KINDS
        }
        release = {"source_sha": "a" * 40, "trusted_sha": TRUSTED, "images": images}
        self.assertTrue(attach_release(state, "test", 1, release, TRUSTED)[1])
        for name in ("nats", "control", "caddy"):
            for invalid in (None, f"{name}:latest"):
                with self.subTest(name=name, image=invalid):
                    candidate = dict(images)
                    if invalid is None:
                        del candidate[name]
                    else:
                        candidate[name] = invalid
                    with self.assertRaises(Refused):
                        attach_release(
                            state, "test", 1, dict(release, images=candidate), TRUSTED
                        )

    def test_release_is_reused_only_by_the_trusted_commit_that_built_it(self):
        state = self.apply({}, self.request())
        images = {
            name: f"us-central1-docker.pkg.dev/fixture/aidash/{name}@sha256:{'a' * 64}"
            for name in IMAGE_KINDS
        }
        release = {"source_sha": "a" * 40, "trusted_sha": TRUSTED, "images": images}
        # A build from another trusted commit never attaches.
        with self.assertRaises(Refused):
            attach_release(state, "test", 1, dict(release, trusted_sha="d" * 40), TRUSTED)
        state = attach_release(state, "test", 1, release, TRUSTED)[0]
        self.assertFalse(build_needed(state["environments"]["test"], TRUSTED))
        # Stop and resume the same source after the default branch advanced: the
        # retained release is kept but rebuilt, never combined with newer charts.
        state = self.apply(state, self.request("stop", 2))
        state = self.apply(state, self.request("resume", 3))
        entry = state["environments"]["test"]
        self.assertEqual(entry["release"], release)
        self.assertFalse(build_needed(entry, TRUSTED))
        self.assertTrue(build_needed(entry, "d" * 40))
        # Releases recorded before the trusted revision was tracked are rebuilt too.
        self.assertTrue(build_needed(dict(entry, release={"source_sha": "a" * 40, "images": images}), TRUSTED))

    def test_preserve_manual_normal_override_on_update_and_resume(self):
        request = self.request(identity="pr-12", mode="normal")
        request["source_ref"] = "pr/12"
        state = self.apply({}, request)
        state = self.apply(
            state, dict(request, action="update", sequence=2, sha="b" * 40, mode="")
        )
        state = self.apply(state, dict(request, action="stop", sequence=3, mode=""))
        state = self.apply(state, dict(request, action="resume", sequence=4, mode=""))
        self.assertFalse(state["environments"]["pr-12"]["spot"])

    def test_fork_approval_cannot_follow_head(self):
        request = self.request(identity="pr-1", fork=True, approved_sha="a" * 40)
        request["source_ref"] = "pr/1"
        state = self.apply({}, request)
        with self.assertRaises(Refused):
            self.apply(state, dict(request, action="resume", sequence=2, sha="b" * 40))

    def test_request_for_second_pr_waits_without_discarding_first(self):
        first = self.request(identity="pr-1")
        first["source_ref"] = "pr/1"
        state = self.apply({}, first)
        state["environments"]["pr-1"]["applied"] = {"running": True}
        second = dict(first, environment="pr-2", source_ref="pr/2", sequence=2)
        result = self.apply(state, second)
        self.assertEqual(result["environments"]["pr-1"], state["environments"]["pr-1"])
        self.assertEqual(
            result["environments"]["pr-2"]["status"], "waiting_for_pr_slot"
        )

    def test_create_never_overwrites_a_different_source(self):
        state = self.apply({}, self.request())
        with self.assertRaises(Refused):
            self.apply(state, dict(self.request(sequence=2), sha="b" * 40))

    def test_no_production_or_arbitrary_environment(self):
        for identity in ["production", "main", "pr-0", "../test", "test;echo bad"]:
            with self.assertRaises(Refused):
                self.apply({}, self.request(identity=identity))

    def test_only_exact_commands(self):
        self.assertEqual(preview_command("/preview stop")["action"], "stop")
        self.assertEqual(
            preview_command("/preview up normal " + "a" * 40)["approved_sha"], "a" * 40
        )
        for body in [
            "please /preview up",
            "/preview up\necho bad",
            "/preview destroy; bad",
            "/preview up $(bad)",
        ]:
            self.assertIsNone(preview_command(body))

    def test_update_keeps_the_force_of_a_stop_that_has_not_completed(self):
        request = self.request(identity="develop")
        request["source_ref"] = "develop/0.1.0"
        state = self.apply({}, request)
        state = self.apply(state, dict(request, action="stop", sequence=2, force=True))
        update = dict(request, action="update", sequence=3, sha="b" * 40)
        entry = self.apply(state, update)["environments"]["develop"]
        self.assertEqual((entry["desired"], entry["force"]), ("stopped", True))
        # The update's own request cannot be weaker than the stop it follows,
        # and a second update still sees the stop pending.
        state = self.apply(state, update)
        entry = self.apply(state, dict(update, sequence=4, sha="c" * 40))["environments"]["develop"]
        self.assertEqual((entry["desired"], entry["force"]), ("stopped", True))
        # A completed stop has nothing left to force.
        state["environments"]["develop"]["status"] = "stopped"
        entry = self.apply(state, dict(update, sequence=5, sha="d" * 40))["environments"]["develop"]
        self.assertFalse(entry["force"])

    def test_update_does_not_carry_force_onto_a_running_environment(self):
        request = self.request("up", identity="develop", force=True)
        request["source_ref"] = "develop/0.1.0"
        state = self.apply({}, dict(request, action="create"))
        state = self.apply(state, request | {"sequence": 2})
        self.assertTrue(state["environments"]["develop"]["force"])
        update = dict(request, action="update", sequence=3, sha="b" * 40)
        entry = self.apply(state, update | {"force": False})["environments"]["develop"]
        self.assertEqual((entry["desired"], entry["force"]), ("running", False))

    def test_iam_conditions_use_only_documented_functions_and_operator_limit(self):
        import re

        # Functions documented in Google Cloud IAM Conditions attribute reference
        # and resource/tag/api condition helpers used in this repository.
        allowed_functions = {
            "startsWith",
            "endsWith",
            "extract",
            "getAttribute",
            "hasOnly",
            "matchTag",
        }
        # Pattern for HCL string assignment: expression = "..."
        expr_pattern = re.compile(r'^\s*expression\s*=\s*"((?:\\.|[^"\\])*)"\s*$', re.M)
        # Strip single-quoted CEL literals and Terraform ${...} interpolations before
        # scanning for `.func(` calls and logical operators.
        interp_pattern = re.compile(r"\$\{[^}]*\}")
        single_str_pattern = re.compile(r"'(?:\\.|[^'\\])*'")
        double_str_pattern = re.compile(r'"(?:\\.|[^"\\])*"')
        func_pattern = re.compile(r"\.([A-Za-z_][A-Za-z0-9_]*)\s*\(")
        logic_pattern = re.compile(r"&&|\|\||!(?!=)")

        gcp_root = Path(__file__).resolve().parents[1]
        found = 0
        violations = []
        for path in sorted(gcp_root.rglob("*.tf")):
            text = path.read_text()
            for match in expr_pattern.finditer(text):
                found += 1
                raw = match.group(1).replace(r"\"", '"').replace(r"\\", "\\")
                cleaned = interp_pattern.sub("", raw)
                cleaned = single_str_pattern.sub("''", cleaned)
                cleaned = double_str_pattern.sub('""', cleaned)
                for fn in func_pattern.findall(cleaned):
                    if fn not in allowed_functions:
                        violations.append(f"{path.relative_to(gcp_root)}: undocumented function .{fn}()")
                op_count = len(logic_pattern.findall(cleaned))
                if op_count > 12:
                    violations.append(f"{path.relative_to(gcp_root)}: {op_count} logical operators (max 12)")

        self.assertGreater(found, 0, "expected to inspect IAM condition expressions")
        self.assertEqual(violations, [], "\n".join(violations))

    def test_memory_recovery_alert_events_are_emitted_by_server(self):
        import re

        repo_root = Path(__file__).resolve().parents[4]
        tf = (repo_root / "enterprise" / "infra" / "gcp" / "bootstrap" / "memory_recovery.tf").read_text()
        events = set(re.findall(r'jsonPayload\.event=\\"(memory_recovery_[a-z_]+)\\"', tf))
        self.assertTrue(events, "expected memory_recovery alert events in bootstrap/memory_recovery.tf")

        # Pre-existing on develop: `memory_archives` alert ORs this legacy name
        # with `memory_recovery_command_failed` + `action="backup-all"`.
        legacy_absent_on_develop = {"memory_recovery_archive_failed"}
        sources = "\n".join(
            path.read_text()
            for path in (repo_root / "server" / "src" / "apps" / "knowledge").rglob("*.rs")
        )
        missing = sorted(
            event
            for event in events - legacy_absent_on_develop
            if f'"{event}"' not in sources
        )
        self.assertEqual(
            missing,
            [],
            f"Terraform alert events missing from server knowledge sources: {missing}",
        )


if __name__ == "__main__":
    unittest.main()
