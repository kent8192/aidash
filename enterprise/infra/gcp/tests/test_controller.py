# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

"""Exercise complete reconciliation with cloud boundaries replaced, not the policy."""

from contextlib import ExitStack, contextmanager, redirect_stdout
from copy import deepcopy
import io
import json
import os
from pathlib import Path
import sys
import subprocess
from tempfile import TemporaryDirectory
import unittest
import urllib.error
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "control"))
sys.path.insert(0, str(Path(__file__).resolve().parent))
import backup
import controller
from cloud import Terraform as NativeTerraform, operation_budget
from kubefake import PROJECT, WORKLOAD_ROOT, FakeCluster
from policy import IMAGE_KINDS, Refused, transition


SHA = "a" * 40
# The trusted commit this controller run reconciles from.
TRUSTED = "c" * 40
CONFIG = {"repository": "kent8192/aidash", "project_id": PROJECT, "develop_branch": "develop/0.1.0"}
RUNTIME = {
    "AIDASH_OIDC_CLIENT_ID": "client",
    "AIDASH_OIDC_CLIENT_SECRET": "client-secret",
    "AIDASH_PROVIDER_FINGERPRINT_KEY": "f" * 32,
}
IMAGES = {
    kind: f"us-central1-docker.pkg.dev/{PROJECT}/aidash/{kind}@sha256:{'d' * 64}"
    for kind in IMAGE_KINDS
}


def descriptor(identity, broker=True, kid="version-1"):
    return {
        "fingerprint_key": {"env": "AIDASH_PROVIDER_FINGERPRINT_KEY"},
        "store": {"kind": "secret_manager", "byok_project_id": "aidash-byok-fixture", "environment_id": identity},
        "broker": {"endpoint": "https://broker.run.app/api/v1", "issuer": "https://broker.run.app", "audience": identity, "kid": kid} if broker else None,
        "tenant_secret_broker": {"endpoint": "https://tenant-broker.run.app", "issuer": "aidash-server", "audience": identity + "-tsec", "kid": "server-" + kid} if broker else None,
    }


def seal(identity):
    return [
        ("admission", identity, "close"),
        ("prepare_observation", identity), ("activity", identity),
        ("scale", identity, "server", 0),
        ("scale", identity, "worker", 0),
        ("observe", identity),
        ("activity", identity),
    ]


def unseal(identity):
    return [("scale", identity, "server", 1), ("scale", identity, "worker", 1), ("admission", identity, "open")]



class ProductionSourceTests(unittest.TestCase):
    def verify(self, trusted_sha):
        entry = {"sha": SHA, "main_sha": "b" * 40,
                 "release": {"source_sha": SHA, "trusted_sha": trusted_sha, "images": deepcopy(IMAGES)}}
        config = dict(CONFIG, staging_project_id=PROJECT)
        with patch.object(controller.delivery, "authorize_production", return_value={"sha": SHA}):
            controller.verify_source(config, "production", entry)

    def test_retained_bundle_must_be_built_from_the_release_source(self):
        self.verify(SHA)
        with self.assertRaises(Refused):
            self.verify(TRUSTED)


class MemoryStore:
    def __init__(self):
        self.state = {"environments": {}}
        self.locked = False

    def read(self, key):
        return deepcopy(self.state), "1"

    def mutate(self, callback):
        self.state, value = callback(deepcopy(self.state))
        return value

    @contextmanager
    def lock(self, wait_seconds=0):
        if self.locked:
            raise RuntimeError("lifecycle lock is busy")
        self.locked = True
        try:
            yield
        finally:
            self.locked = False


class CloudFixture:
    def __init__(self):
        self.managed = {}
        self.plans = []
        self.configuration = {}
        self.brokers = {}
        self.gcip = {}
        self.resource_changes = []
        self.output_changes = {}
        self.applied = False

    def broker_configuration_changed(self, store, environments):
        return self.brokers != self.broker_configuration(environments)

    def broker_configuration_in_state(self, store):
        return deepcopy(self.brokers)

    def broker_configuration(self, environments):
        return {
            key: dict(value, enabled=value.get("enabled") or False)
            for key, value in self.configuration.get("credential_brokers", {}).items()
            if key in environments
        }

    def configuration_in_state(self, store):
        return deepcopy(self.managed)

    def apply(self, managed, retiring=(), starting=(), before_apply=None):
        if before_apply:
            before_apply({"resource_changes": deepcopy(self.resource_changes), "output_changes": deepcopy(self.output_changes)})
        # The same authorization rules as cloud.fence_change, at intent level.
        for identity, value in managed.items():
            if value["running"] and not self.managed.get(identity, {}).get("running") and identity not in starting:
                raise RuntimeError("plan would start an Environment node pool without a current explicit start authorization")
            if value["published"] and not (value["running"] and value["address"]):
                raise AssertionError("DNS requires a running Environment address")
        if set(self.managed) - set(managed) - set(retiring):
            raise RuntimeError("plan would delete a node pool without explicit retirement")
        self.plans.append((deepcopy(managed), set(retiring)))
        self.managed = deepcopy(managed)
        self.brokers = deepcopy(self.broker_configuration(managed))
        self.applied = True

    def outputs(self):
        return {
            key: dict(
                namespace="aidash-" + key,
                hostname=f"{key}.aidash.run",
                runtime_secret=key, workload_root=WORKLOAD_ROOT,
                server_service_account=f"{key}-server@{PROJECT}.iam.gserviceaccount.com",
                egress_service_account=f"{key}-egress@{PROJECT}.iam.gserviceaccount.com",
                worker_service_account=f"{key}-worker@{PROJECT}.iam.gserviceaccount.com",
                provider_credentials=None,
                memory_recovery={"required": key == "production" or self.managed[key].get("recovery_protected", False), "history_bucket": key + "-history",
                                 "archive_bucket": key + "-archives",
                                 "backup_service_account": f"{key}-backup@{PROJECT}.iam.gserviceaccount.com",
                                 "prune_service_account": f"{key}-prune@{PROJECT}.iam.gserviceaccount.com"},
                gcip=deepcopy(self.gcip),
            )
            for key in self.managed
        }

    def shared_outputs(self):
        return {
            "cluster": dict(
                name="aidash", location="us-central1-a", project_id=PROJECT,
                workload_pool=PROJECT + ".svc.id.goog", pod_cidr="10.44.0.0/14",
            ) if self.applied else None,
            "preview_tls_volume_handle": f"projects/{PROJECT}/zones/us-central1-a/disks/aidash-preview-tls",
        }


class ReconcileFixture:
    def setUp(self):
        self.store = MemoryStore()
        self.cloud = CloudFixture()
        self.config = deepcopy(CONFIG)
        self.sequence = 0
        self.calls = []
        self.kube = FakeCluster(self.calls)
        self.closed = set()
        self.retirement_failure = False
        self.context = ExitStack()
        self.addCleanup(self.context.close)
        replacements = {
            "Terraform": self.terraform,
            "ci_success": lambda *args: None,
            "provision_secret": lambda *args: deepcopy(RUNTIME),
            "public_health": lambda *args: None,
            "github": self.github,
            "retire_provider_credentials": self.retire_credentials,
            "trusted_revision": lambda: TRUSTED,
        }
        for key, value in replacements.items():
            self.context.enter_context(patch.object(controller, key, value))
        self.context.enter_context(patch.object(controller.kube, "connect", lambda config, cluster, directory: self.kube))
        self.context.enter_context(patch.object(controller.kube.time, "sleep"))
        self.context.enter_context(
            patch.object(controller.time, "time", return_value=10000)
        )

    @property
    def busy(self):
        return bool(self.kube.busy)

    @busy.setter
    def busy(self, value):
        self.kube.busy = {"test", "develop", "pr-1", "pr-2"} if value is True else set(value or ())

    @property
    def idle(self):
        return bool(self.kube.idle)

    @idle.setter
    def idle(self, value):
        self.kube.idle = {"test", "develop", "pr-1", "pr-2"} if value else set()

    def github(self, path):
        identity = "pr-" + path.rsplit("/", 1)[1]
        return dict(
            state="closed" if identity in self.closed else "open",
            base={"ref": "main"},
            head={"sha": self.store.state["environments"][identity]["sha"]},
        )

    def terraform(self, root, configuration):
        self.cloud.configuration = configuration
        return self.cloud

    def request(self, identity="test", action="create", **extra):
        self.sequence += 1
        request = dict(
            environment=identity,
            action=action,
            sequence=self.sequence,
            sha=SHA,
            source_ref="pr/" + identity[3:] if identity.startswith("pr-") else "main",
            source_repo=CONFIG["repository"],
        )
        request.update(extra)
        self.store.state = transition(self.store.state, request, "c" * 12, 0)[0]
        entry = self.store.state["environments"][identity]
        if action not in {"stop", "destroy"}:
            entry["release"] = {"source_sha": entry["sha"], "trusted_sha": TRUSTED, "images": deepcopy(IMAGES)}
        return entry

    def retire_credentials(self, config, identity):
        if config.get("byok_project_id"):
            self.calls.append(("retire_secrets", identity))
            if self.retirement_failure:
                raise RuntimeError("retirement inventory unavailable")

    def reconcile(self, byok=False):
        config = dict(self.config, byok_project_id="fixture-byok") if byok else self.config
        controller.reconcile(config, self.store)

    def deployed(self, identity):
        return ("helm", identity, "app") in self.calls

    def stopped(self, identity):
        return ("scale", identity, "runner", 0) in self.calls

    def managed_outputs(self, provider):
        outputs = self.cloud.outputs

        def values():
            result = outputs()
            for identity, output in result.items():
                output["provider_credentials"] = provider(identity)
            return result

        return patch.object(self.cloud, "outputs", side_effect=values)

    def partial_start(self):
        prior = self.request("develop", action="up", source_ref="develop/0.1.0", sha="b" * 40)
        managed = dict(kind="develop", generation=prior["generation"], incarnation=prior["incarnation"],
                       running=True, published=False, address=None, spot=False, nodes=1,
                       release_sha=prior["sha"])
        self.request("develop", action="up", source_ref="develop/0.1.0")
        self.config["gcip_tenants"] = {"company": {"tenant": "acme"}}
        # Terraform may persist the input output before creating any node pool.
        snapshot = Mock()
        resources = [{
            "mode": "managed", "type": "google_container_node_pool",
            "module": f'module.environment["{identity}"]', "name": "environment",
            "instances": [{"attributes": {"node_count": 1 if value["running"] else 0}}],
        } for identity, value in self.cloud.managed.items()]
        snapshot.read.return_value = ({"resources": resources, "outputs": {
            "managed_configuration": {"value": dict(self.cloud.managed, develop=managed)},
        }}, "1")
        return patch.object(self.cloud, "configuration_in_state", side_effect=lambda store:
                            NativeTerraform.configuration_in_state(self.cloud, snapshot))


