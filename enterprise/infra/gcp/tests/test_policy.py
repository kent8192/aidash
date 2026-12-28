# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

"""Behavioral regressions for lifecycle races, authorization, and idle semantics."""

from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "control"))
from policy import (
    Refused,
    attach_release,
    build_needed,
    failed_stop_due,
    idle_due,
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

    def test_stale_rerun_cannot_undo_destroy(self):
        state = self.apply({}, self.request())
        state = self.apply(state, self.request("destroy", 5))
        for action in ["create", "up", "resume", "update"]:
            self.assertEqual(self.apply(state, self.request(action, 4)), state)
        with self.assertRaises(Refused):
            self.apply(state, self.request("create", 6))

    def test_release_requires_immutable_auxiliary_images(self):
        state = self.apply({}, self.request())
        images = {
            name: f"us-central1-docker.pkg.dev/fixture/aidash/{name}@sha256:{'a' * 64}"
            for name in ("app", "postgres", "sandbox", "observer", "nats", "control", "edge", "caddy")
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
            for name in ("app", "postgres", "sandbox", "observer", "nats", "control", "edge", "caddy")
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

    def test_unknown_or_old_observation_defers_shutdown(self):
        value = dict(
            protocol="aidash-infra-activity/1",
            busy=False,
            observed_at=10000,
            last_active=0,
        )
        self.assertTrue(idle_due(value, 10000))
        self.assertFalse(idle_due(value, 10000, keepalive_at=9999))
        self.assertFalse(idle_due(dict(value, busy=True), 10000))
        self.assertFalse(idle_due(dict(value, last_active=9999), 10000))
        with self.assertRaises(Refused):
            idle_due(value, 10121)
        with self.assertRaises(Refused):
            idle_due(dict(value, protocol="unknown"), 10000)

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


if __name__ == "__main__":
    unittest.main()