class ReconcileTests(ReconcileFixture, unittest.TestCase):
    def test_nonproduction_protection_survives_deployment_stop_and_resume(self):
        self.config["develop_branch"] = "develop/0.1.0"
        for identity in ("test", "develop", "pr-1"):
            with self.subTest(identity=identity):
                self.config["recovery_protected"] = {identity: True}
                source_ref = "develop/0.1.0" if identity == "develop" else "main"
                if identity.startswith("pr-"):
                    source_ref = "pr/1"
                self.request(identity, source_ref=source_ref)
                self.reconcile()
                namespace = "aidash-" + identity
                self.assertTrue(self.cloud.managed[identity].get("recovery_protected"))
                self.assertTrue(self.kube.releases[(namespace, "app")]["memoryRecovery"]["protection"]["required"])
                # Omitting or disabling the opt-in cannot downgrade an already
                # provisioned Home when the controller rebuilds desired state.
                self.config.pop("recovery_protected")
                self.request(identity, action="resume", source_ref=source_ref, sha="b" * 40)
                self.reconcile()
                self.assertTrue(self.cloud.managed[identity]["recovery_protected"])
                self.request(identity, action="stop", source_ref=source_ref)
                self.reconcile()
                self.assertTrue(self.cloud.managed[identity]["recovery_protected"])
                self.config["recovery_protected"] = {identity: False}
                self.request(identity, action="resume", source_ref=source_ref, sha="b" * 40)
                self.reconcile()
                self.assertTrue(self.cloud.managed[identity]["recovery_protected"])
                self.assertTrue(self.kube.releases[(namespace, "app")]["memoryRecovery"]["protection"]["required"])
                self.request(identity, action="stop", source_ref=source_ref)
                self.reconcile()

    def test_partial_start_recovers_through_shared_refresh_then_current_start(self):
        partial = self.partial_start()
        requested = deepcopy(self.store.state["environments"]["develop"])
        with partial:
            self.reconcile()
        entry = self.store.state["environments"]["develop"]
        self.assertEqual(entry["status"], "ready")
        self.assertTrue(entry["published"])
        self.assertFalse(entry["start_pending"])
        self.assertEqual(entry["incarnation"], requested["incarnation"])
        self.assertEqual(self.cloud.managed["develop"]["generation"], requested["generation"])
        self.assertEqual(self.cloud.managed["develop"]["release_sha"], SHA)
        self.assertEqual(self.calls.count(("migrate", "develop")), 1)
        self.reconcile()
        self.assertEqual(self.calls.count(("migrate", "develop")), 1)

    def test_partial_start_without_a_pending_start_stays_interrupted(self):
        partial = self.partial_start()
        self.store.state["environments"]["develop"]["start_pending"] = False
        with partial:
            self.reconcile()
        entry = self.store.state["environments"]["develop"]
        self.assertEqual(entry["status"], "interrupted")
        self.assertEqual(entry["desired"], "stopped")
        self.assertFalse(self.cloud.managed["develop"]["running"])
        self.assertFalse(self.deployed("develop"))

    def test_newer_stop_fences_a_partially_applied_start(self):
        partial = self.partial_start()
        self.request("develop", action="stop", source_ref="develop/0.1.0")
        with partial:
            self.reconcile()
        entry = self.store.state["environments"]["develop"]
        self.assertEqual(entry["status"], "stopped")
        self.assertFalse(entry["start_pending"])
        self.assertFalse(self.cloud.managed["develop"]["running"])
        self.assertFalse(self.deployed("develop"))

    def test_create_installs_dependencies_migrates_with_writers_stopped_then_publishes(self):
        self.request()
        applies = []
        apply = self.cloud.apply

        def recorded_apply(managed, **kwargs):
            applies.append((deepcopy(managed["test"]), len(self.calls)))
            apply(managed, **kwargs)

        created = []
        create = self.kube.create
        def record_job(manifest):
            if manifest["kind"] == "Job":
                created.append(manifest)
            create(manifest)
        with patch.object(self.cloud, "apply", side_effect=recorded_apply), patch.object(self.kube, "create", record_job):
            self.reconcile()
        issuer, migration = created
        self.assertEqual(issuer["metadata"]["name"], controller.kube.BOOTSTRAP_ISSUER)
        self.assertEqual(issuer["spec"]["activeDeadlineSeconds"], 3600)
        pod = issuer["spec"]["template"]["spec"]
        self.assertEqual(pod["serviceAccountName"], "app-aidash-server")
        self.assertEqual(pod["containers"][0]["args"], ["serve", "--issuer-only"])
        self.assertEqual(migration["spec"]["template"]["spec"]["serviceAccountName"], "app-aidash-migration")
        self.assertIsNone(self.kube.get("job", controller.kube.BOOTSTRAP_ISSUER, "aidash-test"))
        entry = self.store.state["environments"]["test"]
        self.assertEqual(entry["status"], "ready")
        events = [call for call in self.calls if call[0] in {"helm", "migrate", "admission"} or call[:3] == ("scale", "test", "server")]
        self.assertEqual(events, [
            ("helm", "test", "app"), ("helm", "test", "env"), ("migrate", "test"),
            ("scale", "test", "server", 1), ("admission", "test", "open"),
        ])
        # Node pool first without DNS; DNS only with the edge address, before admission opens.
        self.assertEqual([(value["running"], value["published"], value["address"]) for value, _ in applies], [
            (True, False, None), (True, True, "203.0.113.1"),
        ])
        self.assertLessEqual(applies[1][1], self.calls.index(("admission", "test", "open")))
        app = self.kube.releases[("aidash-test", "app")]
        self.assertEqual(app["server"]["replicas"], 0)
        self.assertEqual(app["release"]["sourceSha"], SHA)
        self.assertEqual(app["image"], {"repository": IMAGES["app"].split("@")[0], "digest": "sha256:" + "d" * 64})
        self.assertEqual(app["trustedProxy"], {"cidrs": ["10.44.0.0/14"]})
        self.assertEqual(app["execution"]["runner"]["image"], IMAGES["control"])
        env = self.kube.releases[("aidash-test", "env")]
        self.assertEqual(env["edge"]["existingTlsClaim"], "")
        self.assertEqual(env["activity"]["collectorImage"], IMAGES["control"])
        runtime = self.kube.secret("aidash-test", "app-runtime")
        tokens = self.kube.secret("aidash-test", "aidash-identity")
        # Servers log in as the role row-level security binds, never as the superuser.
        self.assertNotIn("DATABASE_URL", runtime)
        self.assertEqual(runtime["AIDASH_OIDC_PUBLIC_ORIGIN"], "https://test.aidash.run")
        self.assertEqual(set(tokens), {"framework"})
        self.assertEqual(app["workloadCertificates"]["kmsVersion"], WORKLOAD_ROOT["kms_version"])
        self.assertIsNone(self.kube.get("secret", "env-postgres", "aidash-test"))
        # Retained identity is generated once and never regenerated.
        self.request(action="resume", sha="b" * 40)
        self.reconcile()
        self.assertEqual(self.kube.secret("aidash-test", "aidash-identity"), tokens)

    def test_quiet_running_staging_receives_tls_rotation_without_redeploying_the_application(self):
        self.request("develop", source_ref="develop/0.1.0")
        self.reconcile()
        entry = deepcopy(self.store.state["environments"]["develop"])
        output = self.cloud.outputs()
        output["develop"]["hostname"] = "0123456789abcdef" * 2 + ".preview.aidash.run"
        self.config["preview_tls_secret"] = "aidash-preview-wildcard-tls"
        with TemporaryDirectory() as directory:
            root = Path(directory)
            subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
                            "-subj", "/CN=*.preview.aidash.run", "-addext", "subjectAltName=DNS:*.preview.aidash.run",
                            "-out", str(root / "cert"), "-keyout", str(root / "key")], check=True,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            bundle = {"certificate_pem": (root / "cert").read_text(), "private_key_pem": (root / "key").read_text()}
            self.calls.clear()
            with patch.object(self.cloud, "outputs", return_value=output), patch.object(controller.delivery, "run", return_value=json.dumps(bundle).encode()):
                self.reconcile()
                self.assertEqual(self.kube.secret("aidash-develop", "aidash-preview-tls")["tls.crt"], bundle["certificate_pem"])
                self.reconcile()
        current = self.store.state["environments"]["develop"]
        self.assertEqual(current["status"], "ready")
        for key in ("generation", "sha", "release", "outcome_at", "outcome_run_id"):
            self.assertEqual(current[key], entry[key])
        self.assertFalse(any(call[0] in {"helm", "migrate", "scale"} for call in self.calls))

    def test_ready_environment_reconciles_broker_enable_rotation_disable_and_removal(self):
        self.request()
        self.reconcile()
        self.assertEqual(self.store.state["environments"]["test"]["status"], "ready")
        broker = {"enabled": True, "image": "sha256:" + "a" * 64}
        for desired in [
            broker,
            dict(broker, image="sha256:" + "b" * 64),
            dict(broker, enabled=False),
            None,
        ]:
            with self.subTest(desired=desired):
                previously_enabled = self.cloud.brokers.get("test", {}).get("enabled", False)
                self.config["credential_brokers"] = {"retired": broker}
                expected = {} if desired is None else {"test": desired}
                self.config["credential_brokers"].update(expected)
                self.cloud.plans.clear()
                self.calls.clear()
                self.reconcile()
                self.assertEqual(len(self.cloud.plans), 1)
                self.assertEqual(self.cloud.brokers, expected)
                self.assertTrue(self.cloud.managed["test"]["running"])
                self.assertFalse(self.deployed("test") or self.stopped("test"))
                drain_required = previously_enabled or bool((desired or {}).get("enabled"))
                self.assertEqual(("observe", "test") in self.calls, drain_required)
                self.assertEqual(("admission", "test", "open") in self.calls, drain_required)
                self.cloud.plans.clear()
                self.reconcile()
                self.assertEqual(self.cloud.plans, [])

    def test_live_broker_disable_removal_and_rotation_wait_before_any_apply(self):
        broker = {"enabled": True, "image": "initial"}
        self.config["credential_brokers"] = {"test": broker}
        self.request()
        self.reconcile()
        for desired in [{"test": dict(broker, enabled=False)}, {}, {"test": dict(broker, image="rotated")}]:
            with self.subTest(desired=desired):
                self.config["credential_brokers"] = {"test": broker}
                self.reconcile()
                self.config["credential_brokers"] = desired
                self.cloud.plans.clear()
                self.calls.clear()
                self.busy = True
                self.reconcile()
                self.assertEqual(self.cloud.plans, [])
                self.assertEqual(self.cloud.brokers, {"test": broker})
                self.assertEqual(self.store.state["environments"]["test"]["status"], "waiting_for_active_work")
                self.assertEqual(self.calls, seal("test") + unseal("test"))
                self.busy = False
                self.calls.clear()
                apply = self.cloud.apply
                def recorded_apply(managed, apply=apply, **kwargs):
                    self.calls.append(("broker_apply", "test"))
                    apply(managed, **kwargs)
                with patch.object(self.cloud, "apply", side_effect=recorded_apply):
                    self.reconcile()
                self.assertLess(self.calls.index(("observe", "test")), self.calls.index(("broker_apply", "test")))
                self.assertIn(("admission", "test", "open"), self.calls)
                self.assertFalse(self.deployed("test") or self.stopped("test"))
                self.assertEqual(self.cloud.brokers, desired)
                self.cloud.plans.clear()
                self.calls.clear()
                self.reconcile()
                self.assertEqual(self.cloud.plans, [])

    def test_project_change_refuses_before_cleanup_or_apply(self):
        self.request()
        self.reconcile(byok=True)
        self.request(action="destroy")
        self.calls.clear()
        before = deepcopy(self.store.state)
        plans = deepcopy(self.cloud.plans)
        self.cloud.configuration = dict(CONFIG, byok_project_id="")
        applied = {"outputs": {
            "managed_configuration": {"value": deepcopy(self.cloud.managed)},
            "byok_project_id": {"value": "fixture-byok"},
            "environments": {"value": {"test": {"byok_project_id": "fixture-byok"}}},
        }}
        read = self.store.read
        with (
            patch.object(self.store, "read", side_effect=lambda key:
                (deepcopy(applied), "1") if key.endswith("default.tfstate") else read(key)),
            patch.object(self.cloud, "configuration_in_state", side_effect=lambda store:
                NativeTerraform.configuration_in_state(self.cloud, store)),
        ):
            for configured in ["", "replacement-byok"]:
                with self.subTest(configured=configured):
                    self.cloud.configuration["byok_project_id"] = configured
                    with self.assertRaisesRegex(RuntimeError, "Restore the applied BYOK project"):
                        controller.reconcile(self.cloud.configuration, self.store)
        self.assertEqual(self.calls, [])
        self.assertEqual(self.cloud.plans, plans)
        self.assertEqual(self.store.state, before)

    def broker_pair(self):
        brokers = {identity: {"enabled": True, "image": "initial"} for identity in ["develop", "test"]}
        self.config["develop_branch"] = "develop/0.1.0"
        self.config["credential_brokers"] = brokers
        for identity in brokers:
            self.request(identity, source_ref="develop/0.1.0" if identity == "develop" else "main")
            self.reconcile()
        return brokers

    def test_failed_broker_apply_restoration_still_attempts_every_environment(self):
        self.broker_pair()
        self.config["credential_brokers"] = {}
        self.calls.clear()
        self.kube.fail(("admission", "develop", "open"), RuntimeError("unseal unavailable"))
        with patch.object(self.cloud, "apply", side_effect=RuntimeError("apply unavailable")), self.assertRaisesRegex(RuntimeError, "admission restoration failed") as failure:
            self.reconcile()
        self.assertEqual(self.calls, seal("develop") + seal("test") + unseal("develop") + unseal("test"))
        self.assertIn("apply unavailable", str(failure.exception.__context__))

    def test_broker_deadline_restores_presealed_environments_with_a_fresh_cleanup_budget(self):
        from cloud import DEADLINE
        brokers = self.broker_pair()
        for stage in ["preflight", "apply"]:
            with self.subTest(stage=stage):
                self.config["credential_brokers"] = {}
                self.calls.clear()
                def expire(namespace, stage=stage):
                    if stage == "preflight" and namespace == "aidash-test":
                        DEADLINE.set(0)
                        controller.bounded_timeout(1)
                def deadline_apply(*args, **kwargs):
                    self.calls.append(("apply", "all"))
                    DEADLINE.set(0)
                    controller.bounded_timeout(1)
                self.kube.on_observe = expire
                with controller.operation_budget(60), patch.object(self.cloud, "apply", side_effect=deadline_apply), self.assertRaises(controller.OperationDeadline):
                    self.reconcile()
                self.kube.on_observe = None
                expected = seal("develop")
                if stage == "apply":
                    expected += seal("test") + [("apply", "all")] + unseal("develop") + unseal("test")
                else:
                    # The expired seal cannot even start its own restore command.
                    expected += seal("test")[:-1] + unseal("develop")
                self.assertEqual(self.calls, expected)
                self.assertEqual(self.cloud.brokers, brokers)
                self.assertFalse(self.store.locked)

    def test_byok_retirement_freezes_writers_without_starting_a_stopped_environment(self):
        for running in [True, False]:
            with self.subTest(running=running):
                self.request()
                self.reconcile()
                if not running:
                    self.request(action="stop")
                    self.reconcile()
                self.request(action="destroy")
                self.calls.clear()
                plans = len(self.cloud.plans)
                apply = self.cloud.apply

                def recorded_apply(managed, apply=apply, **kwargs):
                    self.calls.append(("apply", bool(kwargs.get("retiring"))))
                    if kwargs.get("retiring") or "test" not in managed:
                        self.assertIn(("retire_secrets", "test"), self.calls)
                    apply(managed, **kwargs)

                with patch.object(self.cloud, "apply", side_effect=recorded_apply):
                    self.reconcile(byok=True)
                self.assertNotIn("test", self.cloud.managed)
                self.assertEqual(any(value["test"]["running"] for value, _ in self.cloud.plans[plans:] if "test" in value), running)
                self.assertNotIn(("observe", "test"), self.calls)
                self.assertNotIn(("admission", "test", "open"), self.calls)
                self.assertFalse(self.deployed("test"))
                freeze = self.calls.index(("scale", "test", "server", 0))
                self.assertLess(freeze, self.calls.index(("retire_secrets", "test")))
                self.assertLess(self.calls.index(("retire_secrets", "test")), self.calls.index(("apply", True)))
                self.assertLess(self.calls.index(("delete_namespace", "aidash-test")), self.calls.index(("apply", True)))

    def test_byok_cleanup_failure_preserves_identity_and_disks_then_retries(self):
        self.request()
        self.reconcile()
        self.request(action="destroy")
        self.calls.clear()
        self.retirement_failure = True
        plans = len(self.cloud.plans)
        with self.assertRaises(RuntimeError):
            self.reconcile(byok=True)
        self.assertIn("test", self.cloud.managed)
        self.assertEqual(self.store.state["environments"]["test"]["status"], "failed")
        self.assertFalse(any(retiring for _, retiring in self.cloud.plans[plans:]))
        self.assertLess(self.calls.index(("admission", "test", "close")), self.calls.index(("retire_secrets", "test")))
        self.assertNotIn(("admission", "test", "open"), self.calls)
        self.assertFalse(any(call[0] in {"delete_namespace", "delete_disk"} for call in self.calls))
        self.retirement_failure = False
        self.reconcile(byok=True)
        self.assertNotIn("test", self.cloud.managed)

    def test_provider_descriptor_change_waits_for_work_then_reloads_once_without_restarting(self):
        self.request()
        self.reconcile()
        expected = descriptor("test")
        with self.managed_outputs(lambda identity: expected if self.cloud.brokers.get(identity, {}).get("enabled") else None):
            for enabled in [True, False]:
                self.config["credential_brokers"] = {"test": {"enabled": enabled, "image": "fixture"}}
                self.calls.clear()
                self.busy = True
                self.reconcile()
                self.assertEqual(self.store.state["environments"]["test"]["status"], "waiting_for_active_work")
                self.assertFalse(self.deployed("test") or self.stopped("test"))
                self.busy = False
                self.calls.clear()
                self.reconcile()
                entry = self.store.state["environments"]["test"]
                self.assertEqual(entry["status"], "ready")
                self.assertEqual(entry["provider_credentials"], expected if enabled else None)
                self.assertEqual([call for call in self.calls if call[0] in {"helm", "migrate"}], [("helm", "test", "app")])
                app = self.kube.releases[("aidash-test", "app")]
                self.assertEqual(app["providerCredentials"]["settings"], expected if enabled else {"fingerprint_key": None, "store": None, "broker": None, "tenant_secret_broker": None})
                self.assertEqual(app["release"]["sourceSha"], SHA)
                self.assertFalse(self.stopped("test"))
                self.calls.clear()
                self.cloud.plans.clear()
                self.reconcile()
                self.assertEqual(self.cloud.plans, [])
                self.assertFalse(self.deployed("test"))

    def test_gcip_changes_refresh_all_running_and_retained_stopped_environments(self):
        self.request()
        self.reconcile()
        self.request("pr-1")
        self.reconcile()
        self.request("develop", source_ref="develop/0.1.0")
        self.reconcile()
        self.request(action="stop")
        self.reconcile()
        pending = self.request(
            "develop", "update", sha="b" * 40, source_ref="develop/0.1.0"
        )
        pending["release"] = None
        config = dict(CONFIG, gcip_tenants={"company": {"tenant": "old"}})
        secrets = {}
        original_apply = self.cloud.apply

        def apply(*args, **kwargs):
            # Every running Environment is fenced before the shared input is
            # applied, including one processed later in the environment loop.
            for identity in ("pr-1", "develop"):
                self.assertIn(("scale", identity, "runner", 0), self.calls)
            original_apply(*args, **kwargs)
            self.cloud.gcip = {
                "tenant_ids": ["pool"] if config["gcip_tenants"] else [],
                "tenant_bindings": {
                    "pool": config["gcip_tenants"]["company"]["tenant"]
                } if config["gcip_tenants"] else {},
            }

        def provision(config, output, kind):
            secrets[output["runtime_secret"]] = deepcopy(output["gcip"])
            return deepcopy(RUNTIME)

        with (
            patch.object(self.cloud, "apply", apply),
            patch.object(controller, "provision_secret", provision),
            patch.object(controller, "reconcile_environment") as iam,
            patch.dict(os.environ, {"AIDASH_GCIP_IDP_SECRETS": "{}"}),
        ):
            for change in ("enable", "remap", "rotate", "remove"):
                with self.subTest(change=change):
                    if change == "remap":
                        config["gcip_tenants"]["company"]["tenant"] = "new"
                    elif change == "rotate":
                        os.environ["AIDASH_GCIP_IDP_SECRETS"] = '{"company/oidc.sso":"rotated-private"}'
                    elif change == "remove":
                        config["gcip_tenants"] = {}
                    self.calls.clear()
                    secrets.clear()
                    controller.reconcile(config, self.store)
                    self.assertEqual(set(secrets), {"test", "pr-1", "develop"})
                    for identity in ("pr-1", "develop"):
                        self.assertIn(("helm", identity, "app"), self.calls)
                        self.assertIn(("admission", identity, "open"), self.calls)
                        self.assertEqual(self.kube.releases[("aidash-" + identity, "app")]["release"]["sourceSha"], SHA)
                    self.assertFalse(self.deployed("test"))
                    self.assertFalse(self.cloud.managed["test"]["running"])
                    self.assertEqual(self.cloud.managed["develop"]["release_sha"], SHA)
                    self.assertEqual(
                        self.store.state["environments"]["develop"]["status"],
                        "awaiting_build",
                    )
                    revision = controller.gcip_revision(config)
                    for entry in self.store.state["environments"].values():
                        self.assertEqual(entry["gcip_revision"], revision)
                        self.assertFalse(entry["gcip_pending"])
                    self.assertNotIn("rotated-private", json.dumps(self.store.state))
                    self.assertEqual(secrets["pr-1"], self.cloud.gcip)
                    self.assertTrue(iam.called)
                    self.calls.clear()
                    secrets.clear()
                    plans = len(self.cloud.plans)
                    controller.reconcile(config, self.store)
                    self.assertEqual(len(self.cloud.plans), plans)
                    self.assertFalse(secrets)
                    self.assertFalse(any(call[0] == "helm" for call in self.calls))

    def fail_reload(self, identity):
        reload = controller.kube.reload

        def failing(cluster, name, *args):
            self.calls.append(("reload", name))
            if name == identity:
                raise RuntimeError("fixture reload failure")
            return reload(cluster, name, *args)

        return patch.object(controller.kube, "reload", failing)

    def test_saml_helper_switches_only_with_the_deployed_release(self):
        self.request("develop", source_ref="develop/0.1.0")
        self.reconcile()
        # Applied by a controller whose edge did not proxy the sign-in helper.
        del self.cloud.managed["develop"]["auth_helper"]
        self.config["gcip_tenants"] = {"company": {"tenant": "acme"}}
        self.calls.clear()
        self.cloud.plans.clear()
        self.reconcile()
        # The refresh reloads only the running release, so its SAML ACS stays on Firebase.
        self.assertIn(("helm", "develop", "app"), self.calls)
        self.assertNotIn(("helm", "develop", "env"), self.calls)
        self.assertTrue(self.cloud.plans)
        self.assertFalse(any("auth_helper" in managed["develop"] for managed, _ in self.cloud.plans))
        self.calls.clear()
        self.request("develop", "update", sha="b" * 40, source_ref="develop/0.1.0")
        self.cloud.plans.clear()
        self.reconcile()
        self.assertEqual(self.store.state["environments"]["develop"]["status"], "ready")
        self.assertTrue(self.cloud.plans)
        for managed, _ in self.cloud.plans:
            self.assertEqual(
                managed["develop"].get("auth_helper") == "public_origin",
                managed["develop"]["release_sha"] == "b" * 40,
            )
        # The same deployment installs the edge that proxies the helper.
        self.assertIn(("helm", "develop", "env"), self.calls)

    def test_failed_gcip_refresh_stays_gated_and_retries_without_restarting_successes(self):
        self.request()
        self.reconcile()
        self.request("pr-1")
        self.reconcile()
        config = dict(CONFIG, gcip_tenants={"company": {"tenant": "new"}})
        self.calls.clear()
        with self.fail_reload("test"):
            with self.assertRaisesRegex(RuntimeError, "Reconciliation incomplete"):
                controller.reconcile(config, self.store)
        self.assertNotIn(("admission", "test", "open"), self.calls)
        failed = [call for call in self.calls if call[1] == "test"]
        self.assertEqual(failed[-1], ("scale", "test", "runner", 0))
        self.assertEqual(failed.count(("scale", "test", "runner", 0)), 2)
        self.assertIn(("admission", "pr-1", "open"), self.calls)
        self.assertTrue(self.store.state["environments"]["test"]["gcip_pending"])
        self.assertFalse(self.store.state["environments"]["pr-1"]["gcip_pending"])
        self.calls.clear()
        controller.reconcile(config, self.store)
        self.assertIn(("helm", "test", "app"), self.calls)
        self.assertNotIn(("helm", "pr-1", "app"), self.calls)
        self.assertFalse(self.store.state["environments"]["test"]["gcip_pending"])

    def test_unconfirmed_gcip_quiescence_aborts_before_shared_apply(self):
        self.request()
        self.reconcile()
        config = dict(CONFIG, gcip_tenants={"company": {"tenant": "new"}})
        plans = len(self.cloud.plans)
        with patch.object(controller.kube, "quiesce", return_value=False):
            with self.assertRaisesRegex(controller.Refused, "quiescence was not confirmed"):
                controller.reconcile(config, self.store)
        self.assertEqual(len(self.cloud.plans), plans)
        self.assertTrue(self.store.state["environments"]["test"]["gcip_pending"])

    def test_tenant_mfa_is_enforced_every_run_and_fences_only_after_a_failed_correction(self):
        self.request()
        self.reconcile()
        config = dict(CONFIG, gcip_tenants={"company": {"tenant": "acme"}})
        self.cloud.gcip = {
            "project_id": "aidash-fixture",
            "tenant_ids": ["pool"],
            "tenant_bindings": {"pool": "acme"},
            "mfa": {"pool": {"state": "disabled", "totp_adjacent_intervals": 5}},
        }

        def entry():
            return self.store.state["environments"]["test"]

        drift = {}
        failing = []

        def mfa(output):
            self.calls.append(("mfa", output["runtime_secret"]))
            # Corrections on earlier tenants surface before a later tenant fails.
            yield from drift.items()
            if failing:
                raise failing[0]

        with (
            patch.object(controller, "reconcile_mfa", mfa),
            patch.object(controller, "reconcile_environment"),
            patch.dict(os.environ, {"AIDASH_GCIP_IDP_SECRETS": "{}"}),
        ):
            self.calls.clear()
            controller.reconcile(config, self.store)
            # A new pool holds its declared MFA before the edge reopens admission.
            self.assertLess(self.calls.index(("mfa", "test")), self.calls.index(("admission", "test", "open")))

            # Declaring the requirement explicitly changes neither fence digest.
            config["gcip_tenants"]["company"]["mfa"] = {"state": "disabled"}
            self.calls.clear()
            plans = len(self.cloud.plans)
            controller.reconcile(config, self.store)
            # The steady-state idle check only reads the activity snapshot.
            self.assertEqual([call for call in self.calls if call[0] not in {"observe", "activity"}], [("mfa", "test")])
            self.assertEqual(len(self.cloud.plans), plans)
            self.assertNotIn("gcip_mfa_drift_at", entry())

            # Out-of-band drift is corrected, annotated and recorded without fencing.
            drift["pool"] = ["providerConfigs", "state"]
            self.calls.clear()
            with redirect_stdout(io.StringIO()) as stdout:
                controller.reconcile(config, self.store)
            self.assertIn(
                "::warning title=GCIP MFA drift corrected::test tenant=pool fields=providerConfigs,state",
                stdout.getvalue(),
            )
            self.assertEqual(entry()["gcip_mfa_drift_at"], 10000)
            self.assertEqual([call for call in self.calls if call[0] not in {"observe", "activity"}], [("mfa", "test")])

            # A later tenant's failure fences the host without losing an earlier
            # tenant's correction, then retries through the GCIP refresh.
            entry().pop("gcip_mfa_drift_at")
            drift["pool"] = ["state"]
            failing.append(RuntimeError("fixture MFA failure"))
            with (
                redirect_stdout(io.StringIO()) as stdout,
                self.assertRaisesRegex(RuntimeError, "Reconciliation incomplete"),
            ):
                controller.reconcile(config, self.store)
            self.assertIn("::warning title=GCIP MFA drift corrected::test tenant=pool fields=state", stdout.getvalue())
            self.assertEqual(entry()["gcip_mfa_drift_at"], 10000)
            self.assertTrue(entry()["gcip_pending"])
            drift.clear()
            failing.clear()
            self.calls.clear()
            controller.reconcile(config, self.store)
            # GCIP quiescence fences the Runner as well as admission and writers.
            self.assertLess(self.calls.index(("scale", "test", "runner", 0)), self.calls.index(("mfa", "test")))
            self.assertLess(self.calls.index(("mfa", "test")), self.calls.index(("admission", "test", "open")))
            self.assertFalse(entry()["gcip_pending"])

            # A check that exhausts the operation budget is fenced the same way.
            failing.append(controller.OperationDeadline("fixture deadline"))
            with self.assertRaises(controller.OperationDeadline):
                controller.reconcile(config, self.store)
            self.assertTrue(entry()["gcip_pending"])

    def test_mfa_only_change_applies_and_refreshes_the_runtime_without_fencing(self):
        self.request()
        self.reconcile()
        config = dict(CONFIG, gcip_tenants={"company": {"tenant": "acme"}})
        self.cloud.gcip = {"project_id": "aidash-fixture", "tenant_ids": ["pool"], "tenant_bindings": {"pool": "acme"}}
        original = self.cloud.apply

        def apply(managed, **kwargs):
            original(managed, **kwargs)
            # The module output follows the declaration only through an apply.
            declared = config["gcip_tenants"]["company"].get("mfa", {})
            self.cloud.gcip["mfa"] = {"pool": {"state": declared.get("state", "disabled"), "totp_adjacent_intervals": 5}}

        enforced, published = [], []

        def mfa(output):
            enforced.append(output["gcip"]["mfa"]["pool"]["state"])
            return iter(())

        def provision(config, output, kind):
            published.append(output["gcip"]["mfa"]["pool"]["state"])
            return deepcopy(RUNTIME)

        with (
            patch.object(self.cloud, "apply", apply),
            patch.object(controller, "reconcile_mfa", mfa),
            patch.object(controller, "provision_secret", provision),
            patch.object(controller, "reconcile_environment"),
            patch.dict(os.environ, {"AIDASH_GCIP_IDP_SECRETS": "{}"}),
        ):
            controller.reconcile(config, self.store)
            for state in ("mandatory", "enabled"):
                with self.subTest(state=state):
                    config["gcip_tenants"]["company"]["mfa"] = {"state": state}
                    self.calls.clear()
                    enforced.clear()
                    published.clear()
                    plans = len(self.cloud.plans)
                    controller.reconcile(config, self.store)
                    # Neither fence digest moves, yet the declaration is applied,
                    # enforced and published to the running host without quiescing it.
                    self.assertGreater(len(self.cloud.plans), plans)
                    self.assertNotIn(("scale", "test", "runner", 0), self.calls)
                    self.assertEqual(enforced[0], state)
                    self.assertEqual(published, [state])
                    self.assertIn(("helm", "test", "app"), self.calls)
                    self.assertLess(self.calls.index(("helm", "test", "app")), self.calls.index(("admission", "test", "open")))
                    entry = self.store.state["environments"]["test"]
                    self.assertEqual(entry["gcip_mfa_revision"], controller.gcip_mfa_revision(config))
                    self.assertFalse(entry["gcip_pending"])
                    # The refreshed declaration is steady state.
                    self.calls.clear()
                    published.clear()
                    plans = len(self.cloud.plans)
                    controller.reconcile(config, self.store)
                    self.assertEqual(len(self.cloud.plans), plans)
                    self.assertEqual(published, [])
                    self.assertFalse(any(call[0] == "helm" for call in self.calls))

    def test_output_only_gcip_id_drift_is_fenced_before_apply(self):
        self.exercise_gcip_output_drift([], {"environments": {
            "before": {"test": {"gcip": {"tenant_ids": ["old-pool"], "tenant_bindings": {"old-pool": "acme"}}}},
            "after": {"test": {"gcip": {"tenant_ids": ["new-pool"], "tenant_bindings": {"new-pool": "acme"}}}},
        }})

    def exercise_gcip_output_drift(self, resource_changes, output_changes):
        self.context.enter_context(patch.object(controller, "reconcile_environment"))
        config = dict(CONFIG, gcip_tenants={"company": {"tenant": "acme"}})
        self.cloud.gcip = {"tenant_ids": ["old-pool"], "tenant_bindings": {"old-pool": "acme"}}
        self.request()
        controller.reconcile(config, self.store)
        self.request("develop", source_ref="develop/0.1.0")
        controller.reconcile(config, self.store)
        self.request("develop", "stop")
        controller.reconcile(config, self.store)
        self.request("pr-1")
        self.calls.clear()
        original = self.cloud.apply
        secrets = {}
        self.cloud.resource_changes = resource_changes
        self.cloud.output_changes = output_changes

        def apply(*args, **kwargs):
            original(*args, **kwargs)
            self.assertIn(("scale", "test", "runner", 0), self.calls)
            self.cloud.gcip = {"tenant_ids": ["new-pool"], "tenant_bindings": {"new-pool": "acme"}}
            self.cloud.resource_changes = []
            self.cloud.output_changes = {}

        def provision(config, output, kind):
            secrets[output["runtime_secret"]] = deepcopy(output["gcip"])
            return deepcopy(RUNTIME)

        with patch.object(self.cloud, "apply", apply), patch.object(controller, "provision_secret", provision), patch.object(controller, "reconcile_environment") as iam:
            controller.reconcile(config, self.store)
        self.assertEqual(secrets["test"]["tenant_ids"], ["new-pool"])
        self.assertEqual(secrets["develop"]["tenant_ids"], ["new-pool"])
        self.assertIn(("helm", "test", "app"), self.calls)
        self.assertNotIn(("helm", "develop", "app"), self.calls)
        self.assertFalse(self.cloud.managed["develop"]["running"])
        self.assertTrue(iam.called)
        self.calls.clear()
        plans = len(self.cloud.plans)
        controller.reconcile(config, self.store)
        self.assertEqual(len(self.cloud.plans), plans)
        self.assertFalse(any(call[0] == "helm" or call[2:3] == ("runner",) for call in self.calls))

    def test_gcip_refresh_of_an_unpublished_environment_does_not_block_its_next_deployment(self):
        # A first start that failed after its writers started leaves the node
        # pool running while nothing is published.
        self.context.enter_context(patch.object(controller, "reconcile_environment"))
        self.request("develop", action="up", source_ref="develop/0.1.0")
        with patch.object(controller, "public_health", side_effect=controller.Refused("no public origin")):
            with self.assertRaisesRegex(RuntimeError, "Reconciliation incomplete"):
                self.reconcile()
        self.assertTrue(self.cloud.managed["develop"]["running"])
        self.assertFalse(self.cloud.managed["develop"]["published"])
        # A GCIP change quiesces it and refreshes its settings successfully.
        self.config["gcip_tenants"] = {"company": {"tenant": "acme"}}
        self.cloud.gcip = {"tenant_ids": ["new-pool"], "tenant_bindings": {"new-pool": "acme"}}
        self.request("develop", action="up", source_ref="develop/0.1.0", sha="d" * 40)
        self.calls.clear()
        self.reconcile()
        entry = self.store.state["environments"]["develop"]
        self.assertFalse(entry["gcip_pending"])
        self.assertFalse(entry["gcip_quiesced"])
        self.assertEqual(entry["status"], "ready")
        self.assertTrue(self.deployed("develop"))

    def test_gcip_refresh_failure_cannot_unseal_through_an_ordinary_stop(self):
        self.request()
        self.reconcile()
        self.request(action="stop")
        config = dict(CONFIG, gcip_tenants={"company": {"tenant": "new"}})
        with self.fail_reload("test"):
            self.calls.clear()
            with self.assertRaisesRegex(RuntimeError, "Reconciliation incomplete"):
                controller.reconcile(config, self.store)
            self.assertNotIn(("observe", "test"), self.calls)
            self.assertNotIn(("admission", "test", "open"), self.calls)
            self.assertTrue(self.cloud.managed["test"]["running"])
            self.assertTrue(self.store.state["environments"]["test"]["gcip_quiesced"])
            self.request(action="stop", force=True)
            self.calls.clear()
            with self.assertRaisesRegex(RuntimeError, "Reconciliation incomplete"):
                controller.reconcile(config, self.store)
            self.assertIn(("scale", "test", "postgres", 0), self.calls)
            self.assertNotIn(("admission", "test", "open"), self.calls)
            self.assertFalse(self.cloud.managed["test"]["running"])

    def test_stop_and_resume_keep_claims_and_resume_reauthorizes_the_pool(self):
        self.request()
        self.reconcile()
        tokens = self.kube.secret("aidash-test", "aidash-identity")
        self.request(action="stop")
        self.reconcile()
        self.assertFalse(self.cloud.managed["test"]["running"])
        self.assertIsNone(self.kube.get("service", "env-environment-edge", "aidash-test"))
        self.assertIsNotNone(self.kube.get("persistentvolumeclaim", "memory-recovery", "aidash-test"))
        self.assertTrue(self.kube.objects[("cronjob", "aidash-test", "env-environment-activity")]["spec"]["suspend"])
        self.calls.clear()
        self.request(action="resume")
        self.reconcile()
        self.assertEqual(self.store.state["environments"]["test"]["status"], "ready")
        self.assertIn(("suspend", "test", False), self.calls)
        self.assertEqual(self.cloud.managed["test"]["address"], "203.0.113.2")
        self.assertEqual(self.kube.secret("aidash-test", "aidash-identity"), tokens)
        self.request(action="resume", mode="normal")
        self.reconcile()
        self.assertFalse(self.cloud.managed["test"]["spot"])
        self.assertEqual(self.calls.count(("helm", "test", "app")), 2)

    def test_resume_never_combines_a_release_from_another_trusted_commit(self):
        self.request()
        self.reconcile()
        self.request(action="stop")
        self.reconcile()
        # The default branch advanced after the retained release was built.
        self.request(action="resume")["release"]["trusted_sha"] = "e" * 40
        self.calls.clear()
        self.reconcile()
        self.assertEqual(self.store.state["environments"]["test"]["status"], "awaiting_build")
        self.assertFalse(self.deployed("test"))
        self.assertFalse(self.cloud.managed["test"]["running"])
        # The rebuild from this trusted commit deploys.
        self.store.state["environments"]["test"]["release"]["trusted_sha"] = TRUSTED
        self.reconcile()
        self.assertEqual(self.store.state["environments"]["test"]["status"], "ready")
        self.assertTrue(self.deployed("test"))
        # A running Environment keeps its deployed images; it is neither
        # redeployed with stale images nor gated while nothing needs deploying.
        self.store.state["environments"]["test"]["release"]["trusted_sha"] = "e" * 40
        self.calls.clear()
        self.reconcile()
        self.assertEqual(self.store.state["environments"]["test"]["status"], "ready")
        self.assertFalse(self.deployed("test"))

    def test_fresh_seal_observation_must_be_idle_or_service_is_restored(self):
        self.request()
        self.reconcile()
        self.request(action="resume", sha="b" * 40)
        # "foreign": an idle snapshot that a concurrent minute CronJob run published
        # after the seal's own Job, from evidence gathered before the drain.
        # "open": an idle snapshot whose live edge gate reopened (a restarted edge
        # read the stale `open` desired state), so new writes may be admitted.
        for mode in ["busy", "stale", "failed", "error", "foreign", "open"]:
            with self.subTest(mode=mode):
                self.calls.clear()
                self.kube.script = [mode]
                self.reconcile()
                entry = self.store.state["environments"]["test"]
                self.assertEqual(entry["status"], "waiting_for_active_work")
                self.assertEqual(self.cloud.managed["test"]["release_sha"], SHA)
                self.assertEqual(self.calls[-3:], unseal("test"))
                self.assertFalse(self.stopped("test") or self.deployed("test"))
        self.calls.clear()
        self.reconcile()
        self.assertEqual(self.cloud.managed["test"]["release_sha"], "b" * 40)

    def test_preview_tls_rebinding_waits_for_the_previous_attachment(self):
        self.request("pr-1")
        self.reconcile()
        self.assertEqual(self.kube.releases[("aidash-pr-1", "env")]["edge"]["existingTlsClaim"], "preview-tls")
        volume = self.kube.get("persistentvolume", "aidash-preview-tls")
        self.assertEqual(volume["spec"]["claimRef"]["namespace"], "aidash-pr-1")
        self.assertEqual(volume["spec"]["csi"]["volumeHandle"], f"projects/{PROJECT}/zones/us-central1-a/disks/aidash-preview-tls")
        self.request("pr-1", "stop")
        self.reconcile()
        self.kube.attached["aidash-preview-tls"] = 1
        self.request("pr-2")
        plans = len(self.cloud.plans)
        self.calls.clear()
        self.reconcile()
        self.assertEqual(self.store.state["environments"]["pr-2"]["status"], "waiting_for_preview_tls")
        self.assertEqual(len(self.cloud.plans), plans)
        self.assertEqual(self.kube.get("persistentvolume", "aidash-preview-tls")["spec"]["claimRef"]["namespace"], "aidash-pr-1")
        self.calls.clear()
        self.reconcile()
        self.assertEqual(self.store.state["environments"]["pr-2"]["status"], "ready")
        released = self.calls.index(("delete", "pvc", "pr-1", "preview-tls"))
        self.assertLess(released, self.calls.index(("patch_pv", "aidash-preview-tls", "aidash-pr-2")))
        self.assertLess(released, self.calls.index(("helm", "pr-2", "env")))
        self.assertEqual(self.kube.get("persistentvolume", "aidash-preview-tls")["spec"]["claimRef"]["namespace"], "aidash-pr-2")

    def test_destroy_deletes_retained_disks_but_only_releases_the_preview_disk(self):
        self.request("pr-1")
        self.reconcile()
        owned = {disk for disk in self.kube.disks if disk.startswith("pvc-aidash-pr-1-")}
        self.assertEqual(len(owned), 4)
        self.closed.add("pr-1")
        self.calls.clear()
        apply = self.cloud.apply

        def recorded_apply(managed, **kwargs):
            self.calls.append(("apply", bool(kwargs.get("retiring"))))
            apply(managed, **kwargs)

        with patch.object(self.cloud, "apply", side_effect=recorded_apply):
            self.reconcile()
        self.assertEqual(self.store.state["environments"]["pr-1"]["status"], "destroyed")
        self.assertEqual({call[1] for call in self.calls if call[0] == "delete_disk"}, owned)
        self.assertEqual(self.kube.disks, {"aidash-preview-tls"})
        self.assertIsNotNone(self.kube.get("persistentvolume", "aidash-preview-tls"))
        self.assertNotIn("claimRef", self.kube.get("persistentvolume", "aidash-preview-tls")["spec"])
        self.assertEqual([volume for volume in self.kube.items("persistentvolumes") if volume["metadata"]["name"] != "aidash-preview-tls"], [])
        for namespace in ("aidash-pr-1", "aidash-pr-1-sandbox", "aidash-pr-1-trusted", "aidash-pr-1-installer"):
            self.assertLess(self.calls.index(("delete_namespace", namespace)), self.calls.index(("delete_disk", sorted(owned)[0])))
        self.assertLess(self.calls.index(("uninstall", "pr-1", "app")), self.calls.index(("delete_namespace", "aidash-pr-1")))
        self.assertLess(max(index for index, call in enumerate(self.calls) if call[0] == "delete_disk"), self.calls.index(("apply", True)))

    def test_destroy_refuses_an_unmanaged_retained_volume_before_deleting_anything(self):
        self.request("pr-1")
        self.reconcile()
        self.kube.put({"kind": "PersistentVolume", "metadata": {"name": "foreign"}, "spec": {
            "claimRef": {"namespace": "aidash-pr-1", "name": "data"}, "persistentVolumeReclaimPolicy": "Retain",
            "csi": {"volumeHandle": "projects/other-project/zones/us-central1-a/disks/data"},
        }})
        disks = set(self.kube.disks)
        self.closed.add("pr-1")
        self.calls.clear()
        with self.assertRaises(RuntimeError):
            self.reconcile()
        self.assertNotEqual(self.store.state["environments"]["pr-1"]["status"], "destroyed")
        self.assertFalse(any(call[0] in {"uninstall", "delete_namespace", "delete_disk"} for call in self.calls))
        self.assertEqual(self.kube.disks, disks)

    def test_pending_build_reloads_changed_broker_settings_for_the_existing_release(self):
        self.config["develop_branch"] = "develop/0.1.0"
        initial = {"develop": {"enabled": True, "image": "initial", "signing_version": "1"}}
        self.config["credential_brokers"] = deepcopy(initial)

        def provider(identity):
            broker = self.cloud.brokers.get(identity, {})
            return descriptor(identity, broker.get("enabled"), broker.get("signing_version", "1"))

        with self.managed_outputs(provider):
            self.request("develop", source_ref="develop/0.1.0")
            self.reconcile()
            self.request("develop", action="update", sha="b" * 40, source_ref="develop/0.1.0")["release"] = None
            for desired in [{"develop": {"enabled": False, "image": "initial"}}, {}, {"develop": {"enabled": True, "image": "initial", "signing_version": "2"}}]:
                with self.subTest(desired=desired):
                    self.config["credential_brokers"] = deepcopy(initial)
                    self.reconcile()
                    self.config["credential_brokers"] = desired
                    self.calls.clear()
                    self.reconcile()
                    self.assertEqual([call for call in self.calls if call[0] in {"observe", "helm", "admission", "migrate"}], [
                        ("admission", "develop", "close"), ("observe", "develop"), ("helm", "develop", "app"), ("admission", "develop", "open"),
                    ])
                    entry = self.store.state["environments"]["develop"]
                    self.assertEqual(entry["status"], "awaiting_build")
                    self.assertEqual(entry["provider_credentials"], self.cloud.outputs()["develop"]["provider_credentials"])
                    self.assertEqual(self.kube.releases[("aidash-develop", "app")]["providerCredentials"]["settings"], entry["provider_credentials"])
                    self.assertEqual(self.kube.releases[("aidash-develop", "app")]["release"]["sourceSha"], SHA)
                    self.assertEqual(self.cloud.managed["develop"]["release_sha"], SHA)
                    self.assertTrue(self.cloud.managed["develop"]["published"])
                    self.assertFalse(self.stopped("develop"))
                    self.calls.clear()
                    self.cloud.plans.clear()
                    self.reconcile()
                    self.assertFalse(self.deployed("develop") or self.stopped("develop"))
                    self.assertEqual(self.cloud.plans, [])

    def test_pending_build_recovers_a_broker_apply_completed_by_an_interrupted_controller(self):
        self.config["develop_branch"] = "develop/0.1.0"
        self.config["credential_brokers"] = {"develop": {"enabled": True, "image": "initial"}}

        def provider(identity):
            return descriptor(identity, self.cloud.brokers.get(identity, {}).get("enabled"))

        with self.managed_outputs(provider):
            self.request("develop", source_ref="develop/0.1.0")
            self.reconcile()
            self.request("develop", action="update", sha="b" * 40, source_ref="develop/0.1.0")["release"] = None
            self.config["credential_brokers"] = {}
            # The prior controller applied broker intent, then exited before
            # reloading the old release. Terraform already matches desired intent.
            self.cloud.apply(self.cloud.managed)
            self.calls.clear()
            self.cloud.plans.clear()
            self.reconcile()
            self.assertEqual([call for call in self.calls if call[0] in {"observe", "helm", "admission"}], [
                ("admission", "develop", "close"), ("observe", "develop"), ("helm", "develop", "app"), ("admission", "develop", "open"),
            ])
            entry = self.store.state["environments"]["develop"]
            self.assertEqual(entry["status"], "awaiting_build")
            self.assertIsNone(entry["provider_credentials"]["broker"])
            self.assertEqual(self.cloud.managed["develop"]["release_sha"], SHA)
            self.assertEqual(self.cloud.plans, [])
            self.assertFalse(self.stopped("develop"))

    def test_pending_build_broker_settings_reload_failure_keeps_admission_gated(self):
        self.config["develop_branch"] = "develop/0.1.0"
        self.config["credential_brokers"] = {"develop": {"enabled": True, "image": "initial"}}
        self.request("develop", source_ref="develop/0.1.0")
        self.reconcile()
        self.request("develop", action="update", sha="b" * 40, source_ref="develop/0.1.0")["release"] = None
        self.config["credential_brokers"] = {}
        self.calls.clear()
        with self.managed_outputs(lambda identity: descriptor(identity, False)), self.fail_reload("develop"), self.assertRaisesRegex(RuntimeError, "Reconciliation incomplete"):
            self.reconcile()
        self.assertEqual(self.calls[-1:], [("admission", "develop", "close")])
        self.assertNotIn(("admission", "develop", "open"), self.calls)
        self.assertFalse(self.cloud.managed["develop"]["published"])
        entry = self.store.state["environments"]["develop"]
        self.assertEqual(entry["failed_deployment_generation"], entry["generation"])
        self.assertFalse(self.stopped("develop"))

    def test_broker_change_does_not_unseal_a_deliberately_failed_release(self):
        self.config["credential_brokers"] = {"test": {"enabled": True, "image": "initial"}}
        self.request()
        self.reconcile()
        self.request(action="resume", force=True)
        with patch.object(controller.kube, "deploy", side_effect=RuntimeError("chart unavailable")), self.assertRaises(RuntimeError):
            self.reconcile()
        self.assertFalse(self.cloud.managed["test"]["published"])
        self.config["credential_brokers"]["test"]["image"] = "rotated"
        self.calls.clear()
        self.reconcile()
        self.assertNotIn(("admission", "test", "open"), self.calls)
        self.assertFalse(self.cloud.managed["test"]["published"])
        self.assertFalse(self.deployed("test") or self.stopped("test"))

    def test_pending_build_keeps_observing_old_release_and_stops_when_idle(self):
        self.request("pr-1")
        self.reconcile()
        entry = self.request("pr-1", "update", sha="b" * 40)
        entry["release"] = None
        self.calls.clear()
        self.busy = True
        self.idle = True
        self.reconcile()
        self.assertTrue(self.cloud.managed["pr-1"]["running"])
        self.assertEqual(
            self.store.state["environments"]["pr-1"]["status"], "awaiting_build"
        )
        self.assertEqual(self.calls, [("activity", "pr-1")])
        self.busy = False
        self.reconcile()
        self.assertFalse(self.cloud.managed["pr-1"]["running"])
        self.assertEqual(self.cloud.managed["pr-1"]["release_sha"], SHA)
        self.assertFalse(self.cloud.managed["pr-1"]["published"])
        self.assertEqual(self.store.state["environments"]["pr-1"]["desired"], "stopped")
        self.assertFalse(self.deployed("pr-1"))
        self.calls.clear()
        self.reconcile()
        self.assertFalse(self.cloud.managed["pr-1"]["running"])
        self.assertEqual(self.calls, [])

    def test_deploy_passes_the_validated_demo_people_without_logging_them(self):
        self.request()
        people = {"people": [{"email": "alex@example.test", "subject": "alex"}]}
        output = io.StringIO()
        with patch.dict(os.environ, {"AIDASH_DEMO_DATA": json.dumps(people, indent=2)}), \
                patch.object(controller.kube, "deploy", wraps=controller.kube.deploy) as deploy, \
                redirect_stdout(output):
            self.reconcile()
        (call,) = deploy.call_args_list
        self.assertEqual(json.loads(call.kwargs["demo_people"]), people)
        self.assertFalse(call.kwargs["fork"])
        self.assertNotIn("alex@example.test", output.getvalue())

    def test_demo_people_must_be_a_json_object_and_are_never_echoed(self):
        for raw in ('["alex@example.test"]', "not json alex@example.test", '"alex@example.test"'):
            with self.subTest(raw=raw), patch.dict(os.environ, {"AIDASH_DEMO_DATA": raw}):
                with self.assertRaises(controller.Refused) as raised:
                    controller.demo_people()
                self.assertNotIn("alex", str(raised.exception))

    def fail_deployment(self, identity="test", **extra):
        self.request(identity, **extra)
        with patch.object(controller.kube, "migrate", side_effect=RuntimeError("fixture migration failure")), \
                self.assertRaises(RuntimeError):
            self.reconcile()
        self.calls.clear()

    def test_failed_deployment_stops_after_the_idle_hour_and_can_resume(self):
        self.fail_deployment()
        with patch.object(controller.time, "time", return_value=10000 + 3599):
            self.reconcile()
        self.assertTrue(self.cloud.managed["test"]["running"])
        self.assertEqual(self.store.state["environments"]["test"]["status"], "failed")
        with patch.object(controller.time, "time", return_value=10000 + 3600):
            self.reconcile()
        entry = self.store.state["environments"]["test"]
        self.assertFalse(self.cloud.managed["test"]["running"])
        self.assertEqual((entry["desired"], entry["status"], entry["diagnostic"]), ("stopped", "stopped", "RuntimeError"))
        self.assertTrue(self.stopped("test"))
        self.assertFalse(self.deployed("test"))
        self.assertFalse(any(call[0] == "delete_namespace" for call in self.calls))
        self.assertFalse(any(retiring for _, retiring in self.cloud.plans))
        self.request(action="resume")
        self.reconcile()
        self.assertEqual(self.store.state["environments"]["test"]["status"], "ready")

    def test_broker_change_does_not_reopen_busy_failed_host(self):
        self.config["credential_brokers"] = {"test": {"enabled": True, "image": "initial"}}
        self.fail_deployment()
        self.config["credential_brokers"]["test"]["image"] = "rotated"
        self.busy = True
        with patch.object(controller.time, "time", return_value=13600):
            self.reconcile()
        self.assertFalse(self.cloud.managed["test"]["running"])
        self.assertNotIn(("admission", "test", "open"), self.calls)

    def test_broker_change_does_not_reopen_interrupted_forced_stop(self):
        self.config["credential_brokers"] = {"test": {"enabled": True, "image": "initial"}}
        self.fail_deployment()
        with patch.object(controller.time, "time", return_value=13600), \
                patch.object(controller.kube, "stop", side_effect=RuntimeError("interrupted")), \
                self.assertRaises(RuntimeError):
            self.reconcile()
        self.calls.clear()
        self.busy = True
        self.config["credential_brokers"]["test"]["image"] = "rotated"
        with patch.object(controller.time, "time", return_value=13601):
            self.reconcile()
        self.assertFalse(self.cloud.managed["test"]["running"])
        self.assertNotIn(("admission", "test", "open"), self.calls)

    def test_failed_generation_still_serving_its_old_release_is_not_stopped(self):
        self.request()
        self.reconcile()
        entry = self.store.state["environments"]["test"]
        entry["failed_deployment_generation"] = entry["generation"]
        entry["status"] = "failed"
        self.calls.clear()
        with patch.object(controller.time, "time", return_value=10000 + 3600):
            self.reconcile()
        self.assertTrue(self.cloud.managed["test"]["running"])
        self.assertTrue(self.cloud.managed["test"]["published"])
        self.assertFalse(self.stopped("test"))

    def test_new_request_replaces_a_due_failed_deployment_stop(self):
        self.fail_deployment()
        self.request(action="resume")
        self.kube.now = 10000 + 3600
        with patch.object(controller.time, "time", return_value=10000 + 3600):
            self.reconcile()
        self.assertEqual(self.store.state["environments"]["test"]["status"], "ready")
        self.assertTrue(self.cloud.managed["test"]["running"])

    def test_update_does_not_weaken_an_interrupted_failed_deployment_stop(self):
        self.config["develop_branch"] = "develop/0.1.0"
        self.fail_deployment("develop", source_ref="develop/0.1.0")
        # The failed release's Runner never reports idle.
        self.busy = True
        with patch.object(controller.time, "time", return_value=10000 + 3600), \
                patch.object(self.cloud, "apply", side_effect=RuntimeError("fixture apply failure")), \
                self.assertRaises(RuntimeError):
            self.reconcile()
        entry = self.store.state["environments"]["develop"]
        self.assertEqual((entry["desired"], entry["force"]), ("stopped", True))
        # Release CI succeeds on a newer head before the stop is retried. An
        # update records the source but never wakes the Environment.
        entry = self.request("develop", action="update", sha="b" * 40, source_ref="develop/0.1.0")
        self.assertEqual((entry["desired"], entry["force"]), ("stopped", True))
        self.calls.clear()
        with patch.object(controller.time, "time", return_value=10000 + 3600):
            self.reconcile()
        entry = self.store.state["environments"]["develop"]
        self.assertEqual((entry["desired"], entry["status"]), ("stopped", "stopped"))
        self.assertFalse(self.cloud.managed["develop"]["running"])
        self.assertNotIn(("admission", "develop", "open"), self.calls)
        self.assertEqual(self.kube.replicas("aidash-develop", "deployment", "app-aidash-server"), 0)
        self.assertEqual(self.kube.replicas("aidash-develop", "deployment", "app-aidash-worker"), 0)

    def test_failed_deployment_stop_counts_from_the_deployment_failure(self):
        self.request()
        # The generation first fails before it deploys anything.
        with patch.object(controller, "ci_success", side_effect=Refused("CI is not green")), \
                self.assertRaises(RuntimeError):
            self.reconcile()
        entry = self.store.state["environments"]["test"]
        self.assertEqual((entry["status"], entry["outcome_at"]), ("failed", 10000))
        self.assertNotIn("failed_deployment_generation", entry)
        # Two hours later its deployment fails, keeping the earlier outcome receipt.
        with patch.object(controller.time, "time", return_value=10000 + 7200), \
                patch.object(controller.kube, "migrate", side_effect=RuntimeError("fixture migration failure")), \
                self.assertRaises(RuntimeError):
            self.reconcile()
        entry = self.store.state["environments"]["test"]
        self.assertEqual(entry["failed_deployment_generation"], entry["generation"])
        with patch.object(controller.time, "time", return_value=10000 + 7200 + 3599):
            self.reconcile()
        self.assertTrue(self.cloud.managed["test"]["running"])
        with patch.object(controller.time, "time", return_value=10000 + 7200 + 3600):
            self.reconcile()
        self.assertFalse(self.cloud.managed["test"]["running"])
        self.assertEqual(self.store.state["environments"]["test"]["status"], "stopped")

    def test_stop_waits_for_work_and_destroy_only_retires_its_owned_environment(self):
        self.request()
        self.reconcile()
        self.request("pr-1")
        self.reconcile()
        self.request(action="stop")
        self.busy = True
        self.reconcile()
        self.assertTrue(self.cloud.managed["test"]["running"])
        self.assertEqual(self.store.state["environments"]["test"]["status"], "draining")
        self.request(action="destroy")
        self.reconcile()
        self.assertNotIn("test", self.cloud.managed)
        self.assertIn("pr-1", self.cloud.managed)
        self.assertNotIn(("delete_namespace", "aidash-pr-1"), self.calls)
        self.assertEqual(
            [retiring for _, retiring in self.cloud.plans if retiring], [{"test"}]
        )

    def test_deadline_fences_an_incomplete_deployment_and_releases_the_lock(self):
        self.request()
        with patch.object(
            controller.kube,
            "deploy",
            side_effect=controller.OperationDeadline("fixture deadline"),
        ):
            with self.assertRaises(controller.OperationDeadline):
                self.reconcile()
        self.assertFalse(self.store.locked)
        entry = self.store.state["environments"]["test"]
        self.assertEqual(entry["failed_deployment_generation"], entry["generation"])
        self.assertFalse(self.cloud.managed["test"]["published"])
        self.calls.clear()
        self.reconcile()
        self.assertFalse(self.deployed("test"))

    def test_closed_pr_cleans_up_even_when_another_environment_is_unhealthy(self):
        self.request()
        self.reconcile()
        self.request("pr-1")
        self.reconcile()
        self.closed.add("pr-1")
        with patch.object(
            controller.kube, "activity", side_effect=RuntimeError("fixture unavailable")
        ):
            with self.assertRaises(RuntimeError):
                self.reconcile()
        self.assertNotIn("pr-1", self.cloud.managed)
        self.assertEqual(
            self.store.state["environments"]["pr-1"]["status"], "destroyed"
        )

    def test_new_request_wins_over_idle_decision(self):
        self.request()
        self.reconcile()
        self.idle = True
        self.kube.on_observe = lambda namespace: self.request(action="resume")
        with self.assertRaises(RuntimeError):
            self.reconcile()
        self.assertFalse(self.stopped("test"))
        self.assertTrue(self.cloud.managed["test"]["running"])
        self.assertEqual(self.store.state["environments"]["test"]["desired"], "running")
        self.kube.on_observe = None
        self.idle = False
        self.calls.clear()
        self.reconcile()
        self.assertEqual(self.calls[-3:], unseal("test"))
        self.assertEqual(self.store.state["environments"]["test"]["status"], "ready")

    def test_stop_cannot_be_accepted_during_a_create_apply(self):
        self.request()
        original = self.cloud.apply
        attempts = []
        with TemporaryDirectory() as directory:
            event = Path(directory) / "event.json"
            event.write_text(
                json.dumps({"inputs": {"environment": "test", "action": "stop"}})
            )
            with (
                patch.dict(
                    os.environ,
                    {
                        "GITHUB_EVENT_PATH": str(event),
                        "GITHUB_EVENT_NAME": "workflow_dispatch",
                        "GITHUB_ACTOR": "fixture",
                        "GITHUB_RUN_ID": "2",
                        "RUNNER_TEMP": directory,
                    },
                ),
                patch.object(controller, "permission", return_value=None),
            ):

                def racing_apply(*args, **kwargs):
                    before = deepcopy(self.store.state)
                    with self.assertRaisesRegex(RuntimeError, "lifecycle lock is busy"):
                        controller.prepare(CONFIG, self.store)
                    self.assertEqual(self.store.state, before)
                    attempts.append(True)
                    original(*args, **kwargs)

                with patch.object(self.cloud, "apply", racing_apply):
                    self.reconcile()
                self.assertTrue(attempts)
                controller.prepare(CONFIG, self.store)
                self.assertEqual(
                    self.store.state["environments"]["test"]["desired"], "stopped"
                )
                self.cloud.plans.clear()
                self.calls.clear()
                self.reconcile()
                self.assertFalse(self.cloud.managed["test"]["running"])
                self.assertFalse(any(call[0] == "helm" for call in self.calls))

    def test_retry_rebuilds_pending_intent_without_overwriting_a_newer_request(self):
        with TemporaryDirectory() as directory:
            event = Path(directory) / "event.json"
            event.write_text(
                json.dumps(
                    {
                        "inputs": {
                            "environment": "test",
                            "action": "create",
                            "source_ref": "main",
                        }
                    }
                )
            )
            with (
                patch.dict(
                    os.environ,
                    {
                        "GITHUB_EVENT_PATH": str(event),
                        "GITHUB_EVENT_NAME": "workflow_dispatch",
                        "GITHUB_ACTOR": "fixture",
                        "GITHUB_RUN_ID": "2",
                        "GITHUB_OUTPUT": str(Path(directory) / "outputs"),
                        "RUNNER_TEMP": directory,
                    },
                ),
                patch.object(controller, "permission"),
                patch.object(
                    controller,
                    "source",
                    return_value={
                        "sha": SHA,
                        "source_ref": "main",
                        "source_repo": CONFIG["repository"],
                    },
                ) as source,
            ):
                destination = Path(directory) / "aidash-request.json"
                controller.prepare(CONFIG, self.store)
                accepted = deepcopy(self.store.state)
                original = json.loads(destination.read_text())
                self.assertTrue(original["build"])
                # The source branch can move between workflow attempts; retry
                # the accepted SHA/generation, without accepting a new intent.
                source.return_value = dict(source.return_value, sha="b" * 40)
                controller.prepare(CONFIG, self.store)
                self.assertEqual(json.loads(destination.read_text()), original)
                self.assertEqual(self.store.state, accepted)
                self.store.state = transition(
                    self.store.state,
                    {"environment": "test", "action": "stop", "sequence": 3},
                    "unused",
                    1,
                )[0]
                stopped = deepcopy(self.store.state)
                controller.prepare(CONFIG, self.store)
                self.assertFalse(json.loads(destination.read_text())["build"])
                self.assertEqual(self.store.state, stopped)


PLAN = f"projects/{PROJECT}/locations/us-central1/backupPlans/aidash-production-pre-update"
EXPECTED_CLUSTER = f"projects/{PROJECT}/locations/us-central1-a/clusters/aidash"
UPDATE = "b" * 40


class BackupApi:
    """Stands in for the Backup for GKE REST API; requests also land in the shared event list."""

    def __init__(self, events, plans):
        self.events = events
        self.plans = plans
        self.backups = {}
        self.requests = []
        self.states = ["IN_PROGRESS", "SUCCEEDED"]

    @staticmethod
    def fresh(state):
        return {
            "state": state, "containsVolumeData": True, "containsSecrets": True,
            "resourceCount": 12, "volumeCount": 4,
            "selectedApplications": {"namespacedNames": [{"namespace": "aidash-production", "name": "aidash"}]},
            "clusterMetadata": {"cluster": EXPECTED_CLUSTER},
        }

    def seed(self, generation, sha, state="SUCCEEDED"):
        name = f"{PLAN}/backups/{backup.backup_id(generation, sha)}"
        self.backups[name] = self.fresh(state)
        return name

    def __call__(self, method, resource, body=None):
        self.requests.append((method, resource))
        if method == "POST":
            plan, identifier = resource.split("/backups?backupId=")
            name = f"{plan}/backups/{identifier}"
            self.events.append(("backup_create", name, len(self.plans())))
            if name in self.backups:
                raise urllib.error.HTTPError(resource, 409, "ALREADY_EXISTS", {}, None)
            self.backups[name] = self.fresh("CREATING")
            return {"name": "operations/1"}
        self.events.append(("backup_get", resource))
        if resource not in self.backups:
            raise urllib.error.HTTPError(resource, 404, "NOT_FOUND", {}, None)
        current = self.backups[resource]
        if current["state"] in {"CREATING", "IN_PROGRESS"}:
            current["state"] = self.states.pop(0) if len(self.states) > 1 else self.states[0]
        return dict(current)


class PreUpdateBackupTests(ReconcileFixture, unittest.TestCase):
    def setUp(self):
        super().setUp()
        self.config.update(deployment_tier="production", pre_update_backup_plan=PLAN)
        self.api = BackupApi(self.calls, lambda: self.cloud.plans)
        self.context.enter_context(patch.object(backup, "call", self.api))
        self.context.enter_context(patch.object(controller, "verify_source", lambda *args: None))

    def production_request(self, sha=SHA):
        self.sequence += 1
        request = dict(
            environment="production", action="up", sequence=self.sequence, sha=sha, source_ref="main",
            source_repo=CONFIG["repository"], main_sha=sha,
        )
        self.store.state = transition(self.store.state, request, "c" * 12, 0, production=True)[0]
        entry = self.store.state["environments"]["production"]
        entry["release"] = {"source_sha": sha, "trusted_sha": TRUSTED, "images": deepcopy(IMAGES)}
        return entry

    def entry(self):
        return self.store.state["environments"]["production"]

    def running_production(self):
        self.production_request()
        self.reconcile()
        self.assertEqual(self.entry()["status"], "ready")
        self.calls.clear()
        self.api.requests.clear()

    def writers(self):
        return self.kube.replicas("aidash-production", "statefulset", "app-aidash-server")

    def event(self, name):
        return next(index for index, call in enumerate(self.calls) if call[0] == name)

    def retry_request(self, retry):
        authorized = {
            "sha": UPDATE, "main_sha": UPDATE, "source_ref": "main", "source_repo": CONFIG["repository"], "fork": False,
            "approved_sha": "", "release_pr": 1,
            "release": {"source_sha": UPDATE, "trusted_sha": TRUSTED, "images": deepcopy(IMAGES)},
        }
        environment = {"GITHUB_RUN_ID": str(self.sequence + 10), "GITHUB_REF": "refs/heads/main"}
        event = {"inputs": {"main_sha": UPDATE, "retry_failed": "true" if retry else "false"}}
        with patch.dict(os.environ, environment), patch.object(controller.delivery, "authorize_production", return_value=authorized):
            return controller.requests(self.config, event, "workflow_dispatch", self.store.state)

    def test_first_deployment_protects_the_application_and_skips_the_backup(self):
        self.production_request()
        self.reconcile()
        self.assertEqual(self.api.requests, [])
        self.assertIn("protectedapplication", [key[0] for key in self.kube.objects])
        self.assertEqual(
            self.kube.get("persistentvolumeclaim", "memory-recovery", "aidash-production")["metadata"]["labels"],
            {"aidash.run/backup": "exclude"},
        )
        self.assertNotIn("pre_update_backup", self.entry())

    def test_failed_production_deployment_is_never_stopped_for_being_unpublished(self):
        self.production_request()
        with patch.object(controller.kube, "migrate", side_effect=RuntimeError("fixture migration failure")), \
                self.assertRaises(RuntimeError):
            self.reconcile()
        entry = self.entry()
        self.assertEqual((entry["status"], entry["failed_deployment_generation"]), ("failed", entry["generation"]))
        self.assertFalse(self.cloud.managed["production"]["published"])
        self.calls.clear()
        # Long past the hour a nonproduction Environment gets to be inspected.
        with patch.object(controller.time, "time", return_value=10000 + 24 * 3600):
            self.reconcile()
        self.assertTrue(self.cloud.managed["production"]["running"])
        self.assertEqual(self.entry()["status"], "failed")
        self.assertEqual(self.entry()["desired"], "running")
        self.assertFalse(self.stopped("production"))

    def shared_change(self):
        # Both a broker rotation and a GCIP change reach the shared apply; its
        # refresh reloads the running release and reopens admission.
        self.config["credential_brokers"] = {"production": {"enabled": True}}
        self.config["gcip_tenants"] = {"company": {"tenant": "acme"}}
        self.cloud.gcip = {"tenant_ids": ["pool"], "tenant_bindings": {"pool": "acme"}}
        return patch.object(controller, "reconcile_environment", lambda *args: None)

    def test_application_readiness_timeout_preserves_the_deployment_budget_and_applies_nothing(self):
        self.running_production()
        self.production_request(UPDATE)
        baseline = len(self.cloud.plans)
        get = self.kube.get
        elapsed = [0]

        def observe(kind, name, namespace=None):
            application = get(kind, name, namespace)
            if kind == "protectedapplication":
                application.pop("status", None)
            return application

        def sleep(seconds):
            elapsed[0] += seconds

        with patch.object(self.kube, "get", observe), \
                patch.object(controller.kube.time, "monotonic", lambda: elapsed[0]), \
                patch.object(controller.kube.time, "sleep", sleep), \
                operation_budget(backup.DEPLOY_RESERVE + 7):
            with self.assertRaises(RuntimeError):
                self.reconcile()
        self.assertEqual(elapsed[0], 7)
        self.assertEqual(self.api.requests, [])
        self.assertEqual(len(self.cloud.plans), baseline)
        self.assertNotIn("helm", [call[0] for call in self.calls])
        self.assertEqual(self.entry()["status"], "failed")
        self.assertNotIn("pre_update_backup", self.entry())
        self.assertEqual(self.writers(), 1)
        with self.assertRaisesRegex(controller.Refused, "retry_failed"):
            self.retry_request(retry=False)

    def test_a_shared_apply_takes_the_backup_before_terraform_and_keeps_writers_sealed(self):
        self.running_production()
        baseline = len(self.cloud.plans)
        self.production_request(UPDATE)
        writers_at_backup = []
        take = backup.take

        def observe_writers(*args):
            writers_at_backup.append(self.writers())
            return take(*args)

        with self.shared_change(), patch.object(backup, "take", observe_writers):
            self.reconcile()
        entry = self.entry()
        name = f"{PLAN}/backups/pre-update-g2-{'b' * 12}"
        self.assertEqual(entry["pre_update_backup"], name)
        created = self.calls[self.event("backup_create")]
        self.assertEqual(created, ("backup_create", name, baseline))
        self.assertEqual(writers_at_backup, [0])
        # The shared refresh skips production, so the pre-Terraform backup is
        # still the sealed state when the deployment starts.
        after = self.event("backup_create") + 1
        helms = [index for index, call in enumerate(self.calls[after:], start=after) if call == ("helm", "production", "app")]
        self.assertEqual(len(helms), 1)
        before_deploy = self.calls[after:helms[0]]
        self.assertNotIn(("admission", "production", "open"), before_deploy)
        self.assertNotIn(("scale", "production", "server", 1), before_deploy)
        actions = [call for call in self.calls[:helms[0]] if call[0] == "admission" and call[1] == "production"]
        self.assertEqual(actions[-1], ("admission", "production", "close"))
        self.assertTrue(entry["writers_started"])
        self.assertFalse(backup.restorable(entry))
        self.assertEqual(self.entry()["status"], "ready")
        self.assertEqual(self.writers(), 1)

    def test_a_resumed_update_keeps_its_seal_through_a_shared_apply(self):
        self.running_production()
        self.production_request(UPDATE)
        # A previous run recorded the backup and stopped before deploying.
        self.entry()["pre_update_backup"] = "recorded"
        with self.shared_change():
            self.reconcile()
        self.assertEqual(self.entry()["pre_update_backup"], "recorded")
        self.assertNotIn("backup_create", [call[0] for call in self.calls])
        helms = [index for index, call in enumerate(self.calls) if call == ("helm", "production", "app")]
        self.assertEqual(len(helms), 1)
        self.assertNotIn(("admission", "production", "open"), self.calls[:helms[0]])
        actions = [call for call in self.calls[:helms[0]] if call[0] == "admission" and call[1] == "production"]
        self.assertEqual(actions[-1], ("admission", "production", "close"))
        self.assertEqual(self.entry()["status"], "ready")

    def test_a_provider_credential_change_does_not_reload_before_a_pending_update(self):
        self.running_production()
        self.production_request(UPDATE)
        self.config["credential_brokers"] = {"production": {"enabled": True}}
        expected = descriptor("production")
        with self.managed_outputs(
            lambda identity: expected if self.cloud.brokers.get(identity, {}).get("enabled") else None
        ):
            self.reconcile()
        entry = self.entry()
        self.assertEqual(entry["provider_credentials"], expected)
        helms = [index for index, call in enumerate(self.calls) if call == ("helm", "production", "app")]
        self.assertEqual(len(helms), 1)
        self.assertNotIn(("admission", "production", "open"), self.calls[:helms[0]])
        self.assertEqual(self.writers(), 1)
        self.assertEqual(entry["status"], "ready")

    def test_a_recorded_backup_is_not_reused_after_writers_started(self):
        self.running_production()
        self.production_request(UPDATE)
        self.entry()["pre_update_backup"] = "recorded"
        self.entry()["writers_started"] = True
        with self.shared_change():
            with self.assertRaises(controller.Refused):
                self.reconcile()
        entry = self.entry()
        self.assertEqual(entry["failed_deployment_generation"], entry["generation"])
        self.assertFalse(backup.restorable(entry))

    def test_an_unexpected_excluded_retained_volume_refuses_the_update(self):
        self.running_production()
        baseline = len(self.cloud.plans)
        self.kube.patch(
            "persistentvolumeclaim", "capability-objects",
            {"metadata": {"labels": {"aidash.run/backup": "exclude"}}}, "aidash-production",
        )
        self.production_request(UPDATE)
        with self.assertRaises(RuntimeError):
            self.reconcile()
        entry = self.entry()
        self.assertEqual(entry["status"], "failed")
        self.assertNotIn("pre_update_backup", entry)
        self.assertEqual(self.api.requests, [])
        self.assertEqual(len(self.cloud.plans), baseline)

    def test_a_failed_broker_only_apply_after_the_backup_records_the_started_writers(self):
        self.running_production()
        self.production_request(UPDATE)
        self.config["credential_brokers"] = {"production": {"enabled": True}}
        with patch.object(self.cloud, "apply", side_effect=RuntimeError("apply unavailable")):
            with self.assertRaisesRegex(RuntimeError, "apply unavailable"):
                self.reconcile()
        entry = self.entry()
        self.assertTrue(entry.get("pre_update_backup"))
        self.assertTrue(entry.get("writers_started"))
        self.assertFalse(backup.restorable(entry))
        self.assertEqual(self.writers(), 1)
        self.assertEqual(entry["failed_deployment_generation"], entry["generation"])
        self.assertFalse(entry["start_pending"])
        with self.assertRaisesRegex(controller.Refused, "retry_failed"):
            self.retry_request(retry=False)
        self.assertIsNone(controller.pending_production_update(
            self.config, self.store, self.cloud, self.cloud.managed
        ))

    def test_a_failed_shared_gcip_apply_keeps_the_old_release_and_runner_stopped(self):
        self.running_production()
        self.production_request(UPDATE)
        with self.shared_change(), patch.object(
            self.cloud, "apply", side_effect=RuntimeError("partially applied GCIP change")
        ):
            with self.assertRaisesRegex(RuntimeError, "partially applied GCIP change"):
                self.reconcile()
        entry = self.entry()
        self.assertTrue(entry["gcip_pending"])
        self.assertTrue(entry["gcip_quiesced"])
        self.assertEqual(self.writers(), 0)
        self.assertEqual(self.kube.replicas("aidash-production", "statefulset", "app-execution-runner"), 0)
        self.assertNotIn(("admission", "production", "open"), self.calls)
        self.assertNotIn("writers_started", entry)
        self.assertTrue(backup.restorable(entry))
        self.assertEqual(entry["status"], "failed")
        self.assertEqual(entry["failed_deployment_generation"], entry["generation"])
        self.assertFalse(entry["start_pending"])

    def test_a_backup_failure_before_a_shared_apply_unseals_and_applies_nothing(self):
        self.running_production()
        baseline = len(self.cloud.plans)
        self.api.states = ["FAILED"]
        self.production_request(UPDATE)
        with self.shared_change():
            with self.assertRaises(controller.Refused):
                self.reconcile()
            entry = self.entry()
            self.assertEqual((entry["status"], entry["diagnostic"]), ("failed", "Refused"))
            self.assertEqual(entry["failed_deployment_generation"], entry["generation"])
            self.assertNotIn("pre_update_backup", entry)
            self.assertEqual(len(self.cloud.plans), baseline)
            self.assertNotIn("helm", [call[0] for call in self.calls])
            self.assertEqual(self.writers(), 1)
            self.assertEqual(self.calls[-1], ("admission", "production", "open"))
            with self.assertRaisesRegex(controller.Refused, "retry_failed"):
                self.retry_request(retry=False)
            # A direct re-run of the failed apply job is fenced to this generation.
            self.calls.clear()
            self.reconcile()
        self.assertEqual(self.cloud.managed["production"]["release_sha"], SHA)
        self.assertEqual(self.entry()["status"], "failed")

    def test_a_failed_backup_unseals_applies_nothing_and_waits_for_an_explicit_retry(self):
        self.running_production()
        baseline = len(self.cloud.plans)
        self.api.states = ["FAILED"]
        self.production_request(UPDATE)
        with self.assertRaises(RuntimeError):
            self.reconcile()
        entry = self.entry()
        self.assertEqual((entry["status"], entry["diagnostic"]), ("failed", "Refused"))
        self.assertNotIn("pre_update_backup", entry)
        self.assertEqual(len(self.cloud.plans), baseline)
        self.assertNotIn("helm", [call[0] for call in self.calls])
        self.assertEqual(self.writers(), 1)
        self.assertEqual(self.calls[-1], ("admission", "production", "open"))
        self.assertEqual(self.cloud.managed["production"]["release_sha"], SHA)
        with self.assertRaisesRegex(controller.Refused, "retry_failed"):
            self.retry_request(retry=False)

        self.api.states = ["SUCCEEDED"]
        request = self.retry_request(retry=True)[0]
        self.store.state = transition(self.store.state, request, "c" * 12, 0, production=True)[0]
        self.entry()["release"] = request["release"]
        self.assertNotIn("writers_started", self.entry())
        self.reconcile()
        entry = self.entry()
        self.assertEqual(entry["pre_update_backup"], f"{PLAN}/backups/pre-update-g3-{'b' * 12}")
        self.assertEqual(sorted(name for name in self.api.backups), sorted([
            f"{PLAN}/backups/pre-update-g2-{'b' * 12}", f"{PLAN}/backups/pre-update-g3-{'b' * 12}",
        ]))

    def test_a_backup_not_yet_readable_after_creation_is_polled_again(self):
        self.running_production()
        unread = []

        def eventually(method, resource, body=None):
            if method == "GET" and not unread:
                unread.append(resource)
                raise urllib.error.HTTPError(resource, 404, "NOT_FOUND", {}, None)
            return self.api(method, resource, body)

        self.production_request(UPDATE)
        with patch.object(backup, "call", eventually), patch.object(backup, "POLL", 0):
            self.reconcile()
        self.assertEqual(unread, [f"{PLAN}/backups/pre-update-g2-{'b' * 12}"])
        self.assertEqual(self.entry()["pre_update_backup"], unread[0])

    def test_an_existing_backup_of_the_same_generation_is_resumed(self):
        self.running_production()
        name = self.api.seed(2, UPDATE)
        self.production_request(UPDATE)
        self.reconcile()
        self.assertEqual(self.entry()["pre_update_backup"], name)
        self.assertEqual([method for method, _ in self.api.requests][0], "POST")
        self.assertEqual(self.entry()["status"], "ready")

    def test_production_refuses_an_update_without_a_backup_plan_but_deploys_the_first_time(self):
        del self.config["pre_update_backup_plan"]
        self.running_production()
        self.assertEqual(self.api.requests, [])
        self.assertNotIn("protect", [call[0] for call in self.calls])
        self.production_request(UPDATE)
        with self.assertRaises(RuntimeError):
            self.reconcile()
        self.assertEqual(self.entry()["status"], "failed")
        self.assertNotIn("helm", [call[0] for call in self.calls])
        self.assertEqual(self.writers(), 1)
        self.assertEqual(self.api.requests, [])

    def test_writers_started_is_written_before_the_writers_start(self):
        self.running_production()
        self.production_request(UPDATE)
        seen = []
        start = controller.kube.start_writers

        def crash(cluster, identity):
            seen.append(deepcopy(self.entry()))
            start(cluster, identity)
            raise RuntimeError("crash after the writers started")

        with patch.object(controller.kube, "start_writers", crash), self.assertRaises(RuntimeError):
            self.reconcile()
        self.assertTrue(seen[0]["writers_started"])
        entry = self.entry()
        self.assertTrue(entry["writers_started"])
        self.assertTrue(entry["pre_update_backup"])
        self.assertFalse(backup.restorable(entry))

    def test_a_deployment_that_fails_before_the_writers_start_stays_restorable(self):
        self.running_production()
        self.production_request(UPDATE)
        with patch.object(controller.kube, "migrate", side_effect=RuntimeError("migration failed")), self.assertRaises(RuntimeError):
            self.reconcile()
        entry = self.entry()
        self.assertEqual(entry["status"], "failed")
        self.assertNotIn("writers_started", entry)
        self.assertTrue(backup.restorable(entry))

    def test_reopening_the_old_release_after_the_backup_counts_as_started(self):
        self.running_production()
        self.production_request(UPDATE)
        real = controller.pre_update_backup

        def then_fail(*args):
            real(*args)
            raise RuntimeError("superseded after the backup")

        with patch.object(controller, "pre_update_backup", then_fail), self.assertRaises(RuntimeError):
            self.reconcile()
        entry = self.entry()
        self.assertEqual(self.writers(), 1)
        self.assertTrue(entry["pre_update_backup"] and entry["writers_started"])
        self.assertFalse(backup.restorable(entry))


class BackupTests(unittest.TestCase):

    def test_a_successful_backup_must_select_the_protected_application(self):
        succeeded = {
            "state": "SUCCEEDED", "containsVolumeData": True, "containsSecrets": True,
            "resourceCount": 12, "volumeCount": 4,
            "selectedApplications": {"namespacedNames": [{"namespace": "aidash-production", "name": "aidash"}]},
        }
        mutations = (
            lambda value: value.update(selectedApplications={"namespacedNames": [{"namespace": "other", "name": "x"}]}),
            lambda value: value.update(selectedNamespaces={"namespaces": ["aidash-production"]}),
            lambda value: value.update(allNamespaces=True),
            lambda value: value.pop("selectedApplications"),
        )
        for mutate in mutations:
            with self.subTest(mutate=mutate):
                value = deepcopy(succeeded)
                mutate(value)
                with patch.object(backup, "call", lambda method, resource, body=None, value=value: value):
                    with self.assertRaisesRegex(controller.Refused, "protected application"):
                        backup.take(PLAN, 2, UPDATE, EXPECTED_CLUSTER)

    def test_a_successful_backup_must_come_from_the_expected_cluster(self):
        for metadata in (
            {"cluster": "projects/other/locations/us-central1/clusters/other"},
            None,
        ):
            with self.subTest(metadata=metadata):
                succeeded = {
                    "state": "SUCCEEDED", "containsVolumeData": True, "containsSecrets": True,
                    "resourceCount": 12, "volumeCount": 4,
                    "selectedApplications": {"namespacedNames": [{"namespace": "aidash-production", "name": "aidash"}]},
                }
                if metadata is not None:
                    succeeded["clusterMetadata"] = metadata
                with patch.object(backup, "call", lambda method, resource, body=None, value=succeeded: value):
                    with self.assertRaisesRegex(controller.Refused, "another cluster"):
                        backup.take(PLAN, 2, UPDATE, EXPECTED_CLUSTER)



class IntakeTests(unittest.TestCase):
    def test_comment_preflight_rejects_noise_and_unauthorized_commands_without_cloud_access(
        self,
    ):
        with TemporaryDirectory() as directory:
            event = Path(directory) / "event.json"
            output = Path(directory) / "output"
            with (
                patch.dict(
                    os.environ,
                    {
                        "GITHUB_EVENT_PATH": str(event),
                        "GITHUB_EVENT_NAME": "issue_comment",
                        "GITHUB_REPOSITORY": CONFIG["repository"],
                        "GITHUB_OUTPUT": str(output),
                    },
                ),
                patch.object(sys, "argv", ["controller.py", "preflight"]),
                patch.object(
                    controller,
                    "load_config",
                    side_effect=AssertionError(
                        "preflight must not load cloud configuration"
                    ),
                ),
                patch.object(
                    controller,
                    "Store",
                    side_effect=AssertionError("preflight must not access cloud state"),
                ),
                patch.object(
                    controller, "github", return_value={"permission": "read"}
                ) as github,
            ):
                for body, pr, permission, allowed in (
                    ("Thanks!", True, "write", False),
                    ("/preview up\necho bad", True, "write", False),
                    ("/preview stop spot", True, "write", False),
                    ("/preview up", False, "write", False),
                    ("/preview up", True, "read", False),
                    ("/preview up normal", True, "write", True),
                    ("/preview stop", True, "maintain", True),
                ):
                    with self.subTest(body=body, pr=pr, permission=permission):
                        event.write_text(
                            json.dumps(
                                {
                                    "action": "created",
                                    "issue": {"pull_request": {}} if pr else {},
                                    "comment": {
                                        "body": body,
                                        "user": {"login": "fixture"},
                                    },
                                }
                            )
                        )
                        output.write_text("")
                        github.return_value = {"permission": permission}
                        controller.main()
                        self.assertEqual(
                            output.read_text(), f"proceed={str(allowed).lower()}\n"
                        )

    def test_recreating_a_destroyed_preview_counts_against_the_retention_cap(self):
        state = {"environments": {
            "pr-1": {"kind": "pr", "desired": "running"},
            "pr-2": {"kind": "pr", "desired": "destroyed", "last_comment_at": 0},
        }}
        config = dict(CONFIG, max_preview_environments=1)
        event = {
            "action": "created",
            "comment": {"body": "/preview up", "user": {"login": "fixture"}},
            "issue": {"number": 2, "pull_request": {"url": "https://api.github.com/repos/kent8192/aidash/pulls/2"}},
        }
        with (
            patch.dict(os.environ, {"GITHUB_RUN_ID": "7"}),
            patch.object(controller, "permission"),
            patch.object(controller, "source", return_value={}) as source,
        ):
            with self.assertRaisesRegex(controller.Refused, "retention budget"):
                controller.requests(config, event, "issue_comment", state)
            source.assert_not_called()
            # A retained preview may still be updated at the cap.
            state["environments"]["pr-2"]["desired"] = "running"
            self.assertEqual(controller.requests(config, event, "issue_comment", state)[0]["environment"], "pr-2")


if __name__ == "__main__":
    unittest.main()
